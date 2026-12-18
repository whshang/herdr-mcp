//! Unified read-only terminal router (`herdr_mcp.terminal.{list,read,search}`).
//!
//! One public contract fans out over every read-only terminal backend:
//! built-in Herdr Core (`core`, 1.5 slice B2), built-in Herdr TUI (`tui`, 1.5
//! slice B3), registered tmux (`config.terminals.tmux`, slice A), and
//! registered Rex (`config.terminals.rex`, slice C).
//!
//! Contract invariants:
//! - **Backends are strictly read-only.** This module never routes write-shaped verbs;
//!   `write_refusal` shapes explicit refusals for callers probing mutation methods.
//! - **Unified identity.** Canonical targets `core:<address>`, `tui:<w:p>`,
//!   `tmux:%<pane>` / `tmux:<session>:<window>.<pane>`, and
//!   `rex:<session>/<block>` are parseable; opaque generation-bound references
//!   `core_ref_v1|*` / `tui_ref_v1|*` / `tmux_ref_v1|*` / `rex_ref_v1|*` pin
//!   endpoint identity, endpoint generation and object identity. Raw socket
//!   paths never appear in output. `expected_generation` matches the endpoint
//!   generation string or the object generation string of the resolved object.
//! - **Aggregate fan-out (G6).** Bare `list` discovers built-in Core/TUI plus
//!   all registered tmux/Rex endpoints (metadata only, no pane bodies) under one
//!   shared 15s deadline. Bare `search` searches only registered tmux/Rex
//!   endpoints and never reads built-in Core/TUI bodies unless explicitly
//!   selected. A single endpoint failure degrades to a partial result (other
//!   endpoints still answer); a single explicitly selected endpoint fails
//!   closed. Rex fan-out runs one single-threaded runtime per endpoint on a
//!   bounded blocking pool so the synchronous MCP dispatcher is never blocked by
//!   rex waits.
//! - **Local machine only.** Any non-empty `machine` is rejected (`cross_machine_unsupported`)
//!   before any endpoint is touched. Cross-machine routing is issue #1122 scope, not this slice.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::config::{
    Config, TerminalBackendKind, TerminalsConfig, normalize_remote_allowlist_object_id,
    resolve_remote_allowlist_backend_kind,
};
use crate::core_terminal::{self, CORE_BUILTIN_ALIAS, CORE_REF_PREFIX, CoreEndpointConfig};
use crate::paths::RuntimePaths;
use crate::progressive_skills::{
    TERMINAL_DISPATCH_AGENT_METHOD, TERMINAL_EVENTS_METHOD, TERMINAL_EXEC_METHOD,
    TERMINAL_GET_METHOD, TERMINAL_KEYS_METHOD, TERMINAL_KILL_METHOD, TERMINAL_LABEL_METHOD,
    TERMINAL_LIST_METHOD, TERMINAL_PUT_METHOD, TERMINAL_READ_METHOD, TERMINAL_RM_METHOD,
    TERMINAL_RUN_METHOD, TERMINAL_SEARCH_METHOD, TERMINAL_SEND_METHOD, TERMINAL_WAIT_METHOD,
};
use crate::pty_terminal;
use crate::rex_terminal::{self, RexEndpoint};
use crate::runtime_adapter::{AdmittedBackendConfig, EnvOverrides, resolve_herdr_core_socket_path};
use crate::state_store::{OperationLedgerInput, StateStore};
use crate::tmux_terminal::{
    self, EndpointProbe, TmuxError, TmuxPane, apply_timeout_flags, capture_pane_snapshot,
    endpoint_identity_for_socket, optional_bool, optional_endpoint_alias,
    optional_non_empty_string, optional_read_source, optional_usize_in_range,
    probe_and_list_endpoint, reject_cross_machine, required_search_query, resolve_single_pane,
    resolve_tmux_binary, search_literal_lines, truncate_utf8_prefix, validate_params_object,
};
use crate::tui_terminal::{
    self, TUI_BUILTIN_ALIAS, TUI_GENERATION_PREFIX, TUI_REF_PREFIX, TuiEndpointConfig,
};

/// Shared overall deadline for one routed call, identical to the tmux slice.
pub(crate) const TERMINAL_OVERALL_DEADLINE: Duration = Duration::from_secs(15);

const LIST_DEFAULT_LIMIT: usize = 100;

const LIST_MAX_LIMIT: usize = 200;
const READ_DEFAULT_LINES: usize = 120;
const READ_MAX_LINES: usize = 2000;
const READ_MAX_BYTES: usize = 256 * 1024;
const READ_DEFAULT_MAX_BYTES: usize = 32 * 1024;
const SEARCH_MAX_MATCHES: usize = 200;
const SEARCH_DEFAULT_MAX_MATCHES: usize = 50;
const SEARCH_MAX_PANES: usize = 50;
const SEARCH_DEFAULT_MAX_PANES: usize = 25;
const SEARCH_LINE_EXCERPT_MAX_BYTES: usize = 512;
// The synchronous wait implementation deliberately has no worker/task queue.
// Serialization makes the one-outstanding-read rule explicit even when two
// callers wait on the same object concurrently.
static TERMINAL_WAIT_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Bounded pool for rex endpoint fan-out: parallel enough for realistic
/// registries, small enough to never pressure a 16GB developer machine.
#[cfg_attr(not(unix), allow(dead_code))]
const REX_FANOUT_MAX_THREADS: usize = 8;

/// Namespace-level capability summary for `terminal_write_refusal` and
/// empty-endpoint `terminal.list` responses. Derived from
/// `TERMINAL_VERB_DESCRIPTORS` through `capability_state`: a verb is
/// `"supported"` if any backend supports it, otherwise `"unsupported"`.
/// Legacy non-verb keys `send_keys` and `send_text` are kept as
/// `"unsupported"` for backward key-set compatibility.
fn capabilities_json() -> Value {
    const ALL_BACKENDS: [TerminalBackendKind; 5] = [
        TerminalBackendKind::Core,
        TerminalBackendKind::Tui,
        TerminalBackendKind::Tmux,
        TerminalBackendKind::Rex,
        TerminalBackendKind::Pty,
    ];
    let mut map = Map::new();
    for desc in TERMINAL_VERB_DESCRIPTORS {
        let supported = ALL_BACKENDS.iter().any(|&kind| {
            let available = kind != TerminalBackendKind::Pty || pty_terminal::SUPPORTED;
            capability_state(desc, kind, available, true) == "supported"
        });
        let state = if supported {
            "supported"
        } else {
            "unsupported"
        };
        map.insert(desc.verb.to_owned(), json!(state));
    }
    map.insert("send_keys".to_owned(), json!("unsupported"));
    map.insert("send_text".to_owned(), json!("unsupported"));
    Value::Object(map)
}

fn provider_kind_str(kind: TerminalBackendKind) -> &'static str {
    match kind {
        TerminalBackendKind::Tui => "tui",
        TerminalBackendKind::Core => "herdr-core",
        TerminalBackendKind::Tmux => "tmux",
        TerminalBackendKind::Rex => "rex",
        TerminalBackendKind::Pty => "pty",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VerbSupport {
    /// The verb is absent from this provider's declared capability surface, so
    /// `terminal.list` does not mention it for that provider at all (unlike
    /// `Unsupported`, which is reported as `"unsupported"`).
    Undeclared,
    Unsupported,
    Read,
    Write(&'static str),
}

struct TerminalVerbDescriptor {
    verb: &'static str,
    method: &'static str,
    core: VerbSupport,
    tui: VerbSupport,
    tmux: VerbSupport,
    rex: VerbSupport,
    pty: VerbSupport,
}

impl TerminalVerbDescriptor {
    const fn support(&self, kind: TerminalBackendKind) -> VerbSupport {
        match kind {
            TerminalBackendKind::Core => self.core,
            TerminalBackendKind::Tui => self.tui,
            TerminalBackendKind::Tmux => self.tmux,
            TerminalBackendKind::Rex => self.rex,
            TerminalBackendKind::Pty => self.pty,
        }
    }

    const fn is_supported(&self, kind: TerminalBackendKind) -> bool {
        matches!(
            self.support(kind),
            VerbSupport::Read | VerbSupport::Write(_)
        )
    }

    const fn delivery_max(&self, kind: TerminalBackendKind) -> Option<&'static str> {
        match self.support(kind) {
            VerbSupport::Write(max) => Some(max),
            VerbSupport::Undeclared | VerbSupport::Unsupported | VerbSupport::Read => None,
        }
    }
}

/// Single authoritative static verb matrix shared by `terminal.list`
/// (`providers[].capabilities` & `delivery_state_max`), `herdr_methods`
/// (`delivery_state_max`), and `herdr_inspect` (`terminal_providers`).
const TERMINAL_VERB_DESCRIPTORS: &[TerminalVerbDescriptor] = &[
    TerminalVerbDescriptor {
        verb: "list",
        method: TERMINAL_LIST_METHOD,
        core: VerbSupport::Read,
        tui: VerbSupport::Read,
        tmux: VerbSupport::Read,
        rex: VerbSupport::Read,
        pty: VerbSupport::Read,
    },
    TerminalVerbDescriptor {
        verb: "read",
        method: TERMINAL_READ_METHOD,
        core: VerbSupport::Read,
        tui: VerbSupport::Read,
        tmux: VerbSupport::Read,
        rex: VerbSupport::Read,
        pty: VerbSupport::Read,
    },
    TerminalVerbDescriptor {
        verb: "search",
        method: TERMINAL_SEARCH_METHOD,
        core: VerbSupport::Read,
        tui: VerbSupport::Read,
        tmux: VerbSupport::Read,
        rex: VerbSupport::Read,
        pty: VerbSupport::Read,
    },
    TerminalVerbDescriptor {
        verb: "run",
        method: TERMINAL_RUN_METHOD,
        core: VerbSupport::Write("delivered"),
        tui: VerbSupport::Write("accepted"),
        tmux: VerbSupport::Write("delivered"),
        rex: VerbSupport::Write("delivered"),
        pty: VerbSupport::Write("delivered"),
    },
    TerminalVerbDescriptor {
        verb: "send",
        method: TERMINAL_SEND_METHOD,
        core: VerbSupport::Write("delivered"),
        tui: VerbSupport::Write("accepted"),
        tmux: VerbSupport::Write("delivered"),
        rex: VerbSupport::Write("delivered"),
        pty: VerbSupport::Write("delivered"),
    },
    TerminalVerbDescriptor {
        verb: "keys",
        method: TERMINAL_KEYS_METHOD,
        core: VerbSupport::Write("delivered"),
        tui: VerbSupport::Write("accepted"),
        tmux: VerbSupport::Write("delivered"),
        rex: VerbSupport::Write("accepted"),
        pty: VerbSupport::Write("delivered"),
    },
    TerminalVerbDescriptor {
        verb: "kill",
        method: TERMINAL_KILL_METHOD,
        core: VerbSupport::Write("delivered"),
        tui: VerbSupport::Write("accepted"),
        tmux: VerbSupport::Write("delivered"),
        rex: VerbSupport::Write("accepted"),
        pty: VerbSupport::Write("delivered"),
    },
    TerminalVerbDescriptor {
        verb: "wait",
        method: TERMINAL_WAIT_METHOD,
        core: VerbSupport::Read,
        tui: VerbSupport::Read,
        tmux: VerbSupport::Read,
        rex: VerbSupport::Read,
        pty: VerbSupport::Read,
    },
    TerminalVerbDescriptor {
        verb: "events",
        method: TERMINAL_EVENTS_METHOD,
        core: VerbSupport::Read,
        tui: VerbSupport::Read,
        tmux: VerbSupport::Read,
        rex: VerbSupport::Read,
        pty: VerbSupport::Read,
    },
    TerminalVerbDescriptor {
        verb: "label",
        method: TERMINAL_LABEL_METHOD,
        core: VerbSupport::Write("delivered"),
        tui: VerbSupport::Unsupported,
        tmux: VerbSupport::Write("delivered"),
        rex: VerbSupport::Write("delivered"),
        pty: VerbSupport::Write("delivered"),
    },
    TerminalVerbDescriptor {
        verb: "rm",
        method: TERMINAL_RM_METHOD,
        core: VerbSupport::Write("delivered"),
        tui: VerbSupport::Unsupported,
        tmux: VerbSupport::Unsupported,
        rex: VerbSupport::Unsupported,
        pty: VerbSupport::Write("delivered"),
    },
    TerminalVerbDescriptor {
        verb: "get",
        method: TERMINAL_GET_METHOD,
        core: VerbSupport::Read,
        tui: VerbSupport::Read,
        tmux: VerbSupport::Read,
        rex: VerbSupport::Read,
        pty: VerbSupport::Read,
    },
    TerminalVerbDescriptor {
        verb: "put",
        method: TERMINAL_PUT_METHOD,
        core: VerbSupport::Write("delivered"),
        tui: VerbSupport::Write("delivered"),
        tmux: VerbSupport::Write("delivered"),
        rex: VerbSupport::Write("delivered"),
        pty: VerbSupport::Write("delivered"),
    },
    TerminalVerbDescriptor {
        verb: "exec",
        method: TERMINAL_EXEC_METHOD,
        // The `.started` proof file is written by the same-UID shell the
        // caller controls and is therefore forgeable, so exec can never
        // settle above accepted for any provider (PAR7 identity rule).
        core: VerbSupport::Write("accepted"),
        tui: VerbSupport::Write("accepted"),
        tmux: VerbSupport::Write("accepted"),
        rex: VerbSupport::Write("accepted"),
        pty: VerbSupport::Write("accepted"),
    },
    TerminalVerbDescriptor {
        verb: "dispatch_agent",
        method: TERMINAL_DISPATCH_AGENT_METHOD,
        core: VerbSupport::Unsupported,
        tui: VerbSupport::Write("delivered"),
        tmux: VerbSupport::Unsupported,
        rex: VerbSupport::Unsupported,
        pty: VerbSupport::Unsupported,
    },
];

/// The one capability state used by every projection: declared support first,
/// then whether writes are enabled on this endpoint (tmux write opt-in,
/// `HERDR_MCP_READONLY=1`, or remote read-only projection), then endpoint
/// availability.
fn capability_state(
    desc: &TerminalVerbDescriptor,
    kind: TerminalBackendKind,
    available: bool,
    write_enabled: bool,
) -> &'static str {
    if !desc.is_supported(kind) {
        "unsupported"
    } else if matches!(desc.support(kind), VerbSupport::Write(_)) && !write_enabled {
        "unavailable"
    } else if available {
        "supported"
    } else {
        "unavailable"
    }
}

#[derive(Clone, Copy)]
enum CoreMethodEvidence<'a> {
    /// Non-live static capability summary, or disabled / confirmed-offline
    /// Core endpoint where `available` decides `"supported"` vs `"unavailable"`.
    Static,
    /// Complete negotiated `hello.methods` from a live Core session on the
    /// current connection: missing required direct RPC method => `"unsupported"`;
    /// otherwise `"supported"` when `available`, or `"unknown"` when a probe
    /// timed out after `hello`.
    Negotiated(&'a BTreeSet<String>),
    /// Core direct RPC methods were not verified (for example, an unverified
    /// probe timeout `deadline_exceeded` / `core_timeout`, or a live call
    /// lacking negotiated method evidence): policy-allowed direct Core verbs
    /// project as `"unknown"`, while static unsupported, readonly-blocked
    /// writes, and non-direct verbs keep their base state.
    Unverified,
}

fn uncertain_probe(kind: TerminalBackendKind, code: &str) -> bool {
    use TerminalBackendKind as K;
    if kind == K::Pty {
        return false;
    }
    tmux_terminal::timeout_flags(code).0
        || match kind {
            K::Core => matches!(
                code,
                "unexpected_eof"
                    | "herdr_core_eof"
                    | "herdr_core_socket_error"
                    | "herdr_core_transport_error"
            ),
            K::Rex => matches!(code, "request_timeout" | "connection_lost"),
            K::Tui => code == "herdr_tui_unreachable",
            _ => false,
        }
}

fn core_capability_state(
    desc: &TerminalVerbDescriptor,
    available: bool,
    write_enabled: bool,
    evidence: CoreMethodEvidence<'_>,
) -> &'static str {
    let base = capability_state(desc, TerminalBackendKind::Core, available, write_enabled);
    if !desc.is_supported(TerminalBackendKind::Core)
        || (matches!(
            desc.support(TerminalBackendKind::Core),
            VerbSupport::Write(_)
        ) && !write_enabled)
    {
        return base;
    }
    let Some(required) = core_terminal::direct_required_rpc_methods(desc.verb) else {
        return base;
    };
    match evidence {
        CoreMethodEvidence::Static => base,
        CoreMethodEvidence::Unverified => "unknown",
        CoreMethodEvidence::Negotiated(methods) => {
            if !required.iter().all(|method| methods.contains(*method)) {
                "unsupported"
            } else if available {
                "supported"
            } else {
                "unknown"
            }
        }
    }
}

fn provider_capabilities_json(
    kind: TerminalBackendKind,
    available: bool,
    write_enabled: bool,
) -> Value {
    provider_capabilities_json_with_evidence(
        kind,
        available,
        write_enabled,
        CoreMethodEvidence::Static,
        false,
    )
}

fn provider_capabilities_json_with_evidence(
    kind: TerminalBackendKind,
    available: bool,
    write_enabled: bool,
    core_evidence: CoreMethodEvidence<'_>,
    uncertain: bool,
) -> Value {
    let map: Map<String, Value> = TERMINAL_VERB_DESCRIPTORS
        .iter()
        .filter(|desc| desc.support(kind) != VerbSupport::Undeclared)
        .map(|desc| {
            let state = if kind == TerminalBackendKind::Core {
                core_capability_state(desc, available, write_enabled, core_evidence)
            } else if !available && uncertain {
                match capability_state(desc, kind, true, write_enabled) {
                    "supported" => "unknown",
                    other => other,
                }
            } else {
                capability_state(desc, kind, available, write_enabled)
            };
            (desc.verb.to_owned(), json!(state))
        })
        .collect();
    Value::Object(map)
}

// Preserve legacy endpoint keys and aliases while using the same verb states
// as the inventory. In particular, live TUI run follows the router descriptor.
fn endpoint_capabilities(kind: TerminalBackendKind, states: &Value) -> Value {
    use TerminalBackendKind as K;
    let mut caps = match kind {
        K::Core => core_terminal::capabilities_json(),
        K::Tmux => tmux_terminal::capabilities_json(),
        K::Tui => tui_terminal::capabilities_json(),
        K::Rex => rex_terminal::capabilities_json(),
        K::Pty => return states.clone(),
    };
    if let Some(map) = caps.as_object_mut() {
        for (key, state) in map {
            if let Some(value) = states.get(key) {
                *state = value.clone();
            }
        }
    }
    if kind == K::Rex {
        caps["send_text"] = states["send"].clone();
    }
    caps
}

pub(crate) fn core_endpoint_capabilities_json(
    write_enabled: bool,
    hello_methods: Option<&BTreeSet<String>>,
) -> Value {
    let evidence = hello_methods.map_or(
        CoreMethodEvidence::Unverified,
        CoreMethodEvidence::Negotiated,
    );
    let states = provider_capabilities_json_with_evidence(
        TerminalBackendKind::Core,
        true,
        write_enabled,
        evidence,
        false,
    );
    endpoint_capabilities(TerminalBackendKind::Core, &states)
}

fn probe_reasons(
    kind: TerminalBackendKind,
    caps: &Value,
    failure: Option<&str>,
    writes_allowed: bool,
    opted_in: bool,
) -> Value {
    let mut reasons = Map::new();
    if let Some(map) = caps.as_object() {
        for (key, state) in map {
            let verb = if kind == TerminalBackendKind::Rex && key == "send_text" {
                "send"
            } else {
                key.as_str()
            };
            let direct = kind == TerminalBackendKind::Core
                && core_terminal::direct_required_rpc_methods(verb).is_some();
            let reason = match state.as_str() {
                Some("unsupported") if direct => "core_method_missing",
                Some("unsupported") => "not_implemented",
                Some("supported") if direct => "core_method_negotiated",
                Some("supported") => "probe_succeeded",
                Some("unknown") => failure.unwrap_or("core_methods_unverified"),
                _ => {
                    let write = TERMINAL_VERB_DESCRIPTORS.iter().any(|d| {
                        d.verb == verb && matches!(d.support(kind), VerbSupport::Write(_))
                    });
                    if write && !writes_allowed {
                        "read_only"
                    } else if write && !opted_in {
                        "tmux_write_opt_in_required"
                    } else {
                        failure.unwrap_or("endpoint_unavailable")
                    }
                }
            };
            reasons.insert(key.clone(), json!(reason));
        }
    }
    Value::Object(reasons)
}

fn resolved_tmux_write_alias(
    terminals: &TerminalsConfig,
    object: &Map<String, Value>,
) -> Result<String, TmuxError> {
    if let Some(alias) = object.get("backend_instance").and_then(Value::as_str) {
        return Ok(alias.to_owned());
    }
    if let Some(reference) = object.get("terminal_ref").and_then(Value::as_str)
        && let Some(alias) = reference.split('|').nth(1)
    {
        return Ok(alias.to_owned());
    }
    match terminals.tmux.len() {
        1 => terminals.tmux.keys().next().cloned().ok_or_else(|| {
            TmuxError::new("endpoint_not_registered", "no tmux endpoint is registered")
        }),
        0 => Err(TmuxError::new(
            "endpoint_not_registered",
            "no tmux endpoints are registered",
        )),
        _ => Err(TmuxError::new(
            "ambiguous_endpoint",
            "multiple tmux endpoints are registered; specify backend_instance or terminal_ref",
        )),
    }
}

fn admit_tmux_write(
    terminals: &TerminalsConfig,
    object: &Map<String, Value>,
    method: &str,
) -> Result<(), Value> {
    let alias = match resolved_tmux_write_alias(terminals, object) {
        Ok(alias) => alias,
        Err(error) => return Err(error.into_json(method)),
    };
    if !terminals.tmux_write_opt_in.contains(&alias) {
        return Err(router_error_json(
            method,
            "write_opt_in_required",
            format!("tmux endpoint '{alias}' requires explicit write opt-in"),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn tmux_write_admission_requires_opt_in_after_endpoint_resolution() {
    let mut terminals = TerminalsConfig::default();
    terminals
        .tmux
        .insert("default".to_owned(), "/tmp/custom-tmux.sock".to_owned());

    for object in [
        json!({"target": "tmux:%0"}),
        json!({"backend_instance": "default", "target": "tmux:%0"}),
        json!({"terminal_ref": "tmux_ref_v1|default|tmux_ep_deadbeef|tmuxgen_1_2_3|%0|1"}),
    ] {
        let refusal = admit_tmux_write(
            &terminals,
            object.as_object().unwrap(),
            TERMINAL_SEND_METHOD,
        )
        .expect_err("unopted endpoint must refuse every resolved route shape");
        assert_eq!(refusal["code"], json!("write_opt_in_required"), "{refusal}");
    }
}

fn provider_delivery_state_max_json(kind: TerminalBackendKind) -> Value {
    let map: Map<String, Value> = TERMINAL_VERB_DESCRIPTORS
        .iter()
        .filter_map(|desc| {
            desc.delivery_max(kind)
                .map(|max| (desc.verb.to_owned(), json!(max)))
        })
        .collect();
    Value::Object(map)
}

pub(crate) fn method_delivery_state_max_json(method: &str) -> Option<Value> {
    let desc = TERMINAL_VERB_DESCRIPTORS
        .iter()
        .find(|desc| desc.method == method)?;
    let map: Map<String, Value> = [
        TerminalBackendKind::Core,
        TerminalBackendKind::Tui,
        TerminalBackendKind::Tmux,
        TerminalBackendKind::Rex,
        TerminalBackendKind::Pty,
    ]
    .into_iter()
    .filter(|kind| *kind != TerminalBackendKind::Pty || pty_terminal::SUPPORTED)
    .filter_map(|kind| {
        desc.delivery_max(kind)
            .map(|max| (provider_kind_str(kind).to_owned(), json!(max)))
    })
    .collect();
    (!map.is_empty()).then_some(Value::Object(map))
}

/// Local opt-in inspect uses the list probe, stopping before label projection.
pub(crate) fn project_terminal_providers_summary(
    admitted_config: Option<&AdmittedBackendConfig>,
    backend: crate::config::RuntimeBackend,
    inspect: Option<(&std::path::Path, &Map<String, Value>)>,
) -> Value {
    use crate::config::RuntimeBackend;
    use TerminalBackendKind as K;
    let Ok(config) = load_config(admitted_config) else {
        return Value::Array(pty_provider_rows());
    };
    let (core_config, tui_config) = (
        resolve_builtin_core_config(&config),
        resolve_builtin_tui_config(),
    );
    // Only reuse transport evidence from this request's actual primary socket.
    let failure = inspect.and_then(|(socket, view)| {
        let phase = view.get("failure_phase")?.as_str()?;
        let code = view.get("code")?.as_str()?;
        match (backend, phase) {
            (RuntimeBackend::Tui, "ping")
                if matches!(&tui_config, TuiEndpointConfig::Configured(path) if path == socket) => {
                match code {
                    "timeout" => Some((K::Tui, "tui_timeout")),
                    "unexpected_eof" | "socket_error" | "connection_refused" => {
                        Some((K::Tui, "herdr_tui_unreachable"))
                    }
                    _ => None,
                }
            }
            (RuntimeBackend::HerdrCore, "herdr_core_rpc" | "herdr_core_handshake")
                if matches!(&core_config, CoreEndpointConfig::Configured(path) if path == socket) => {
                let kind = view.get("kind").and_then(Value::as_str);
                let reason = if code == "timeout" || kind == Some("timeout") {
                    "core_timeout"
                } else {
                    code
                };
                uncertain_probe(K::Core, reason).then_some((K::Core, reason))
            }
            _ => None,
        }
    });
    let mut response = handle_list_with_builtins_and_options(
        &config.terminals,
        &core_config,
        &tui_config,
        TerminalReadAccess::LoopbackUnrestricted,
        &json!({}),
        None,
        Instant::now() + TERMINAL_OVERALL_DEADLINE,
        resolve_tmux_binary,
        None,
        ListOutput::Providers(failure),
    );
    response
        .get_mut("providers")
        .map(Value::take)
        .unwrap_or_else(|| json!([]))
}

fn pty_provider_rows() -> Vec<Value> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let mut inventory = ProviderInventory::new(1);
        match pty_terminal::endpoint() {
            Ok((identity, generation)) => inventory.ok(
                TerminalBackendKind::Pty,
                pty_terminal::ALIAS,
                Some(identity),
                Some(generation),
            ),
            Err(err) => inventory.err(
                TerminalBackendKind::Pty,
                pty_terminal::ALIAS,
                None,
                None,
                err.code,
            ),
        }
        inventory.into_json(
            &TerminalsConfig::default(),
            &CoreEndpointConfig::Disabled,
            &TuiEndpointConfig::Disabled,
            TerminalReadAccess::LoopbackUnrestricted,
            Some(pty_terminal::ALIAS),
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    Vec::new()
}

/// The `herdr_mcp.terminal.*` methods this provider serves, derived from the
/// same `TERMINAL_VERB_DESCRIPTORS` table as the capability projections.
pub(crate) fn provider_methods(kind: TerminalBackendKind) -> Vec<&'static str> {
    TERMINAL_VERB_DESCRIPTORS
        .iter()
        .filter(|desc| desc.is_supported(kind))
        .map(|desc| desc.method)
        .collect()
}

pub(crate) fn provider_supports(kind: TerminalBackendKind, capability: &str) -> bool {
    TERMINAL_VERB_DESCRIPTORS
        .iter()
        .find(|desc| desc.verb == capability)
        .is_some_and(|desc| desc.is_supported(kind))
}

struct ProviderEntry {
    kind: TerminalBackendKind,
    instance: String,
    endpoint_identity: Option<String>,
    enabled: bool,
    detected: Option<bool>,
    reason: Option<String>,
    generation: Option<String>,
    core_hello_methods: Option<BTreeSet<String>>,
}

struct ProviderInventory(Vec<ProviderEntry>);

impl ProviderInventory {
    fn new(cap: usize) -> Self {
        Self(Vec::with_capacity(cap))
    }

    fn ok(
        &mut self,
        kind: TerminalBackendKind,
        instance: &str,
        endpoint_identity: Option<String>,
        generation: Option<String>,
    ) {
        self.ok_with_core_methods(kind, instance, endpoint_identity, generation, None);
    }

    fn ok_with_core_methods(
        &mut self,
        kind: TerminalBackendKind,
        instance: &str,
        endpoint_identity: Option<String>,
        generation: Option<String>,
        core_hello_methods: Option<BTreeSet<String>>,
    ) {
        self.0.push(ProviderEntry {
            kind,
            instance: instance.to_owned(),
            endpoint_identity,
            enabled: true,
            detected: Some(true),
            reason: None,
            generation,
            core_hello_methods,
        });
    }

    fn err(
        &mut self,
        kind: TerminalBackendKind,
        instance: &str,
        endpoint_identity: Option<String>,
        detected: Option<bool>,
        reason: &str,
    ) {
        self.err_with_core_methods(kind, instance, endpoint_identity, detected, reason, None);
    }

    fn err_with_core_methods(
        &mut self,
        kind: TerminalBackendKind,
        instance: &str,
        endpoint_identity: Option<String>,
        detected: Option<bool>,
        reason: &str,
        core_hello_methods: Option<BTreeSet<String>>,
    ) {
        self.0.push(ProviderEntry {
            kind,
            instance: instance.to_owned(),
            endpoint_identity,
            enabled: true,
            detected,
            reason: Some(reason.to_owned()),
            generation: None,
            core_hello_methods,
        });
    }

    fn into_json(
        mut self,
        terminals: &TerminalsConfig,
        core_config: &CoreEndpointConfig,
        tui_config: &TuiEndpointConfig,
        access: TerminalReadAccess<'_>,
        backend_instance: Option<&str>,
    ) -> Vec<Value> {
        if backend_instance.is_none() && matches!(access, TerminalReadAccess::LoopbackUnrestricted)
        {
            for (enabled, kind, alias) in [
                (
                    core_config.is_enabled(),
                    TerminalBackendKind::Core,
                    CORE_BUILTIN_ALIAS,
                ),
                (
                    tui_config.is_enabled(),
                    TerminalBackendKind::Tui,
                    TUI_BUILTIN_ALIAS,
                ),
            ] {
                if !enabled {
                    self.0.push(ProviderEntry {
                        kind,
                        instance: alias.to_owned(),
                        endpoint_identity: None,
                        enabled: false,
                        detected: None,
                        reason: Some("provider_disabled".to_owned()),
                        generation: None,
                        core_hello_methods: None,
                    });
                }
            }
        }
        self.0.sort_by(|a, b| {
            provider_kind_str(a.kind)
                .cmp(provider_kind_str(b.kind))
                .then_with(|| a.instance.cmp(&b.instance))
        });
        let writes_allowed = access.writes_allowed();
        self.0
            .into_iter()
            .map(|e| {
                let available = e.enabled && e.reason.is_none();
                let opted_in = e.kind != TerminalBackendKind::Tmux
                    || terminals.tmux_write_opt_in.contains(&e.instance);
                let uncertain = e.enabled
                    && e.detected != Some(false)
                    && e.reason
                        .as_deref()
                        .is_some_and(|code| uncertain_probe(e.kind, code));
                let core_evidence =
                    if e.kind == TerminalBackendKind::Core && (available || uncertain) {
                        match e.core_hello_methods.as_ref() {
                            Some(methods) => CoreMethodEvidence::Negotiated(methods),
                            None => CoreMethodEvidence::Unverified,
                        }
                    } else {
                        CoreMethodEvidence::Static
                    };
                let mut obj = json!({
                    "kind": provider_kind_str(e.kind),
                    "instance": e.instance,
                    "endpoint_identity": e.endpoint_identity,
                    "enabled": e.enabled,
                    "available": available,
                    "reason": e.reason,
                    "generation": e.generation,
                    "capabilities": provider_capabilities_json_with_evidence(
                        e.kind,
                        available,
                        writes_allowed && opted_in,
                        core_evidence,
                        uncertain,
                    ),
                });
                obj["probe_reason"] = probe_reasons(
                    e.kind,
                    &obj["capabilities"],
                    e.reason.as_deref(),
                    writes_allowed,
                    opted_in,
                );
                // Only expose local configuration on the loopback projection.
                if access == TerminalReadAccess::LoopbackUnrestricted
                    && e.kind != TerminalBackendKind::Pty
                {
                    obj["write_opt_in"] = json!(opted_in);
                }
                // A PTY row reports its delivery limits only while the provider is
                // actually available; every other provider always reports them.
                if e.kind != TerminalBackendKind::Pty || available {
                    obj["delivery_state_max"] = provider_delivery_state_max_json(e.kind);
                }
                if let Some(detected) = e.detected {
                    obj["detected"] = json!(detected);
                }
                obj
            })
            .collect()
    }
}

/// Runtime tag for a routed response: the backend that actually answered, or
/// "terminal" when the answer aggregates or rejects before any backend is chosen.
fn runtime_tag(terminals: &TerminalsConfig) -> &'static str {
    match (terminals.tmux.is_empty(), terminals.rex.is_empty()) {
        (false, true) => "tmux",
        (true, false) => "rex",
        (true, true) => "tmux",
        (false, false) => "terminal",
    }
}

fn list_runtime_tag(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    backend_instance: Option<&str>,
) -> &'static str {
    if backend_instance == Some(pty_terminal::ALIAS) && pty_terminal::SUPPORTED {
        return pty_terminal::ALIAS;
    }
    if !core_config.is_enabled() && !tui_config.is_enabled() {
        return runtime_tag(terminals);
    }
    if let Some(alias) = backend_instance {
        let in_tmux = terminals.tmux.contains_key(alias);
        let in_rex = terminals.rex.contains_key(alias);
        let in_core = core_config.is_enabled() && alias == CORE_BUILTIN_ALIAS;
        let in_tui = tui_config.is_enabled() && alias == TUI_BUILTIN_ALIAS;
        let matches =
            usize::from(in_tmux) + usize::from(in_rex) + usize::from(in_core) + usize::from(in_tui);
        if matches == 1 {
            if in_core {
                return "core";
            }
            if in_tui {
                return "tui";
            }
            if in_tmux {
                return "tmux";
            }
            if in_rex {
                return "rex";
            }
        }
        return "terminal";
    }
    let active_backends = usize::from(!terminals.tmux.is_empty())
        + usize::from(!terminals.rex.is_empty())
        + usize::from(core_config.is_enabled())
        + usize::from(tui_config.is_enabled());
    if active_backends == 1 {
        if core_config.is_enabled() {
            return "core";
        }
        if tui_config.is_enabled() {
            return "tui";
        }
        return runtime_tag(terminals);
    }
    "terminal"
}

/// Router-level parameter error. Shape matches the tmux slice errors, with the
/// neutral runtime tag since no backend has been chosen yet.
fn router_error_json(method: &str, code: &'static str, message: impl Into<String>) -> Value {
    json!({
        "ok": false,
        "code": code,
        "method": method,
        "runtime": "terminal",
        "fallback_allowed": false,
        "delivery_state": "not_delivered",
        "retryable": false,
        "message": message.into(),
    })
}

fn rex_error_json(method: &str, err: &rex_terminal::RexError) -> Value {
    let mut obj = json!({
        "ok": false,
        "code": err.kind,
        "method": method,
        "runtime": "rex",
        "fallback_allowed": false,
        "delivery_state": "not_delivered",
        "retryable": err.retryable,
        "message": err.message,
    });
    apply_timeout_flags(&mut obj, err.kind, false);
    obj
}

/// Explicit refusal for remote/Edge/relay callers when no remote read
/// allowlist applies (empty allowlist, or any non-read verb). Backend-neutral
/// runtime tag: no backend is ever chosen.
pub fn terminal_remote_caller_refusal(method: &str) -> Value {
    json!({
        "ok": false,
        "code": "local_loopback_required",
        "method": method,
        "runtime": "terminal",
        "fallback_allowed": false,
        "delivery_state": "not_delivered",
        "retryable": false,
        "message": "herdr_mcp.terminal.* read-only endpoints are restricted to local loopback callers unless explicitly granted in config.terminals.remote_read_allowlist; terminal writes remain local-loopback-only",
        "incomplete": false,
        "deadline_exceeded": false,
    })
}

fn remote_endpoint_not_allowed_json(method: &str, alias: &str) -> Value {
    let sanitized: String = alias.chars().filter(|c| !c.is_control()).take(64).collect();
    json!({
        "ok": false,
        "code": "remote_endpoint_not_allowed",
        "method": method,
        "runtime": "terminal",
        "fallback_allowed": false,
        "delivery_state": "not_delivered",
        "retryable": false,
        "incomplete": false,
        "deadline_exceeded": false,
        "message": format!(
            "remote caller is not allowed to access terminal endpoint '{sanitized}'"
        ),
    })
}

fn remote_object_not_allowed_json(method: &str, alias: &str, object_hint: &str) -> Value {
    let sanitized_alias: String = alias.chars().filter(|c| !c.is_control()).take(64).collect();
    let sanitized_obj: String = object_hint
        .chars()
        .filter(|c| !c.is_control())
        .take(128)
        .collect();
    json!({
        "ok": false,
        "code": "remote_object_not_allowed",
        "method": method,
        "runtime": "terminal",
        "fallback_allowed": false,
        "delivery_state": "not_delivered",
        "retryable": false,
        "incomplete": false,
        "deadline_exceeded": false,
        "message": format!(
            "remote caller is not allowed to access terminal object '{sanitized_obj}' on endpoint '{sanitized_alias}'"
        ),
    })
}

// ---------------------------------------------------------------------------
// Remote caller allowlist & pre-ledger / pre-backend admission (#1122 / B6)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) enum EndpointObjectScope {
    /// Wildcard `"*"`: every object on this endpoint is readable by remote callers.
    AllObjects,
    /// Explicit set of normalized canonical object IDs on this endpoint.
    Objects(BTreeSet<String>),
}

impl EndpointObjectScope {
    fn allows(&self, object_id: &str) -> bool {
        match self {
            Self::AllObjects => true,
            Self::Objects(set) => set.contains(object_id),
        }
    }

    fn allows_rex_session(&self, session_id: &str) -> bool {
        match self {
            Self::AllObjects => true,
            Self::Objects(set) => {
                let prefix = format!("{session_id}/");
                set.iter().any(|entry| entry.starts_with(&prefix))
            }
        }
    }

    fn explicit_objects(&self) -> Option<&BTreeSet<String>> {
        match self {
            Self::AllObjects => None,
            Self::Objects(set) => Some(set),
        }
    }
}

#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub(crate) struct RemoteTerminalAllowlist {
    endpoints: BTreeMap<String, EndpointObjectScope>,
}

impl RemoteTerminalAllowlist {
    pub(crate) fn from_config(terminals: &TerminalsConfig) -> Result<Self, String> {
        let mut endpoints = BTreeMap::new();
        for (alias, grant) in &terminals.remote_read_allowlist {
            let kind = resolve_remote_allowlist_backend_kind(terminals, alias)?;
            if grant.objects.is_empty() {
                return Err(format!(
                    "terminals.remote_read_allowlist.{alias}.objects must not be empty"
                ));
            }
            if grant.objects.iter().any(|entry| entry == "*") {
                if grant.objects.len() > 1 {
                    return Err(format!(
                        "terminals.remote_read_allowlist.{alias}.objects wildcard '*' must be the sole entry"
                    ));
                }
                endpoints.insert(alias.clone(), EndpointObjectScope::AllObjects);
                continue;
            }
            let mut objects = BTreeSet::new();
            for raw in &grant.objects {
                let normalized = normalize_remote_allowlist_object_id(kind, alias, raw)?;
                objects.insert(normalized);
            }
            endpoints.insert(alias.clone(), EndpointObjectScope::Objects(objects));
        }
        Ok(Self { endpoints })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.endpoints.is_empty()
    }

    pub(crate) fn allows_endpoint(&self, alias: &str) -> bool {
        self.endpoints.contains_key(alias)
    }

    pub(crate) fn endpoint_scope(&self, alias: &str) -> Option<&EndpointObjectScope> {
        self.endpoints.get(alias)
    }

    pub(crate) fn allows_object(&self, alias: &str, object_id: &str) -> bool {
        self.endpoints
            .get(alias)
            .is_some_and(|scope| scope.allows(object_id))
    }

    pub(crate) fn explicit_objects_for(&self, alias: &str) -> Option<&BTreeSet<String>> {
        self.endpoints
            .get(alias)
            .and_then(EndpointObjectScope::explicit_objects)
    }

    /// Deterministic non-secret fingerprint of the normalized allowlist,
    /// folded into remote `client_request_id` ledger scopes so remote callers
    /// never replay loopback summaries or stale pre-revocation summaries.
    pub(crate) fn scope_fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"herdr_terminal_remote_allowlist_v1\n");
        for (alias, scope) in &self.endpoints {
            hasher.update(alias.as_bytes());
            hasher.update(b"=");
            match scope {
                EndpointObjectScope::AllObjects => hasher.update(b"*"),
                EndpointObjectScope::Objects(set) => {
                    for item in set {
                        hasher.update(item.as_bytes());
                        hasher.update(b"\x1f");
                    }
                }
            }
            hasher.update(b"\n");
        }
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(32);
        for byte in &digest[..16] {
            hex.push_str(&format!("{byte:02x}"));
        }
        hex
    }

    /// Projects `terminals` down to only endpoints listed in this allowlist so
    /// unlisted endpoints cannot be enumerated, disambiguated, or leaked.
    pub(crate) fn project_terminals(&self, terminals: &TerminalsConfig) -> TerminalsConfig {
        let tmux = terminals
            .tmux
            .iter()
            .filter(|(alias, _)| self.allows_endpoint(alias))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let rex = terminals
            .rex
            .iter()
            .filter(|(alias, _)| self.allows_endpoint(alias))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        TerminalsConfig {
            tmux,
            tmux_write_opt_in: terminals
                .tmux_write_opt_in
                .iter()
                .filter(|alias| self.allows_endpoint(alias))
                .cloned()
                .collect(),
            rex,
            remote_read_allowlist: BTreeMap::new(),
            default_run_backend: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum TerminalReadAccess<'a> {
    /// Local loopback / trusted local IPC: unrestricted across endpoints and objects.
    LoopbackUnrestricted,
    /// Non-loopback / remote / Edge / relay caller: restricted by allowlist.
    RemoteAllowlist(&'a RemoteTerminalAllowlist),
}

impl<'a> TerminalReadAccess<'a> {
    /// Single decision point for whether capability projections may report
    /// write verbs as usable: writes are local-loopback-only and closed in
    /// readonly mode.
    fn writes_allowed(&self) -> bool {
        !crate::mutation::readonly_mode()
            && matches!(self, TerminalReadAccess::LoopbackUnrestricted)
    }

    fn allows_endpoint(&self, alias: &str) -> bool {
        match self {
            Self::LoopbackUnrestricted => true,
            Self::RemoteAllowlist(allowlist) => allowlist.allows_endpoint(alias),
        }
    }

    fn allows_object(&self, alias: &str, object_id: &str) -> bool {
        match self {
            Self::LoopbackUnrestricted => true,
            Self::RemoteAllowlist(allowlist) => allowlist.allows_object(alias, object_id),
        }
    }

    fn explicit_objects_for(&self, alias: &str) -> Option<&'a BTreeSet<String>> {
        match self {
            Self::LoopbackUnrestricted => None,
            Self::RemoteAllowlist(allowlist) => allowlist.explicit_objects_for(alias),
        }
    }
}

/// Validates a remote caller's `herdr_mcp.terminal.{list,read,search}` request
/// against `allowlist` purely locally (zero backend I/O, zero ledger lookup).
///
/// Enforces acceptance ②, ④, and ⑤: unlisted endpoints and unlisted objects
/// fail closed before any `client_request_id` ledger replay and before touching
/// any terminal socket or subprocess.
pub(crate) fn admit_remote_terminal_read_request(
    terminals: &TerminalsConfig,
    allowlist: &RemoteTerminalAllowlist,
    method: &str,
    params: &Value,
) -> Result<(), Value> {
    if !crate::progressive_skills::is_terminal_readonly_method(method) {
        return Err(terminal_remote_caller_refusal(method));
    }
    if pty_terminal::selected(params) {
        return Err(terminal_remote_caller_refusal(method));
    }
    if allowlist.is_empty() {
        return Err(terminal_remote_caller_refusal(method));
    }
    let Some(object) = params.as_object() else {
        return Err(router_error_json(
            method,
            "invalid_params",
            format!("{method} params must be a JSON object"),
        ));
    };
    if let Err(err) = reject_cross_machine(object) {
        return Err(err.into_json(method));
    }
    let explicit_alias = match optional_endpoint_alias(object, "backend_instance") {
        Ok(alias) => alias,
        Err(err) => return Err(err.into_json(method)),
    };
    if let Some(alias) = explicit_alias.as_deref()
        && !allowlist.allows_endpoint(alias)
    {
        return Err(remote_endpoint_not_allowed_json(method, alias));
    }

    if method == TERMINAL_LIST_METHOD {
        return Ok(());
    }

    let raw_ref = match optional_non_empty_string(object, "terminal_ref", 512) {
        Ok(value) => value,
        Err(err) => return Err(err.into_json(method)),
    };
    let raw_target = match optional_non_empty_string(object, "target", 256) {
        Ok(value) => value,
        Err(err) => return Err(err.into_json(method)),
    };
    let expected_generation = match optional_non_empty_string(object, "expected_generation", 256) {
        Ok(value) => value,
        Err(err) => return Err(err.into_json(method)),
    };

    let is_search = method == TERMINAL_SEARCH_METHOD;
    if raw_ref.is_none() && raw_target.is_none() {
        if is_search {
            if expected_generation.is_some() {
                return Err(TmuxError::new(
                    "invalid_params",
                    "expected_generation requires a single target or terminal_ref",
                )
                .into_json(method));
            }
            return Ok(());
        }
        return Err(TmuxError::new(
            "invalid_params",
            "requires 'target' (e.g. 'core:t1', 'tui:w1:p1', 'tmux:%0', 'rex:<session>/<block>') or 'terminal_ref'",
        )
        .into_json(method));
    }

    let visible_terminals = allowlist.project_terminals(terminals);
    let mut resolved_backend: Option<Backend> = None;
    let mut ref_identity: Option<(Backend, String, String)> = None;

    if let Some(reference) = raw_ref.as_deref() {
        let (backend, alias, object_id) = if reference.starts_with(CORE_REF_PREFIX) {
            let parsed = core_terminal::parse_core_terminal_ref(reference)
                .map_err(|err| err.into_json(method))?;
            (Backend::Core, parsed.backend_instance, parsed.address)
        } else if reference.starts_with(TUI_REF_PREFIX) {
            let parsed = tui_terminal::parse_tui_terminal_ref(reference)
                .map_err(|err| err.into_json(method))?;
            (Backend::Tui, parsed.backend_instance, parsed.pane_id)
        } else if reference.starts_with("tmux_ref_v1|") {
            let parsed = tmux_terminal::parse_terminal_ref(reference)
                .map_err(|err| err.into_json(method))?;
            (Backend::Tmux, parsed.backend_instance, parsed.pane_id)
        } else if reference.starts_with("rex_ref_v1|") {
            let parsed = rex_terminal::parse_terminal_ref(reference)
                .map_err(|err| rex_error_json(method, &err))?;
            (
                Backend::Rex,
                parsed.backend_instance,
                format!("{}/{}", parsed.session_id, parsed.block_id),
            )
        } else {
            return Err(TmuxError::new(
                "invalid_target",
                "malformed terminal_ref: expected 'core_ref_v1|...', 'tui_ref_v1|...', 'tmux_ref_v1|...', or 'rex_ref_v1|...'",
            )
            .into_json(method));
        };

        let Some(scope) = allowlist.endpoint_scope(&alias) else {
            return Err(remote_endpoint_not_allowed_json(method, &alias));
        };
        if !scope.allows(&object_id) {
            return Err(remote_object_not_allowed_json(method, &alias, &object_id));
        }
        if let Some(ea) = explicit_alias.as_deref()
            && ea != alias
        {
            return Err(TmuxError::new(
                "invalid_params",
                "backend_instance conflicts with terminal_ref endpoint",
            )
            .into_json(method));
        }
        resolved_backend = Some(backend);
        ref_identity = Some((backend, alias, object_id));
    }

    if let Some(target) = raw_target.as_deref() {
        if target.starts_with("core:") {
            let address =
                core_terminal::parse_core_target(target).map_err(|err| err.into_json(method))?;
            if let Some(ea) = explicit_alias.as_deref()
                && ea != CORE_BUILTIN_ALIAS
            {
                return Err(TmuxError::new(
                    "invalid_target",
                    "conflicting target hints: target/terminal_ref/backend_instance/expected_generation name different backends",
                )
                .into_json(method));
            }
            let Some(scope) = allowlist.endpoint_scope(CORE_BUILTIN_ALIAS) else {
                return Err(remote_endpoint_not_allowed_json(method, CORE_BUILTIN_ALIAS));
            };
            if !scope.allows(&address) {
                return Err(remote_object_not_allowed_json(
                    method,
                    CORE_BUILTIN_ALIAS,
                    &address,
                ));
            }
            if let Some((ref_backend, _, ref_obj)) = ref_identity.as_ref() {
                if *ref_backend != Backend::Core {
                    return Err(TmuxError::new(
                        "invalid_target",
                        "conflicting target hints: target/terminal_ref/backend_instance/expected_generation name different backends",
                    )
                    .into_json(method));
                }
                if ref_obj != &address {
                    return Err(TmuxError::new(
                        "invalid_params",
                        "target conflicts with terminal_ref object",
                    )
                    .into_json(method));
                }
            }
            resolved_backend = Some(Backend::Core);
        } else if target.starts_with("tui:") {
            let pane_id =
                tui_terminal::parse_tui_target(target).map_err(|err| err.into_json(method))?;
            if let Some(ea) = explicit_alias.as_deref()
                && ea != TUI_BUILTIN_ALIAS
            {
                return Err(TmuxError::new(
                    "invalid_target",
                    "conflicting target hints: target/terminal_ref/backend_instance/expected_generation name different backends",
                )
                .into_json(method));
            }
            let Some(scope) = allowlist.endpoint_scope(TUI_BUILTIN_ALIAS) else {
                return Err(remote_endpoint_not_allowed_json(method, TUI_BUILTIN_ALIAS));
            };
            if !scope.allows(&pane_id) {
                return Err(remote_object_not_allowed_json(
                    method,
                    TUI_BUILTIN_ALIAS,
                    &pane_id,
                ));
            }
            if let Some((ref_backend, _, ref_obj)) = ref_identity.as_ref() {
                if *ref_backend != Backend::Tui {
                    return Err(TmuxError::new(
                        "invalid_target",
                        "conflicting target hints: target/terminal_ref/backend_instance/expected_generation name different backends",
                    )
                    .into_json(method));
                }
                if ref_obj != &pane_id {
                    return Err(TmuxError::new(
                        "invalid_params",
                        "target conflicts with terminal_ref object",
                    )
                    .into_json(method));
                }
            }
            resolved_backend = Some(Backend::Tui);
        } else if target.starts_with("tmux:") {
            let parsed_target =
                tmux_terminal::parse_tmux_target(target).map_err(|err| err.into_json(method))?;
            if let Some((ref_backend, _, _)) = ref_identity.as_ref()
                && *ref_backend != Backend::Tmux
            {
                return Err(TmuxError::new(
                    "invalid_target",
                    "conflicting target hints: target/terminal_ref/backend_instance/expected_generation name different backends",
                )
                .into_json(method));
            }
            let alias = if let Some(ea) = explicit_alias.as_deref() {
                if !visible_terminals.tmux.contains_key(ea) {
                    return Err(TmuxError::new(
                        "invalid_target",
                        "conflicting target hints: target/terminal_ref/backend_instance/expected_generation name different backends",
                    )
                    .into_json(method));
                }
                ea.to_owned()
            } else if let Some((_, ref_alias, _)) = ref_identity.as_ref() {
                ref_alias.clone()
            } else {
                match visible_terminals.tmux.len() {
                    0 => return Err(remote_endpoint_not_allowed_json(method, "tmux")),
                    1 => visible_terminals
                        .tmux
                        .keys()
                        .next()
                        .cloned()
                        .unwrap_or_default(),
                    _ => {
                        return Err(TmuxError::new(
                            "ambiguous_endpoint",
                            "multiple allowed tmux endpoints are registered; specify 'backend_instance' or pass 'terminal_ref'",
                        )
                        .into_json(method));
                    }
                }
            };
            let Some(scope) = allowlist.endpoint_scope(&alias) else {
                return Err(remote_endpoint_not_allowed_json(method, &alias));
            };
            match parsed_target {
                tmux_terminal::TmuxTargetSelector::PaneId(pane_id) => {
                    if !scope.allows(&pane_id) {
                        return Err(remote_object_not_allowed_json(method, &alias, &pane_id));
                    }
                    if let Some((_, _, ref_obj)) = ref_identity.as_ref()
                        && ref_obj != &pane_id
                    {
                        return Err(TmuxError::new(
                            "invalid_params",
                            "target conflicts with terminal_ref pane_id",
                        )
                        .into_json(method));
                    }
                }
                tmux_terminal::TmuxTargetSelector::SessionWindowPane { .. } => {
                    if ref_identity.is_none() && *scope != EndpointObjectScope::AllObjects {
                        return Err(remote_object_not_allowed_json(method, &alias, target));
                    }
                }
            }
            resolved_backend = Some(Backend::Tmux);
        } else if target.starts_with("rex:") {
            let selector = rex_terminal::parse_rex_target_selector(target)
                .map_err(|err| rex_error_json(method, &err))?;
            if let Some((ref_backend, _, _)) = ref_identity.as_ref()
                && *ref_backend != Backend::Rex
            {
                return Err(TmuxError::new(
                    "invalid_target",
                    "conflicting target hints: target/terminal_ref/backend_instance/expected_generation name different backends",
                )
                .into_json(method));
            }
            let resolve_rex_alias = |embedded: Option<&str>| -> Result<String, Value> {
                if let Some(embedded_alias) = embedded {
                    if let Some(ea) = explicit_alias.as_deref()
                        && ea != embedded_alias
                    {
                        return Err(TmuxError::new(
                            "invalid_params",
                            "target alias conflicts with backend_instance",
                        )
                        .into_json(method));
                    }
                    return Ok(embedded_alias.to_owned());
                }
                if let Some(ea) = explicit_alias.as_deref() {
                    if !visible_terminals.rex.contains_key(ea) {
                        return Err(TmuxError::new(
                            "invalid_target",
                            "conflicting target hints: target/terminal_ref/backend_instance/expected_generation name different backends",
                        )
                        .into_json(method));
                    }
                    return Ok(ea.to_owned());
                }
                if let Some((_, ref_alias, _)) = ref_identity.as_ref() {
                    return Ok(ref_alias.clone());
                }
                match visible_terminals.rex.len() {
                    0 => Err(remote_endpoint_not_allowed_json(method, "rex")),
                    1 => Ok(visible_terminals
                        .rex
                        .keys()
                        .next()
                        .cloned()
                        .unwrap_or_default()),
                    _ => Err(TmuxError::new(
                        "ambiguous_endpoint",
                        "multiple allowed rex endpoints are registered; specify 'backend_instance' or pass 'terminal_ref'",
                    )
                    .into_json(method)),
                }
            };
            match selector {
                rex_terminal::RexTargetSelector::CanonicalBlock {
                    session_id,
                    block_id,
                } => {
                    let alias = resolve_rex_alias(None)?;
                    let Some(scope) = allowlist.endpoint_scope(&alias) else {
                        return Err(remote_endpoint_not_allowed_json(method, &alias));
                    };
                    let object_id = format!("{session_id}/{block_id}");
                    if !scope.allows(&object_id) {
                        return Err(remote_object_not_allowed_json(method, &alias, &object_id));
                    }
                    if let Some((_, _, ref_obj)) = ref_identity.as_ref()
                        && ref_obj != &object_id
                    {
                        return Err(TmuxError::new(
                            "invalid_params",
                            "target conflicts with terminal_ref object",
                        )
                        .into_json(method));
                    }
                }
                rex_terminal::RexTargetSelector::CanonicalSession { session_id } => {
                    if !is_search {
                        return Err(TmuxError::new(
                            "invalid_target",
                            "read requires a block component: rex:session:<uuid>/block:<uuid>",
                        )
                        .into_json(method));
                    }
                    let alias = resolve_rex_alias(None)?;
                    let Some(scope) = allowlist.endpoint_scope(&alias) else {
                        return Err(remote_endpoint_not_allowed_json(method, &alias));
                    };
                    if !scope.allows_rex_session(&session_id) {
                        return Err(remote_object_not_allowed_json(method, &alias, &session_id));
                    }
                }
                rex_terminal::RexTargetSelector::HumanSession { alias, .. } => {
                    if !is_search {
                        return Err(TmuxError::new(
                            "invalid_target",
                            "read requires a block component: rex:<alias>/<session-label>/<block-label>",
                        )
                        .into_json(method));
                    }
                    let alias = resolve_rex_alias(Some(&alias))?;
                    let Some(scope) = allowlist.endpoint_scope(&alias) else {
                        return Err(remote_endpoint_not_allowed_json(method, &alias));
                    };
                    if *scope != EndpointObjectScope::AllObjects {
                        return Err(remote_object_not_allowed_json(method, &alias, target));
                    }
                }
                rex_terminal::RexTargetSelector::HumanBlock { alias, .. } => {
                    let alias = resolve_rex_alias(Some(&alias))?;
                    let Some(scope) = allowlist.endpoint_scope(&alias) else {
                        return Err(remote_endpoint_not_allowed_json(method, &alias));
                    };
                    if ref_identity.is_none() && *scope != EndpointObjectScope::AllObjects {
                        return Err(remote_object_not_allowed_json(method, &alias, target));
                    }
                }
            }
            resolved_backend = Some(Backend::Rex);
        } else {
            return Err(TmuxError::new(
                "invalid_target",
                format!(
                    "target '{target}' is not a canonical terminal target ('core:...', 'tui:...', 'tmux:...', or 'rex:...')"
                ),
            )
            .into_json(method));
        }
    }

    if let (Some(expected_gen), Some(backend)) = (expected_generation.as_deref(), resolved_backend)
    {
        let gen_backend = if expected_gen.starts_with("tmuxgen_") {
            Some(Backend::Tmux)
        } else if expected_gen.starts_with("rexgen_") {
            Some(Backend::Rex)
        } else if expected_gen.starts_with("unix:") {
            Some(Backend::Core)
        } else if expected_gen.starts_with(TUI_GENERATION_PREFIX) {
            Some(Backend::Tui)
        } else {
            None
        };
        if let Some(gb) = gen_backend
            && gb != backend
        {
            return Err(TmuxError::new(
                "invalid_target",
                "conflicting target hints: target/terminal_ref/backend_instance/expected_generation name different backends",
            )
            .into_json(method));
        }
    }

    Ok(())
}

/// Pre-ledger admission check invoked by `mcp.rs` for non-loopback callers of
/// `herdr_mcp.terminal.*`.
///
/// Returns `Ok(allowlist_fingerprint)` when the request is admitted under
/// `config.terminals.remote_read_allowlist`, or `Err(refusal_json)` when it
/// must be refused before any ledger lookup/replay and before touching any
/// backend.
pub fn terminal_remote_read_admission_check(
    admitted_config: Option<&AdmittedBackendConfig>,
    method: &str,
    params: &Value,
) -> Result<String, Value> {
    if !crate::progressive_skills::is_terminal_readonly_method(method) {
        return Err(terminal_remote_caller_refusal(method));
    }
    let config = match load_config(admitted_config) {
        Ok(config) => config,
        Err(error) => return Err(router_error_json(method, "config_load_failed", error)),
    };
    let allowlist = match RemoteTerminalAllowlist::from_config(&config.terminals) {
        Ok(allowlist) => allowlist,
        Err(error) => return Err(router_error_json(method, "config_load_failed", error)),
    };
    admit_remote_terminal_read_request(&config.terminals, &allowlist, method, params)?;
    Ok(allowlist.scope_fingerprint())
}

// ---------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------

fn unselected_write_refusal(backend: Option<crate::config::RuntimeBackend>, method: &str) -> Value {
    if backend == Some(crate::config::RuntimeBackend::None) {
        crate::runtime_adapter::terminal_runtime_not_configured_error(method)
    } else {
        terminal_write_refusal(method)
    }
}

fn none_terminal_refusal(
    terminals: &TerminalsConfig,
    method: &str,
    params: &Value,
) -> Option<Value> {
    crate::runtime_adapter::none_terminal_namespace_admission(terminals, method, params).err()
}

fn terminal_readonly_call_for_caller(
    admitted_config: Option<&AdmittedBackendConfig>,
    backend: Option<crate::config::RuntimeBackend>,
    method: &str,
    params: &Value,
    is_remote_caller: bool,
    request_cancellation: Option<&AtomicBool>,
) -> Value {
    let config = match load_config(admitted_config) {
        Ok(config) => config,
        Err(error) => return router_error_json(method, "config_load_failed", error),
    };
    let effective_backend = backend.unwrap_or(config.runtime_backend);
    if effective_backend == crate::config::RuntimeBackend::None {
        // Two independent admissions share this chokepoint: namespace admission
        // admits built-in core/tui, registered tmux/rex, and bare list/search/run,
        // and the built-in PTY provider admits its own selector or a bare local list.
        let pty_admitted = !is_remote_caller
            && pty_terminal::SUPPORTED
            && (pty_terminal::selected(params)
                || method == TERMINAL_LIST_METHOD && params["backend_instance"].is_null());
        if let Some(refusal) = none_terminal_refusal(&config.terminals, method, params)
            && !pty_admitted
        {
            return refusal;
        }
    }
    let (core_config, tui_config) = (
        resolve_builtin_core_config(&config),
        resolve_builtin_tui_config(),
    );
    if !is_remote_caller {
        return terminal_readonly_call_with_access_and_options(
            &config.terminals,
            &core_config,
            &tui_config,
            TerminalReadAccess::LoopbackUnrestricted,
            method,
            params,
            Instant::now() + TERMINAL_OVERALL_DEADLINE,
            None,
            request_cancellation,
        );
    }
    let allowlist = match RemoteTerminalAllowlist::from_config(&config.terminals) {
        Ok(allowlist) => allowlist,
        Err(error) => return router_error_json(method, "config_load_failed", error),
    };
    terminal_readonly_call_with_access_and_options(
        &config.terminals,
        &core_config,
        &tui_config,
        TerminalReadAccess::RemoteAllowlist(&allowlist),
        method,
        params,
        Instant::now() + TERMINAL_OVERALL_DEADLINE,
        None,
        request_cancellation,
    )
}

/// Namespace entrypoint used by `herdr_call` dispatch: the three read methods
/// route across all configured backends; `terminal.{run,send,keys,kill}` route
/// to the built-in Core backend (`run`/`send`/`keys`, B4), registered Rex
/// endpoints (`run`/`send` only, B5), and registered tmux endpoints
/// (`run`/`send`/`keys`/`kill` on runtime-created panes, B7) with strict
/// receipt-based ownership admission, while other backends and write-shaped or
/// unknown verbs fail closed with `write_refused` before any backend interaction.
///
/// For non-loopback/remote callers:
/// - Read methods admitted by `config.terminals.remote_read_allowlist` execute
///   under the remote allowlist scope;
/// - `terminal.{run,send,keys}` (H1-6 Option A, gated upstream to relay callers)
///   enter B4 receipt-gated `terminal_write_call`;
/// - `terminal.kill`, other writes, and unknown verbs fail closed with
///   `local_loopback_required`.
pub fn terminal_namespace_call_for_caller(
    admitted_config: Option<&AdmittedBackendConfig>,
    method: &str,
    params: &Value,
    is_remote_caller: bool,
) -> Value {
    terminal_namespace_call_for_caller_with_backend(
        admitted_config,
        None,
        method,
        params,
        is_remote_caller,
    )
}

pub fn terminal_namespace_call_for_caller_with_backend(
    admitted_config: Option<&AdmittedBackendConfig>,
    backend: Option<crate::config::RuntimeBackend>,
    method: &str,
    params: &Value,
    is_remote_caller: bool,
) -> Value {
    terminal_namespace_call_for_caller_with_backend_and_cancellation(
        admitted_config,
        backend,
        method,
        params,
        is_remote_caller,
        None,
    )
}

pub fn terminal_namespace_call_for_caller_with_backend_and_cancellation(
    admitted_config: Option<&AdmittedBackendConfig>,
    backend: Option<crate::config::RuntimeBackend>,
    method: &str,
    params: &Value,
    is_remote_caller: bool,
    request_cancellation: Option<&AtomicBool>,
) -> Value {
    terminal_namespace_call_inner(
        admitted_config,
        backend,
        method,
        params,
        is_remote_caller,
        request_cancellation,
        None,
    )
}

pub fn terminal_namespace_call_for_mcp(
    admitted_config: Option<&AdmittedBackendConfig>,
    backend: Option<crate::config::RuntimeBackend>,
    method: &str,
    params: &Value,
    is_remote_caller: bool,
    request_cancellation: Option<&AtomicBool>,
    has_client_request_id: bool,
) -> Value {
    terminal_namespace_call_inner(
        admitted_config,
        backend,
        method,
        params,
        is_remote_caller,
        request_cancellation,
        Some(has_client_request_id),
    )
}

fn terminal_namespace_call_inner(
    admitted_config: Option<&AdmittedBackendConfig>,
    backend: Option<crate::config::RuntimeBackend>,
    method: &str,
    params: &Value,
    is_remote_caller: bool,
    request_cancellation: Option<&AtomicBool>,
    mcp_has_client_request_id: Option<bool>,
) -> Value {
    if pty_terminal::selected(params) {
        if is_remote_caller {
            return terminal_remote_caller_refusal(method);
        }
        if !pty_terminal::SUPPORTED {
            return router_error_json(
                method,
                "pty_unsupported_platform",
                "built-in PTY is supported on macOS and Linux",
            );
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            if method == TERMINAL_RUN_METHOD
                || crate::progressive_skills::is_terminal_write_method(method)
            {
                if let Err(refusal) = crate::mutation::check_global(method) {
                    return refusal;
                }
                let config = match load_config(admitted_config) {
                    Ok(config) => config,
                    Err(error) => return router_error_json(method, "config_load_failed", error),
                };
                let Some(object) = params.as_object() else {
                    return router_error_json(method, "invalid_params", "params must be an object");
                };
                let alias = match optional_endpoint_alias(object, "backend_instance") {
                    Ok(alias) => alias,
                    Err(err) => return err.into_json(method),
                };
                if alias
                    .as_deref()
                    .is_some_and(|alias| alias != pty_terminal::ALIAS)
                    || config.terminals.tmux.contains_key(pty_terminal::ALIAS)
                    || config.terminals.rex.contains_key(pty_terminal::ALIAS)
                {
                    return router_error_json(
                        method,
                        "ambiguous_endpoint",
                        "PTY selector conflicts with an existing endpoint",
                    );
                }
                if method == TERMINAL_RUN_METHOD && alias.as_deref() == Some(pty_terminal::ALIAS) {
                    let mut resp = pty_terminal::run(params);
                    attach_selection_echo_if_dispatched(
                        &mut resp,
                        TerminalBackendKind::Pty,
                        pty_terminal::ALIAS,
                        "explicit",
                        "explicit_backend_instance",
                    );
                    return resp;
                }
                if method == TERMINAL_LABEL_METHOD {
                    return pty_terminal::label(method, params);
                }
                if method == TERMINAL_RM_METHOD {
                    return pty_terminal::rm(method, params);
                }
                if method == TERMINAL_PUT_METHOD {
                    return pty_terminal::put(method, params);
                }
                if method == TERMINAL_EXEC_METHOD {
                    return pty_terminal::exec(
                        method,
                        params,
                        Instant::now() + TERMINAL_OVERALL_DEADLINE,
                    );
                }
                if method == TERMINAL_DISPATCH_AGENT_METHOD {
                    return pty_terminal::dispatch_agent(
                        method,
                        params,
                        Instant::now() + TERMINAL_OVERALL_DEADLINE,
                    );
                }
                if matches!(
                    method,
                    TERMINAL_SEND_METHOD | TERMINAL_KEYS_METHOD | TERMINAL_KILL_METHOD
                ) {
                    return pty_terminal::write(
                        method,
                        params,
                        Instant::now() + TERMINAL_OVERALL_DEADLINE,
                    );
                }
                return terminal_write_refusal(method);
            }
            if method == TERMINAL_GET_METHOD {
                return pty_get(method, params);
            }
        }
    }
    if is_remote_caller {
        if crate::progressive_skills::is_terminal_readonly_method(method) {
            return terminal_readonly_call_for_caller(
                admitted_config,
                backend,
                method,
                params,
                true,
                request_cancellation,
            );
        }
        if crate::progressive_skills::is_terminal_relay_write_method(method) {
            return terminal_write_call(
                admitted_config,
                backend,
                method,
                params,
                true,
                mcp_has_client_request_id,
            );
        }
        return terminal_remote_caller_refusal(method);
    }
    if crate::progressive_skills::is_terminal_readonly_method(method) {
        return terminal_readonly_call_for_caller(
            admitted_config,
            backend,
            method,
            params,
            false,
            request_cancellation,
        );
    }
    if crate::progressive_skills::is_terminal_write_method(method) {
        return terminal_write_call(
            admitted_config,
            backend,
            method,
            params,
            false,
            mcp_has_client_request_id,
        );
    }
    terminal_write_refusal(method)
}

#[allow(dead_code)]
pub fn terminal_namespace_call(
    admitted_config: Option<&AdmittedBackendConfig>,
    method: &str,
    params: &Value,
) -> Value {
    terminal_namespace_call_for_caller(admitted_config, method, params, false)
}

#[cfg(test)]
thread_local! {
    static TMUX_WRITE_BIN_OVERRIDE: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

fn resolve_tmux_binary_for_write() -> Result<std::path::PathBuf, TmuxError> {
    #[cfg(test)]
    if let Some(path) = TMUX_WRITE_BIN_OVERRIDE.with(|slot| slot.borrow().clone()) {
        return Ok(path);
    }
    resolve_tmux_binary()
}

/// Server-side unified delivery settlement applied once at the write router exit.
/// Ensures `accepted` never reports `ok: true` or `retryable: true`, and
/// `unknown` / `not_delivered` never report `ok: true`.
fn settle_write_outcome(method: &str, mut response: Value) -> Value {
    let Some(obj) = response.as_object_mut() else {
        return response;
    };
    obj.entry("method".to_owned())
        .or_insert_with(|| json!(method));
    match obj.get("delivery_state").and_then(Value::as_str) {
        Some("accepted") => {
            obj.insert("ok".to_owned(), json!(false));
            obj.insert("code".to_owned(), json!("delivery_accepted"));
            obj.insert("retryable".to_owned(), json!(false));
            obj.insert("fallback_allowed".to_owned(), json!(false));
        }
        Some("unknown") | Some("delivery_unknown") => {
            obj.insert("ok".to_owned(), json!(false));
            obj.insert("retryable".to_owned(), json!(false));
            obj.insert("fallback_allowed".to_owned(), json!(false));
        }
        Some("not_delivered") => {
            obj.insert("ok".to_owned(), json!(false));
        }
        _ => {}
    }
    response
}

/// Receipt-gated write entrypoint for `herdr_mcp.terminal.{run,send,keys,kill}`
/// (Core in B4, Rex `run`/`send`/`keys` in B5/PAR2, tmux `run`/`send`/`keys`/`kill` in B7).
/// Other backends and bare calls without an explicit selector fail closed with
/// `write_refused` before touching any backend or state store.
fn terminal_write_call(
    admitted_config: Option<&AdmittedBackendConfig>,
    backend: Option<crate::config::RuntimeBackend>,
    method: &str,
    params: &Value,
    is_remote_caller: bool,
    mcp_has_client_request_id: Option<bool>,
) -> Value {
    let raw = terminal_write_call_inner(
        admitted_config,
        backend,
        method,
        params,
        is_remote_caller,
        mcp_has_client_request_id,
    );
    settle_write_outcome(method, raw)
}

fn selection_kind_str(kind: TerminalBackendKind) -> &'static str {
    match kind {
        TerminalBackendKind::Tui => "tui",
        TerminalBackendKind::Core => "core",
        TerminalBackendKind::Tmux => "tmux",
        TerminalBackendKind::Rex => "rex",
        TerminalBackendKind::Pty => "pty",
    }
}

fn has_backend_alias_collision(terminals: &TerminalsConfig, alias: &str) -> bool {
    let matches = usize::from(alias == CORE_BUILTIN_ALIAS)
        + usize::from(alias == TUI_BUILTIN_ALIAS)
        + usize::from(alias == pty_terminal::ALIAS)
        + usize::from(terminals.rex.contains_key(alias))
        + usize::from(terminals.tmux.contains_key(alias));
    matches > 1
}

fn attach_selection_echo_if_dispatched(
    response: &mut Value,
    kind: TerminalBackendKind,
    instance: &str,
    mode: &str,
    why: &str,
) {
    let dispatched = response["ok"] == json!(true)
        || response
            .get("delivery_state")
            .and_then(Value::as_str)
            .is_some_and(|state| state != "not_delivered");
    if !dispatched {
        return;
    }
    if let Some(obj) = response.as_object_mut() {
        obj.insert(
            "selected_backend".to_owned(),
            json!({
                "kind": selection_kind_str(kind),
                "instance": instance,
            }),
        );
        obj.insert("selection_mode".to_owned(), json!(mode));
        obj.insert("selection_why".to_owned(), json!(why));
    }
}

fn selection_refusal_json(
    method: &str,
    code: &'static str,
    message: impl Into<String>,
    candidates: Vec<Value>,
) -> Value {
    json!({
        "ok": false,
        "code": code,
        "method": method,
        "runtime": "terminal",
        "requested_verb": "run",
        "fallback_allowed": false,
        "delivery_state": "not_delivered",
        "retryable": false,
        "message": message.into(),
        "candidates": candidates,
    })
}

fn dispatch_selected_terminal_run(
    config: &Config,
    kind: TerminalBackendKind,
    alias: &str,
    method: &str,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    if has_backend_alias_collision(&config.terminals, alias) {
        return router_error_json(
            method,
            "ambiguous_endpoint",
            format!("endpoint alias '{alias}' conflicts across multiple terminal backends"),
        );
    }
    match kind {
        TerminalBackendKind::Core => {
            let core_config = resolve_builtin_core_config(config);
            let mut store = match core_terminal::open_default_state_store() {
                Ok(store) => store,
                Err(error) => return router_error_json(method, "state_store_unavailable", error),
            };
            core_terminal::handle_run(&core_config, &mut store, object, deadline)
        }
        TerminalBackendKind::Tui => {
            let tui_config = resolve_builtin_tui_config();
            tui_terminal_write(&tui_config, method, object, deadline)
        }
        TerminalBackendKind::Rex => {
            let Some(socket_path) = config.terminals.rex.get(alias) else {
                return terminal_write_refusal(method);
            };
            let endpoint = match rex_endpoint_for(alias, socket_path) {
                Ok(endpoint) => endpoint,
                Err(err) => return router_error_json(method, err.code, err.message),
            };
            rex_terminal::handle_run(&endpoint, object, deadline)
        }
        TerminalBackendKind::Tmux => {
            let Some(socket_path) = config.terminals.tmux.get(alias) else {
                return terminal_write_refusal(method);
            };
            if !config.terminals.tmux_write_opt_in.contains(alias) {
                return router_error_json(
                    method,
                    "write_opt_in_required",
                    format!("tmux endpoint '{alias}' requires explicit write opt-in"),
                );
            }
            let tmux_bin = match resolve_tmux_binary_for_write() {
                Ok(bin) => bin,
                Err(err) => return err.into_json(method),
            };
            let mut store = match core_terminal::open_default_state_store() {
                Ok(store) => store,
                Err(error) => return router_error_json(method, "state_store_unavailable", error),
            };
            tmux_terminal::handle_run(&tmux_bin, alias, socket_path, &mut store, object, deadline)
        }
        TerminalBackendKind::Pty => {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                pty_terminal::run(&Value::Object(object.clone()))
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                router_error_json(
                    method,
                    "pty_unsupported_platform",
                    "built-in PTY is supported on macOS and Linux",
                )
            }
        }
    }
}

fn dispatch_explicit_terminal_run(
    config: &Config,
    alias: &str,
    method: &str,
    object: &Map<String, Value>,
    deadline: Instant,
) -> (Option<TerminalBackendKind>, Value) {
    if has_backend_alias_collision(&config.terminals, alias) {
        return (
            None,
            router_error_json(
                method,
                "ambiguous_endpoint",
                format!("endpoint alias '{alias}' is registered for multiple backends"),
            ),
        );
    }
    if alias == CORE_BUILTIN_ALIAS {
        return (
            Some(TerminalBackendKind::Core),
            dispatch_selected_terminal_run(
                config,
                TerminalBackendKind::Core,
                alias,
                method,
                object,
                deadline,
            ),
        );
    }
    if alias == TUI_BUILTIN_ALIAS {
        return (
            Some(TerminalBackendKind::Tui),
            dispatch_selected_terminal_run(
                config,
                TerminalBackendKind::Tui,
                alias,
                method,
                object,
                deadline,
            ),
        );
    }
    if config.terminals.rex.contains_key(alias) {
        return (
            Some(TerminalBackendKind::Rex),
            dispatch_selected_terminal_run(
                config,
                TerminalBackendKind::Rex,
                alias,
                method,
                object,
                deadline,
            ),
        );
    }
    if config.terminals.tmux.contains_key(alias) {
        return (
            Some(TerminalBackendKind::Tmux),
            dispatch_selected_terminal_run(
                config,
                TerminalBackendKind::Tmux,
                alias,
                method,
                object,
                deadline,
            ),
        );
    }
    (None, terminal_write_refusal(method))
}

fn declarative_terminal_run(
    admitted_config: Option<&AdmittedBackendConfig>,
    method: &str,
    object: &Map<String, Value>,
    deadline: Instant,
    is_remote_caller: bool,
    mcp_has_client_request_id: Option<bool>,
) -> Value {
    if ["target", "terminal_ref", "expected_generation"]
        .iter()
        .any(|key| object.get(*key).is_some_and(|v| !v.is_null()))
    {
        return router_error_json(
            method,
            "invalid_params",
            "herdr_mcp.terminal.run without backend_instance cannot specify target, terminal_ref, or expected_generation",
        );
    }
    if let Err(refusal) = crate::mutation::check_global(method) {
        return refusal;
    }
    if is_remote_caller {
        return selection_refusal_json(
            method,
            "capability_unavailable",
            "unselected terminal.run is not available for remote callers; pass an explicit backend_instance",
            Vec::new(),
        );
    }
    let config = match load_config(admitted_config) {
        Ok(config) => config,
        Err(error) => return router_error_json(method, "config_load_failed", error),
    };
    let core_config = resolve_builtin_core_config(&config);
    let tui_config = resolve_builtin_tui_config();
    let list_resp = handle_list_with_builtins_and_options(
        &config.terminals,
        &core_config,
        &tui_config,
        TerminalReadAccess::LoopbackUnrestricted,
        &json!({}),
        None,
        deadline,
        resolve_tmux_binary_for_write,
        None,
        ListOutput::Providers(None),
    );
    let providers = list_resp["providers"]
        .as_array()
        .cloned()
        .unwrap_or_default();

    let mut candidates = Vec::new();
    let mut eligible_external: Vec<(TerminalBackendKind, String)> = Vec::new();
    let mut eligible_pty: Option<String> = None;

    for provider in &providers {
        let Some(kind_str) = provider.get("kind").and_then(Value::as_str) else {
            continue;
        };
        let Some(instance) = provider.get("instance").and_then(Value::as_str) else {
            continue;
        };
        let kind = match kind_str {
            "herdr-core" | "core" => TerminalBackendKind::Core,
            "tui" => TerminalBackendKind::Tui,
            "rex" => TerminalBackendKind::Rex,
            "tmux" => TerminalBackendKind::Tmux,
            "pty" => TerminalBackendKind::Pty,
            _ => continue,
        };
        let normalized_kind = selection_kind_str(kind);
        let run_cap = provider
            .get("capabilities")
            .and_then(|c| c.get("run"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let alias_conflict = has_backend_alias_collision(&config.terminals, instance);
        let eligible = run_cap == "supported" && !alias_conflict;
        if eligible {
            candidates.push(json!({
                "kind": normalized_kind,
                "instance": instance,
                "eligible": true,
                "reason": "eligible",
            }));
            if kind == TerminalBackendKind::Pty {
                eligible_pty = Some(instance.to_owned());
            } else {
                eligible_external.push((kind, instance.to_owned()));
            }
        } else {
            let reason = if alias_conflict {
                "ambiguous_endpoint"
            } else {
                provider
                    .get("probe_reason")
                    .and_then(|r| r.get("run"))
                    .and_then(Value::as_str)
                    .or_else(|| provider.get("reason").and_then(Value::as_str))
                    .unwrap_or(run_cap)
            };
            candidates.push(json!({
                "kind": normalized_kind,
                "instance": instance,
                "eligible": false,
                "reason": reason,
                "missing_capability": "run",
            }));
        }
    }

    let (chosen_kind, chosen_instance, selection_mode, selection_why) = if eligible_external.len()
        == 1
    {
        let (kind, instance) = eligible_external.remove(0);
        (
            kind,
            instance,
            "auto_unique",
            "single_eligible_external_backend",
        )
    } else if eligible_external.len() >= 2 {
        let matched = config
            .terminals
            .default_run_backend
            .as_deref()
            .and_then(|pref| crate::config::parse_default_run_backend(pref).ok())
            .and_then(|(pref_kind, pref_alias)| {
                let mut matches: Vec<(TerminalBackendKind, String)> = eligible_external
                    .iter()
                    .filter(|(k, inst)| {
                        *k == pref_kind && pref_alias.is_none_or(|alias| alias == inst.as_str())
                    })
                    .cloned()
                    .collect();
                (matches.len() == 1).then(|| matches.remove(0))
            });
        if let Some((kind, instance)) = matched {
            (kind, instance, "policy_default", "configured_default")
        } else {
            return selection_refusal_json(
                method,
                "ambiguous_backend",
                "multiple external terminal backends are eligible for terminal.run; pass backend_instance or configure terminals.default_run_backend",
                candidates,
            );
        }
    } else if pty_terminal::SUPPORTED
        && let Some(pty_instance) = eligible_pty
    {
        if mcp_has_client_request_id == Some(false) {
            return router_error_json(
                method,
                "invalid_params",
                "PTY writes require client_request_id",
            );
        }
        (
            TerminalBackendKind::Pty,
            pty_instance,
            "fallback",
            "no_external_terminal_available_using_builtin_pty",
        )
    } else {
        return selection_refusal_json(
            method,
            "capability_unavailable",
            "no eligible terminal backend supports terminal.run",
            candidates,
        );
    };

    let mut patched = object.clone();
    patched.insert("backend_instance".to_owned(), json!(chosen_instance));
    let mut response = dispatch_selected_terminal_run(
        &config,
        chosen_kind,
        &chosen_instance,
        method,
        &patched,
        deadline,
    );
    attach_selection_echo_if_dispatched(
        &mut response,
        chosen_kind,
        &chosen_instance,
        selection_mode,
        selection_why,
    );
    response
}

fn terminal_write_call_inner(
    admitted_config: Option<&AdmittedBackendConfig>,
    backend: Option<crate::config::RuntimeBackend>,
    method: &str,
    params: &Value,
    is_remote_caller: bool,
    mcp_has_client_request_id: Option<bool>,
) -> Value {
    let deadline = Instant::now() + TERMINAL_OVERALL_DEADLINE;
    let Some(object) = params.as_object() else {
        return router_error_json(
            method,
            "invalid_params",
            format!("{method} params must be a JSON object"),
        );
    };
    if let Err(err) = reject_cross_machine(object) {
        return router_error_json(method, err.code, err.message);
    }
    if method == TERMINAL_RUN_METHOD {
        let alias = match optional_endpoint_alias(object, "backend_instance") {
            Ok(alias) => alias,
            Err(err) => return router_error_json(method, err.code, err.message),
        };
        let Some(alias) = alias else {
            return declarative_terminal_run(
                admitted_config,
                method,
                object,
                deadline,
                is_remote_caller,
                mcp_has_client_request_id,
            );
        };
        let config = match load_config(admitted_config) {
            Ok(config) => config,
            Err(error) => return router_error_json(method, "config_load_failed", error),
        };
        if backend.unwrap_or(config.runtime_backend) == crate::config::RuntimeBackend::None
            && let Some(refusal) = none_terminal_refusal(&config.terminals, method, params)
        {
            return refusal;
        }
        let (kind, mut resp) =
            dispatch_explicit_terminal_run(&config, &alias, method, object, deadline);
        if let Some(kind) = kind {
            attach_selection_echo_if_dispatched(
                &mut resp,
                kind,
                &alias,
                "explicit",
                "explicit_backend_instance",
            );
        }
        return resp;
    }

    // `terminal.{send,keys,kill}`: refuse bare calls with no backend/target hint.
    let has_any_selector = object.get("target").is_some_and(|v| !v.is_null())
        || object.get("terminal_ref").is_some_and(|v| !v.is_null())
        || object.get("backend_instance").is_some_and(|v| !v.is_null())
        || object
            .get("expected_generation")
            .is_some_and(|v| !v.is_null());
    if !has_any_selector {
        return unselected_write_refusal(backend, method);
    }

    let config = match load_config(admitted_config) {
        Ok(config) => config,
        Err(error) => return router_error_json(method, "config_load_failed", error),
    };
    let effective_backend = backend.unwrap_or(config.runtime_backend);
    if effective_backend == crate::config::RuntimeBackend::None
        && let Some(refusal) = none_terminal_refusal(&config.terminals, method, params)
    {
        return refusal;
    }
    let (core_config, tui_config) = (
        resolve_builtin_core_config(&config),
        resolve_builtin_tui_config(),
    );
    match discriminate_single_route(&config.terminals, &core_config, &tui_config, object) {
        Ok(SingleRoute::Pty) => terminal_write_refusal(method),
        Ok(SingleRoute::Core) => {
            let mut store = match core_terminal::open_default_state_store() {
                Ok(store) => store,
                Err(error) => return router_error_json(method, "state_store_unavailable", error),
            };
            match method {
                TERMINAL_SEND_METHOD => {
                    core_terminal::handle_send(&core_config, &store, object, deadline)
                }
                TERMINAL_KEYS_METHOD => {
                    core_terminal::handle_keys(&core_config, &store, object, deadline)
                }
                TERMINAL_KILL_METHOD => {
                    core_terminal::handle_kill(&core_config, &mut store, object, deadline)
                }
                TERMINAL_RM_METHOD => {
                    core_terminal::handle_rm(&core_config, &mut store, object, deadline)
                }
                TERMINAL_LABEL_METHOD => {
                    core_terminal::handle_label(&core_config, &mut store, object, deadline)
                }
                TERMINAL_PUT_METHOD => {
                    core_terminal::handle_routed_put(&core_config, &store, object, deadline)
                }
                TERMINAL_EXEC_METHOD => {
                    core_terminal::handle_exec(&core_config, &store, object, deadline)
                }
                TERMINAL_DISPATCH_AGENT_METHOD => {
                    core_terminal::handle_dispatch_agent(&core_config, &mut store, object, deadline)
                }
                _ => terminal_write_refusal(method),
            }
        }
        Ok(SingleRoute::Rex(_)) => {
            if !matches!(
                method,
                TERMINAL_SEND_METHOD
                    | TERMINAL_KEYS_METHOD
                    | TERMINAL_KILL_METHOD
                    | TERMINAL_LABEL_METHOD
                    | TERMINAL_PUT_METHOD
                    | TERMINAL_EXEC_METHOD
                    | TERMINAL_DISPATCH_AGENT_METHOD
            ) {
                return terminal_write_refusal(method);
            }
            if is_remote_caller && matches!(method, TERMINAL_KEYS_METHOD | TERMINAL_KILL_METHOD) {
                return terminal_remote_caller_refusal(method);
            }
            // Rex writes require an explicit `backend_instance` selector so
            // unconditional writes are never routed implicitly across endpoints.
            let explicit_alias = match optional_endpoint_alias(object, "backend_instance") {
                Ok(Some(alias)) => alias,
                Ok(None) => {
                    let msg = match method {
                        TERMINAL_SEND_METHOD => {
                            "herdr_mcp.terminal.send on Rex is unconditional (no 'if' equivalent) and requires an explicit 'backend_instance' selector"
                        }
                        TERMINAL_KILL_METHOD => {
                            "herdr_mcp.terminal.kill on Rex requires an explicit 'backend_instance' selector"
                        }
                        TERMINAL_LABEL_METHOD => {
                            "herdr_mcp.terminal.label on Rex requires an explicit 'backend_instance' selector"
                        }
                        TERMINAL_PUT_METHOD => {
                            "herdr_mcp.terminal.put on Rex requires an explicit 'backend_instance' selector"
                        }
                        TERMINAL_EXEC_METHOD => {
                            "herdr_mcp.terminal.exec on Rex requires an explicit 'backend_instance' selector"
                        }
                        TERMINAL_DISPATCH_AGENT_METHOD => {
                            "herdr_mcp.terminal.dispatch_agent on Rex requires an explicit 'backend_instance' selector"
                        }
                        _ => {
                            "herdr_mcp.terminal.keys on Rex requires an explicit 'backend_instance' selector"
                        }
                    };
                    return rex_terminal::RexWriteError::not_sent("invalid_params", msg)
                        .into_json(method);
                }
                Err(err) => return router_error_json(method, err.code, err.message),
            };
            let Some(socket_path) = config.terminals.rex.get(&explicit_alias) else {
                return router_error_json(
                    method,
                    "endpoint_not_registered",
                    format!(
                        "rex endpoint '{explicit_alias}' is not registered in config.terminals.rex"
                    ),
                );
            };
            let endpoint = match rex_endpoint_for(&explicit_alias, socket_path) {
                Ok(endpoint) => endpoint,
                Err(err) => return router_error_json(method, err.code, err.message),
            };
            match method {
                TERMINAL_SEND_METHOD => rex_terminal::handle_send(&endpoint, object, deadline),
                TERMINAL_KEYS_METHOD => rex_terminal::handle_keys(&endpoint, object, deadline),
                TERMINAL_KILL_METHOD => rex_terminal::handle_kill(&endpoint, object, deadline),
                TERMINAL_LABEL_METHOD => rex_terminal::handle_label(&endpoint, object, deadline),
                TERMINAL_PUT_METHOD => rex_terminal::handle_put(&endpoint, object, deadline),
                TERMINAL_EXEC_METHOD => rex_terminal::handle_exec(&endpoint, object, deadline),
                TERMINAL_DISPATCH_AGENT_METHOD => {
                    rex_terminal::handle_dispatch_agent(&endpoint, object, deadline)
                }
                _ => terminal_write_refusal(method),
            }
        }
        Ok(SingleRoute::Tmux) => {
            if let Err(refusal) = admit_tmux_write(&config.terminals, object, method) {
                return refusal;
            }
            let tmux_bin = match resolve_tmux_binary_for_write() {
                Ok(bin) => bin,
                Err(err) => return err.into_json(method),
            };
            match method {
                TERMINAL_SEND_METHOD => {
                    let store = match core_terminal::open_default_state_store() {
                        Ok(store) => store,
                        Err(error) => {
                            return router_error_json(method, "state_store_unavailable", error);
                        }
                    };
                    tmux_terminal::handle_send(
                        &config.terminals,
                        &tmux_bin,
                        &store,
                        object,
                        deadline,
                    )
                }
                TERMINAL_KEYS_METHOD => {
                    let store = match core_terminal::open_default_state_store() {
                        Ok(store) => store,
                        Err(error) => {
                            return router_error_json(method, "state_store_unavailable", error);
                        }
                    };
                    tmux_terminal::handle_keys(
                        &config.terminals,
                        &tmux_bin,
                        &store,
                        object,
                        deadline,
                    )
                }
                TERMINAL_KILL_METHOD => {
                    let mut store = match core_terminal::open_default_state_store() {
                        Ok(store) => store,
                        Err(error) => {
                            return router_error_json(method, "state_store_unavailable", error);
                        }
                    };
                    tmux_terminal::handle_kill(
                        &config.terminals,
                        &tmux_bin,
                        &mut store,
                        object,
                        deadline,
                    )
                }
                TERMINAL_LABEL_METHOD => {
                    let mut store = match core_terminal::open_default_state_store() {
                        Ok(store) => store,
                        Err(error) => {
                            return router_error_json(method, "state_store_unavailable", error);
                        }
                    };
                    tmux_terminal::handle_label(
                        &config.terminals,
                        &tmux_bin,
                        &mut store,
                        object,
                        deadline,
                    )
                }
                TERMINAL_PUT_METHOD => {
                    let store = match core_terminal::open_default_state_store() {
                        Ok(store) => store,
                        Err(error) => {
                            return router_error_json(method, "state_store_unavailable", error);
                        }
                    };
                    tmux_terminal::handle_put(
                        &config.terminals,
                        &tmux_bin,
                        &store,
                        object,
                        deadline,
                    )
                }
                TERMINAL_EXEC_METHOD => {
                    let store = match core_terminal::open_default_state_store() {
                        Ok(store) => store,
                        Err(error) => {
                            return router_error_json(method, "state_store_unavailable", error);
                        }
                    };
                    tmux_terminal::handle_exec(
                        &config.terminals,
                        &tmux_bin,
                        &store,
                        object,
                        deadline,
                    )
                }
                TERMINAL_DISPATCH_AGENT_METHOD => {
                    let mut store = match core_terminal::open_default_state_store() {
                        Ok(store) => store,
                        Err(error) => {
                            return router_error_json(method, "state_store_unavailable", error);
                        }
                    };
                    tmux_terminal::handle_dispatch_agent(
                        &config.terminals,
                        &tmux_bin,
                        &mut store,
                        object,
                        deadline,
                    )
                }
                _ => terminal_write_refusal(method),
            }
        }
        Ok(SingleRoute::Tui) => tui_terminal_write(&tui_config, method, object, deadline),
        Err(err) if err.code == "invalid_target" => {
            router_error_json(method, err.code, err.message)
        }
        Err(err)
            if err.code == "ambiguous_endpoint"
                && (object
                    .get("target")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.starts_with("tmux:"))
                    || object
                        .get("terminal_ref")
                        .and_then(Value::as_str)
                        .is_some_and(|r| r.starts_with("tmux_ref_v1|"))) =>
        {
            err.into_json(method)
        }
        Err(err)
            if matches!(method, TERMINAL_SEND_METHOD | TERMINAL_KEYS_METHOD)
                && err.code == "ambiguous_endpoint"
                && object.get("backend_instance").is_none_or(Value::is_null)
                && (object
                    .get("target")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.starts_with("rex:"))
                    || object
                        .get("terminal_ref")
                        .and_then(Value::as_str)
                        .is_some_and(|r| r.starts_with("rex_ref_v1|"))) =>
        {
            let msg = if method == TERMINAL_SEND_METHOD {
                "herdr_mcp.terminal.send on Rex is unconditional (no 'if' equivalent) and requires an explicit 'backend_instance' selector"
            } else {
                "herdr_mcp.terminal.keys on Rex requires an explicit 'backend_instance' selector"
            };
            rex_terminal::RexWriteError::not_sent("invalid_params", msg).into_json(method)
        }
        Err(_) => terminal_write_refusal(method),
    }
}

const TUI_CREATION_RECEIPT_KIND: &str = "terminal_tui_creation_receipt";

fn tui_terminal_write(
    config: &TuiEndpointConfig,
    method: &str,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    if let Err(refusal) = crate::mutation::check_global(method) {
        return refusal;
    }
    let TuiEndpointConfig::Configured(socket_path) = config else {
        return tui_terminal::TuiError::new(
            "tui_unconfigured",
            "Herdr TUI socket path is not configured",
        )
        .into_json(method);
    };
    if Instant::now() >= deadline {
        return tui_terminal::TuiError::deadline_exceeded("terminal write deadline exceeded")
            .into_json(method);
    }
    let mut store = match core_terminal::open_default_state_store() {
        Ok(store) => store,
        Err(error) => return router_error_json(method, "state_store_unavailable", error),
    };
    if method == TERMINAL_PUT_METHOD {
        for key in object.keys() {
            if !matches!(
                key.as_str(),
                "machine"
                    | "backend_instance"
                    | "target"
                    | "terminal_ref"
                    | "expected_generation"
                    | "source_path"
                    | "content_base64"
                    | "name"
            ) {
                return tui_terminal::TuiError::new(
                    "invalid_params",
                    format!("{method} does not accept parameter '{key}'"),
                )
                .into_json(method);
            }
        }
        let receipt = match tui_creation_receipt(&mut store, socket_path, object, method, deadline)
        {
            Ok(receipt) => receipt,
            Err(error) => return error,
        };
        let Some(receipt_cwd) = receipt
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            return tui_terminal::TuiError::new(
                "put_cwd_missing",
                "TUI creation receipt has no working directory; pass cwd on terminal.run",
            )
            .into_json(method);
        };
        let payload = match crate::terminal_ops::extract_and_validate_put_payload(object) {
            Ok(payload) => payload,
            Err(err) => {
                return json!({
                    "ok": false,
                    "code": err.code,
                    "method": method,
                    "runtime": "tui",
                    "delivery_state": err.delivery_state,
                    "retryable": false,
                    "fallback_allowed": false,
                    "message": err.message,
                });
            }
        };
        let receipt_op_id = receipt["op_id"].as_str().unwrap_or("tui_run");
        let published = match crate::terminal_ops::publish_put_to_receipt_inbox(
            receipt_cwd,
            receipt_op_id,
            &payload,
        ) {
            Ok(path) => path,
            Err(err) => {
                return json!({
                    "ok": false,
                    "code": err.code,
                    "method": method,
                    "runtime": "tui",
                    "delivery_state": err.delivery_state,
                    "retryable": false,
                    "fallback_allowed": false,
                    "message": err.message,
                });
            }
        };
        return json!({
            "ok": true,
            "method": method,
            "runtime": "tui",
            "backend_kind": "tui",
            "backend_instance": TUI_BUILTIN_ALIAS,
            "delivery_state": "delivered",
            "fallback_allowed": false,
            "creation_receipt_op_id": receipt_op_id,
            "pane_id": receipt["pane_id"],
            "target": format!("tui:{}", receipt["pane_id"].as_str().unwrap_or_default()),
            "name": payload.name,
            "path": published.to_string_lossy(),
            "bytes": payload.bytes.len(),
            "sha256": payload.sha256,
            "source_root": payload
                .source_root
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
        });
    }
    if method == TERMINAL_EXEC_METHOD {
        for key in object.keys() {
            if !matches!(
                key.as_str(),
                "machine"
                    | "backend_instance"
                    | "target"
                    | "terminal_ref"
                    | "expected_generation"
                    | "argv"
                    | "cwd"
                    | "confirm_timeout_ms"
            ) {
                return tui_terminal::TuiError::new(
                    "invalid_params",
                    format!("{method} does not accept parameter '{key}'"),
                )
                .into_json(method);
            }
        }
        let argv = match crate::terminal_ops::validate_exec_argv(object) {
            Ok(argv) => argv,
            Err(err) => {
                return tui_terminal::TuiError::new(err.code, err.message).into_json(method);
            }
        };
        let confirm_timeout = match crate::terminal_ops::parse_exec_confirm_timeout(object) {
            Ok(t) => t,
            Err(err) => {
                return tui_terminal::TuiError::new(err.code, err.message).into_json(method);
            }
        };
        let receipt = match tui_creation_receipt(&mut store, socket_path, object, method, deadline)
        {
            Ok(receipt) => receipt,
            Err(error) => return error,
        };
        let receipt_op_id = receipt["op_id"].as_str().unwrap_or("tui_run");
        let shell = match crate::terminal_ops::verify_managed_shell_ready(&store, receipt_op_id) {
            Ok(shell) => shell,
            Err(err) => {
                return tui_terminal::TuiError::new(err.code, err.message).into_json(method);
            }
        };
        let exec_cwd = match crate::terminal_ops::resolve_exec_cwd(
            object,
            receipt
                .get("cwd")
                .and_then(Value::as_str)
                .or(Some(shell.record.cwd.as_str())),
        ) {
            Ok(cwd) => cwd,
            Err(err) => {
                return tui_terminal::TuiError::new(err.code, err.message).into_json(method);
            }
        };
        let job = match crate::terminal_ops::stage_exec_job(&shell, &argv, &exec_cwd) {
            Ok(job) => job,
            Err(err) => {
                return tui_terminal::TuiError::new(err.code, err.message).into_json(method);
            }
        };
        let pane_id = receipt["pane_id"].as_str().unwrap_or_default();
        let client = crate::herdr::HerdrClient::new(socket_path);
        if let Err(err) = client.call_with_timeout(
            "pane.send_text",
            json!({"pane_id": pane_id, "text": job.launch_line}),
            deadline.saturating_duration_since(Instant::now()),
        ) {
            return tui_terminal::TuiError::new(err.code, err.message).into_json(method);
        }
        let conf =
            crate::terminal_ops::await_exec_start_confirmation(&job, confirm_timeout, deadline);
        let mut resp = json!({
            "ok": true,
            "method": method,
            "runtime": "tui",
            "backend_kind": "tui",
            "backend_instance": TUI_BUILTIN_ALIAS,
            "fallback_allowed": false,
            "creation_receipt_op_id": receipt_op_id,
            "pane_id": pane_id,
            "target": format!("tui:{pane_id}"),
            "cwd": exec_cwd.to_string_lossy(),
        });
        crate::terminal_ops::apply_exec_confirmation(&mut resp, &job, conf);
        return resp;
    }
    if method == TERMINAL_DISPATCH_AGENT_METHOD {
        for key in object.keys() {
            if !matches!(
                key.as_str(),
                "machine"
                    | "backend_instance"
                    | "target"
                    | "terminal_ref"
                    | "expected_generation"
                    | "prompt"
                    | "agent_kind"
                    | "parent_session_ref"
            ) {
                return tui_terminal::TuiError::new(
                    "invalid_params",
                    format!("{method} does not accept parameter '{key}'"),
                )
                .into_json(method);
            }
        }
        let prompt = match crate::terminal_ops::validate_dispatch_prompt(object) {
            Ok(p) => p,
            Err(err) => {
                return tui_terminal::TuiError::new(err.code, err.message).into_json(method);
            }
        };
        let requested_kind = match crate::terminal_ops::parse_and_validate_agent_kind(object) {
            Ok(k) => k,
            Err(err) => {
                return tui_terminal::TuiError::new(err.code, err.message).into_json(method);
            }
        };
        let parent_session_ref = match crate::terminal_ops::optional_parent_session_ref(object) {
            Ok(p) => p,
            Err(err) => {
                return tui_terminal::TuiError::new(err.code, err.message).into_json(method);
            }
        };
        let receipt = match tui_creation_receipt(&mut store, socket_path, object, method, deadline)
        {
            Ok(receipt) => receipt,
            Err(error) => return error,
        };
        let receipt_op_id = receipt["op_id"].as_str().unwrap_or("tui_run");
        let binding = match crate::terminal_ops::load_and_verify_agent_binding(
            &store,
            receipt_op_id,
            requested_kind.as_deref(),
        ) {
            Ok(b) => b,
            Err(err) => {
                return tui_terminal::TuiError::new(err.code, err.message).into_json(method);
            }
        };
        let pane_id = receipt["pane_id"].as_str().unwrap_or_default();
        let client = crate::herdr::HerdrClient::new(socket_path);
        let agent_info = match client.call_with_timeout(
            "agent.get",
            json!({"pane_id": pane_id}),
            deadline.saturating_duration_since(Instant::now()),
        ) {
            Ok(info) => info,
            Err(err) => {
                return tui_terminal::TuiError::new(err.code, err.message).into_json(method);
            }
        };
        let Some(agent_obj) = agent_info.get("agent").and_then(Value::as_object) else {
            return tui_terminal::TuiError::new(
                "agent_state_unknown",
                format!("TUI agent.get on '{pane_id}' returned no agent object"),
            )
            .into_json(method);
        };
        let live_kind = agent_obj
            .get("kind")
            .or_else(|| agent_obj.get("agent_kind"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(kind) = live_kind else {
            return tui_terminal::TuiError::new(
                "agent_state_unknown",
                format!(
                    "TUI agent.get on '{pane_id}' reports no live agent kind; refusing dispatch_agent with zero writes"
                ),
            )
            .into_json(method);
        };
        if !crate::capability_probe::is_supported_agent_kind(kind) {
            return tui_terminal::TuiError::new(
                "unsupported_agent_kind",
                format!("live TUI agent kind '{kind}' is not in the supported agent allowlist"),
            )
            .into_json(method);
        }
        if !kind.eq_ignore_ascii_case(&binding.agent_kind) {
            return tui_terminal::TuiError::new(
                "agent_kind_mismatch",
                format!(
                    "live TUI agent kind '{kind}' does not match bound agent '{}'",
                    binding.agent_kind
                ),
            )
            .into_json(method);
        }
        let visibility = crate::agent_visibility::AgentVisibility::from_env();
        if !visibility.is_visible(agent_obj.get("name").and_then(Value::as_str), Some(kind)) {
            return tui_terminal::TuiError::new(
                "agent_not_allowed",
                "agent on target TUI pane is hidden by HERDR_MCP_AGENT_ALLOW",
            )
            .into_json(method);
        }
        let live_status = agent_obj
            .get("status")
            .or_else(|| agent_obj.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if let Err((code, msg)) = crate::terminal_ops::classify_agent_readiness(live_status) {
            return tui_terminal::TuiError::new(code, msg).into_json(method);
        }
        if Instant::now() >= deadline {
            return tui_terminal::TuiError::deadline_exceeded(
                "overall deadline exceeded before dispatching to TUI agent",
            )
            .into_json(method);
        }
        let prompt_resp = match client.call_with_timeout(
            "agent.prompt",
            json!({"pane_id": pane_id, "text": prompt, "prompt": prompt}),
            deadline.saturating_duration_since(Instant::now()),
        ) {
            Ok(resp) => resp,
            Err(err) => {
                return tui_terminal::TuiError::new(err.code, err.message).into_json(method);
            }
        };
        let has_prompt_receipt = prompt_resp
            .get("prompt")
            .and_then(Value::as_object)
            .is_some_and(|p| {
                p.get("prompt_id")
                    .or_else(|| p.get("turn_id"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
                    || p.get("accepted").and_then(Value::as_bool) == Some(true)
            });
        let (delivery_state, task_state, ok) = if has_prompt_receipt {
            ("delivered", "submitted", true)
        } else {
            ("accepted", "accepted", false)
        };
        let target = format!("tui:{pane_id}");
        let dispatch_id = match crate::terminal_ops::record_agent_dispatch(
            &mut store,
            crate::terminal_ops::AgentDispatchRecordInput {
                receipt_op_id,
                backend_kind: "tui",
                backend_instance: TUI_BUILTIN_ALIAS,
                target: &target,
                agent_kind: &binding.agent_kind,
                parent_session_ref: parent_session_ref.as_deref(),
                delivery_state,
                task_state,
            },
        ) {
            Ok(id) => id,
            Err(error) => {
                return json!({
                    "ok": false,
                    "code": "state_store_unavailable",
                    "method": method,
                    "runtime": "tui",
                    "delivery_state": "unknown",
                    "retryable": false,
                    "fallback_allowed": false,
                    "message": format!("dispatched to TUI agent, but task ledger persist failed: {error}"),
                });
            }
        };
        let mut resp = json!({
            "ok": ok,
            "method": method,
            "runtime": "tui",
            "backend_kind": "tui",
            "backend_instance": TUI_BUILTIN_ALIAS,
            "delivery_state": delivery_state,
            "fallback_allowed": false,
            "creation_receipt_op_id": receipt_op_id,
            "dispatch_id": dispatch_id,
            "agent_kind": binding.agent_kind,
            "parent_session_ref": parent_session_ref,
            "task_state": task_state,
            "task_terminal_state": Value::Null,
            "task_completed": false,
            "pane_id": pane_id,
            "target": target,
            "prompt": prompt_resp.get("prompt").cloned().unwrap_or(Value::Null),
        });
        if delivery_state == "accepted" {
            resp["code"] = json!("delivery_accepted");
            resp["retryable"] = json!(false);
        }
        return resp;
    }
    let receipt = match tui_creation_receipt(&mut store, socket_path, object, method, deadline) {
        Ok(receipt) => receipt,
        Err(error) => return error,
    };
    let client = crate::herdr::HerdrClient::new(socket_path);
    if method == TERMINAL_RUN_METHOD {
        if let Some(cmd) = receipt.get("managed_shell_command").and_then(Value::as_str) {
            let response = client.call_with_timeout(
                "pane.send_text",
                json!({"pane_id": receipt["pane_id"], "text": format!("{cmd}\n")}),
                deadline.saturating_duration_since(Instant::now()),
            );
            let mut resp = tui_write_response(method, &receipt, response, "run");
            resp["managed_shell"] = json!(true);
            return resp;
        }
        let Some(argv) = object.get("argv").and_then(Value::as_array) else {
            return tui_terminal::TuiError::new("invalid_params", "terminal.run requires argv[]")
                .into_json(method);
        };
        if argv.is_empty() || argv.iter().any(|arg| arg.as_str().is_none()) {
            return tui_terminal::TuiError::new(
                "invalid_params",
                "terminal.run argv must be non-empty strings",
            )
            .into_json(method);
        }
        let command = argv
            .iter()
            .filter_map(Value::as_str)
            .map(tui_shell_quote)
            .collect::<Vec<_>>()
            .join(" ");
        let response = client.call_with_timeout(
            "pane.send_text",
            json!({"pane_id": receipt["pane_id"], "text": format!("{command}\n")}),
            deadline.saturating_duration_since(Instant::now()),
        );
        let mut resp = tui_write_response(method, &receipt, response, "run");
        if let Some(kind) = receipt.get("agent_kind").and_then(Value::as_str) {
            resp["agent_kind"] = json!(kind);
        }
        return resp;
    }
    let pane_id = receipt["pane_id"].as_str().unwrap_or_default();
    let response = match method {
        TERMINAL_SEND_METHOD => {
            let Some(text) = object.get("text").and_then(Value::as_str) else {
                return tui_terminal::TuiError::new(
                    "invalid_params",
                    "terminal.send requires text",
                )
                .into_json(method);
            };
            client.call_with_timeout(
                "pane.send_text",
                json!({"pane_id": pane_id, "text": text}),
                deadline.saturating_duration_since(Instant::now()),
            )
        }
        TERMINAL_KEYS_METHOD => {
            let Some(keys) = object.get("keys").and_then(Value::as_array) else {
                return tui_terminal::TuiError::new(
                    "invalid_params",
                    "terminal.keys requires keys[]",
                )
                .into_json(method);
            };
            client.call_with_timeout(
                "pane.send_keys",
                json!({"pane_id": pane_id, "keys": keys}),
                deadline.saturating_duration_since(Instant::now()),
            )
        }
        TERMINAL_KILL_METHOD => client.call_with_timeout(
            "pane.close",
            json!({"pane_id": pane_id}),
            deadline.saturating_duration_since(Instant::now()),
        ),
        _ => return terminal_write_refusal(method),
    };
    tui_write_response(
        method,
        &receipt,
        response,
        method.rsplit('.').next().unwrap_or("write"),
    )
}

fn tui_creation_receipt(
    store: &mut StateStore,
    socket_path: &std::path::Path,
    object: &Map<String, Value>,
    method: &str,
    deadline: Instant,
) -> Result<Value, Value> {
    if method == TERMINAL_RUN_METHOD {
        let Some(workspace_id) = object.get("workspace_id").and_then(Value::as_str) else {
            return Err(tui_terminal::TuiError::new(
                "invalid_params",
                "terminal.run requires an explicit workspace_id",
            )
            .into_json(method));
        };
        if workspace_id.is_empty() {
            return Err(tui_terminal::TuiError::new(
                "invalid_params",
                "terminal.run workspace_id must not be empty",
            )
            .into_json(method));
        }
        let validated_cwd = match object.get("cwd") {
            None | Some(Value::Null) => None,
            Some(Value::String(raw_cwd)) => {
                match crate::runtime_adapter::validate_core_spawn_cwd(raw_cwd) {
                    Ok(canonical) => Some(canonical.to_string_lossy().into_owned()),
                    Err(refusal) => {
                        let code = match refusal.get("code").and_then(Value::as_str) {
                            Some("protected_path") => "protected_path",
                            Some("path_outside_allowed_roots") => "path_outside_allowed_roots",
                            Some("root_not_whitelisted") => "root_not_whitelisted",
                            _ => "invalid_params",
                        };
                        let msg = refusal
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("invalid cwd for herdr_mcp.terminal.run");
                        return Err(tui_terminal::TuiError::new(code, msg).into_json(method));
                    }
                }
            }
            Some(_) => {
                return Err(tui_terminal::TuiError::new(
                    "invalid_params",
                    "terminal.run cwd must be a string",
                )
                .into_json(method));
            }
        };
        let managed_shell = match crate::terminal_ops::parse_managed_shell_flag(object) {
            Ok(v) => v,
            Err(err) => {
                return Err(tui_terminal::TuiError::new(err.code, err.message).into_json(method));
            }
        };
        let agent_kind = match crate::terminal_ops::parse_and_validate_agent_kind(object) {
            Ok(v) => v,
            Err(err) => {
                return Err(tui_terminal::TuiError::new(err.code, err.message).into_json(method));
            }
        };
        if managed_shell && agent_kind.is_some() {
            return Err(tui_terminal::TuiError::new(
                "invalid_params",
                "managed_shell and agent_kind are mutually exclusive on terminal.run",
            )
            .into_json(method));
        }
        let mut agent_binding = if let Some(ref kind) = agent_kind {
            Some(
                crate::terminal_ops::prepare_agent_binding(kind).map_err(|err| {
                    tui_terminal::TuiError::new(err.code, err.message).into_json(method)
                })?,
            )
        } else {
            None
        };
        let mut managed_spec: Option<crate::terminal_ops::ManagedShellSpec> = None;
        let managed_shell_command = if managed_shell {
            if object.get("argv").is_some_and(|v| !v.is_null()) {
                return Err(tui_terminal::TuiError::new(
                    "invalid_params",
                    "argv must be omitted when managed_shell=true",
                )
                .into_json(method));
            }
            let Some(ref cwd_str) = validated_cwd else {
                return Err(tui_terminal::TuiError::new(
                    "invalid_params",
                    "terminal.run with managed_shell=true requires cwd",
                )
                .into_json(method));
            };
            let spec = crate::terminal_ops::prepare_managed_shell(std::path::Path::new(cwd_str))
                .map_err(|err| {
                    tui_terminal::TuiError::new(err.code, err.message).into_json(method)
                })?;
            let cmd = format!(
                "cd {} && {} {}",
                tui_shell_quote(cwd_str),
                tui_shell_quote(&spec.argv[0]),
                tui_shell_quote(&spec.argv[1]),
            );
            managed_spec = Some(spec);
            Some(cmd)
        } else {
            None
        };
        let client = crate::herdr::HerdrClient::new(socket_path);
        let params = json!({"workspace_id": workspace_id, "focus": false});
        let created = match client.call_with_timeout(
            "tab.create",
            params,
            deadline.saturating_duration_since(Instant::now()),
        ) {
            Ok(c) => c,
            Err(error) => {
                if let Some(spec) = managed_spec.take() {
                    spec.cleanup();
                }
                if let Some(binding) = agent_binding.take() {
                    binding.cleanup();
                }
                return Err(
                    tui_terminal::TuiError::new(error.code, error.message).into_json(method)
                );
            }
        };
        let pane = created
            .get("root_pane")
            .or_else(|| created.get("pane"))
            .unwrap_or(&created);
        let Some(pane_id) = pane.get("pane_id").and_then(Value::as_str) else {
            if let Some(spec) = managed_spec.take() {
                spec.cleanup();
            }
            if let Some(binding) = agent_binding.take() {
                binding.cleanup();
            }
            return Err(tui_terminal::TuiError::new(
                "run_unconfirmed",
                "tab.create returned no pane id",
            )
            .into_json(method));
        };
        let terminal_id = pane
            .get("terminal_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let resolved = match tui_terminal::resolve_single_pane(
            socket_path,
            &serde_json::from_value(json!({"target": format!("tui:{pane_id}")})).map_err(|_| {
                tui_terminal::TuiError::new("run_unconfirmed", "invalid created pane target")
                    .into_json(method)
            })?,
            deadline,
        ) {
            Ok(r) => r,
            Err(error) => {
                if let Some(spec) = managed_spec.take() {
                    spec.cleanup();
                }
                if let Some(binding) = agent_binding.take() {
                    binding.cleanup();
                }
                return Err(error.into_json(method));
            }
        };
        let Some(endpoint_generation) = resolved.info.endpoint_generation.clone() else {
            if let Some(spec) = managed_spec.take() {
                spec.cleanup();
            }
            if let Some(binding) = agent_binding.take() {
                binding.cleanup();
            }
            return Err(tui_terminal::TuiError::new(
                "run_unconfirmed",
                "TUI endpoint generation could not be established",
            )
            .into_json(method));
        };
        let Some(terminal_id) = terminal_id.or_else(|| resolved.record.terminal_id.clone()) else {
            if let Some(spec) = managed_spec.take() {
                spec.cleanup();
            }
            if let Some(binding) = agent_binding.take() {
                binding.cleanup();
            }
            return Err(tui_terminal::TuiError::new(
                "run_unconfirmed",
                "created TUI pane has no terminal identity",
            )
            .into_json(method));
        };
        let Some(object_generation) = resolved.record.object_generation(&resolved.info) else {
            if let Some(spec) = managed_spec.take() {
                spec.cleanup();
            }
            if let Some(binding) = agent_binding.take() {
                binding.cleanup();
            }
            return Err(tui_terminal::TuiError::new(
                "run_unconfirmed",
                "created TUI pane has no object generation",
            )
            .into_json(method));
        };
        let op_id = format!("tui_run_{}", now_epoch_ms_i64());
        let mut receipt = json!({"op_id": op_id, "pane_id": pane_id, "terminal_id": terminal_id, "socket": tui_terminal::endpoint_identity_for_path(socket_path), "endpoint_generation": endpoint_generation, "object_generation": object_generation});
        if let Some(cwd) = validated_cwd {
            receipt["cwd"] = json!(cwd);
        }
        if let Some(ref kind) = agent_kind {
            receipt["agent_kind"] = json!(kind);
        }
        if let Some(cmd) = managed_shell_command {
            receipt["managed_shell"] = json!(true);
            receipt["managed_shell_command"] = json!(cmd);
        }
        let encoded = receipt.to_string();
        if let Err(error) = store.put_operation_ledger(OperationLedgerInput {
            op_id: &format!("tui_receipt:{op_id}"),
            kind: TUI_CREATION_RECEIPT_KIND,
            idempotency_key: None,
            request_hash: None,
            phase: "active",
            state: "created",
            result_json: &encoded,
            now_ms: now_epoch_ms_i64(),
            expires_at: None,
        }) {
            if let Some(spec) = managed_spec.as_ref() {
                spec.cleanup();
            }
            if let Some(binding) = agent_binding.as_ref() {
                binding.cleanup();
            }
            return Err(router_error_json(
                method,
                "creation_receipt_persist_failed",
                error,
            ));
        }
        if let Some(spec) = managed_spec.as_ref()
            && let Err(error) = crate::terminal_ops::persist_managed_shell(store, &op_id, spec)
        {
            return Err(router_error_json(method, "state_store_unavailable", error));
        }
        if let Some(binding) = agent_binding.as_ref()
            && let Err(error) = crate::terminal_ops::persist_agent_binding(store, &op_id, binding)
        {
            binding.cleanup();
            return Err(router_error_json(method, "state_store_unavailable", error));
        }
        return Ok(receipt);
    }
    let resolved = tui_terminal::resolve_single_pane(socket_path, object, deadline)
        .map_err(|error| error.into_json(method))?;
    let pane_id = resolved.record.pane_id.as_str();
    let rows = store
        .operation_ledgers_by_phase(TUI_CREATION_RECEIPT_KIND, "active")
        .map_err(|error| router_error_json(method, "state_store_unavailable", error))?;
    for row in rows {
        if let Some(raw) = row.result_json.as_deref()
            && let Ok(receipt) = serde_json::from_str::<Value>(raw)
            && receipt["pane_id"] == pane_id
            && receipt["socket"] == tui_terminal::endpoint_identity_for_path(socket_path)
            && receipt["endpoint_generation"]
                == resolved
                    .info
                    .endpoint_generation
                    .clone()
                    .map_or(Value::Null, |value| json!(value))
            && receipt["object_generation"]
                == resolved
                    .record
                    .object_generation(&resolved.info)
                    .map_or(Value::Null, |value| json!(value))
            && receipt["terminal_id"]
                == resolved
                    .record
                    .terminal_id
                    .clone()
                    .map_or(Value::Null, |value| json!(value))
        {
            return Ok(receipt);
        }
    }
    Err(
        json!({"ok": false, "code": "creation_receipt_missing", "method": method, "runtime": "tui", "delivery_state": "not_delivered", "retryable": false, "fallback_allowed": false, "message": "TUI pane is not a runtime-created terminal"}),
    )
}

fn tui_write_response(
    method: &str,
    receipt: &Value,
    response: Result<Value, crate::herdr::HerdrError>,
    action: &str,
) -> Value {
    match response {
        Ok(_) => {
            json!({"ok": false, "code": "delivery_accepted", "method": method, "runtime": "tui", "delivery_state": "accepted", "retryable": false, "fallback_allowed": false, "action": action, "target": format!("tui:{}", receipt["pane_id"]), "creation_receipt_op_id": receipt["op_id"]})
        }
        Err(error) => tui_terminal::TuiError::new(error.code, error.message).into_json(method),
    }
}

fn tui_shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn now_epoch_ms_i64() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn write_verbs_summary(kind: TerminalBackendKind) -> String {
    let verbs: Vec<&'static str> = TERMINAL_VERB_DESCRIPTORS
        .iter()
        .filter(|desc| matches!(desc.support(kind), VerbSupport::Write(_)))
        .map(|desc| desc.verb)
        .collect();
    format!("terminal.{}", verbs.join("/"))
}

/// Explicit refusal for write-shaped and unknown verbs in the terminal
/// namespace. Never routed, never partial: the operation is refused in full
/// before any backend interaction.
pub fn terminal_write_refusal(method: &str) -> Value {
    // The method string is caller-controlled input echoed back in the error:
    // control characters and unbounded length must never be replayed raw.
    let sanitized: String = method
        .chars()
        .filter(|c| !c.is_control())
        .take(96)
        .collect();
    let core_verbs = write_verbs_summary(TerminalBackendKind::Core);
    let tui_verbs = write_verbs_summary(TerminalBackendKind::Tui);
    let rex_verbs = write_verbs_summary(TerminalBackendKind::Rex);
    let tmux_verbs = write_verbs_summary(TerminalBackendKind::Tmux);
    let pty_verbs = write_verbs_summary(TerminalBackendKind::Pty);
    json!({
        "ok": false,
        "code": "write_refused",
        "method": sanitized,
        "runtime": "terminal",
        "fallback_allowed": false,
        "delivery_state": "not_delivered",
        "retryable": false,
        "message": format!("terminal writes are open only for runtime-created Core terminals ({core_verbs}), Herdr TUI panes ({tui_verbs}), Rex blocks ({rex_verbs}), tmux panes ({tmux_verbs}), and built-in PTY terminals ({pty_verbs}) bound to a durable creation receipt; refusing '{sanitized}'. Other backends and write verbs (input, resize, attach-mutation, data channels, CLI capture) remain out of contract"),
        "incomplete": false,
        "deadline_exceeded": false,
        "capabilities": capabilities_json(),
    })
}

/// Pure config-injected entrypoint (used by tmux/rex unit/integration tests).
#[cfg(test)]
pub(crate) fn terminal_readonly_call_with_config(
    terminals: &TerminalsConfig,
    method: &str,
    params: &Value,
) -> Value {
    terminal_readonly_call_with_deadline(
        terminals,
        method,
        params,
        Instant::now() + TERMINAL_OVERALL_DEADLINE,
    )
}

#[cfg(test)]
pub(crate) fn terminal_readonly_call_with_deadline(
    terminals: &TerminalsConfig,
    method: &str,
    params: &Value,
    deadline: Instant,
) -> Value {
    terminal_readonly_call_with_core_and_deadline(
        terminals,
        &CoreEndpointConfig::Disabled,
        method,
        params,
        deadline,
    )
}

#[cfg(test)]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn terminal_readonly_call_with_core(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    method: &str,
    params: &Value,
) -> Value {
    terminal_readonly_call_with_builtins_and_deadline(
        terminals,
        core_config,
        &TuiEndpointConfig::Disabled,
        method,
        params,
        Instant::now() + TERMINAL_OVERALL_DEADLINE,
    )
}

#[cfg(test)]
pub(crate) fn terminal_readonly_call_with_core_and_deadline(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    method: &str,
    params: &Value,
    deadline: Instant,
) -> Value {
    terminal_readonly_call_with_builtins_and_deadline(
        terminals,
        core_config,
        &TuiEndpointConfig::Disabled,
        method,
        params,
        deadline,
    )
}

#[cfg(all(test, unix))]
pub(crate) fn terminal_readonly_call_with_builtins(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    method: &str,
    params: &Value,
) -> Value {
    terminal_readonly_call_with_builtins_and_deadline(
        terminals,
        core_config,
        tui_config,
        method,
        params,
        Instant::now() + TERMINAL_OVERALL_DEADLINE,
    )
}

#[cfg(test)]
pub(crate) fn terminal_readonly_call_with_builtins_and_deadline(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    method: &str,
    params: &Value,
    deadline: Instant,
) -> Value {
    terminal_readonly_call_with_access_and_deadline(
        terminals,
        core_config,
        tui_config,
        TerminalReadAccess::LoopbackUnrestricted,
        method,
        params,
        deadline,
    )
}

#[cfg(test)]
pub(crate) fn terminal_readonly_call_with_access_and_deadline(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    access: TerminalReadAccess<'_>,
    method: &str,
    params: &Value,
    deadline: Instant,
) -> Value {
    terminal_readonly_call_with_access_and_options(
        terminals,
        core_config,
        tui_config,
        access,
        method,
        params,
        deadline,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn terminal_readonly_call_with_access_and_options(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    access: TerminalReadAccess<'_>,
    method: &str,
    params: &Value,
    deadline: Instant,
    tmux_bin_override: Option<&std::path::Path>,
    request_cancellation: Option<&AtomicBool>,
) -> Value {
    let projected_terminals;
    let (effective_terminals, effective_core, effective_tui) = match access {
        TerminalReadAccess::LoopbackUnrestricted => (terminals, core_config, tui_config),
        TerminalReadAccess::RemoteAllowlist(allowlist) => {
            if let Err(refusal) =
                admit_remote_terminal_read_request(terminals, allowlist, method, params)
            {
                return refusal;
            }
            projected_terminals = allowlist.project_terminals(terminals);
            let eff_core = if allowlist.allows_endpoint(CORE_BUILTIN_ALIAS) {
                core_config
            } else {
                &CoreEndpointConfig::Disabled
            };
            let eff_tui = if allowlist.allows_endpoint(TUI_BUILTIN_ALIAS) {
                tui_config
            } else {
                &TuiEndpointConfig::Disabled
            };
            (&projected_terminals, eff_core, eff_tui)
        }
    };
    match method {
        TERMINAL_LIST_METHOD => handle_list(
            effective_terminals,
            effective_core,
            effective_tui,
            access,
            params,
            deadline,
        ),
        TERMINAL_GET_METHOD => handle_get_with_options(
            effective_terminals,
            effective_core,
            effective_tui,
            access,
            TERMINAL_GET_METHOD,
            params,
            deadline,
            tmux_bin_override,
        ),
        TERMINAL_READ_METHOD => handle_read(
            effective_terminals,
            effective_core,
            effective_tui,
            access,
            params,
            deadline,
        ),
        TERMINAL_SEARCH_METHOD => handle_search(
            effective_terminals,
            effective_core,
            effective_tui,
            access,
            params,
            deadline,
        ),
        TERMINAL_WAIT_METHOD => handle_wait(
            effective_terminals,
            effective_core,
            effective_tui,
            access,
            params,
            deadline,
            request_cancellation,
        ),
        TERMINAL_EVENTS_METHOD => handle_events(
            effective_terminals,
            effective_core,
            effective_tui,
            access,
            params,
            deadline,
        ),
        _ => router_error_json(
            method,
            "unknown_terminal_method",
            format!("unsupported terminal method '{method}'"),
        ),
    }
}

pub(crate) fn load_terminals(
    admitted_config: Option<&AdmittedBackendConfig>,
) -> Option<TerminalsConfig> {
    load_config(admitted_config)
        .ok()
        .map(|config| config.terminals)
}

pub(crate) fn load_config(
    admitted_config: Option<&AdmittedBackendConfig>,
) -> Result<Config, String> {
    if let Some(admitted) = admitted_config {
        return admitted.read_only_config();
    }
    let paths = RuntimePaths::discover()?;
    Config::read_only_for_instance(&paths.config_file, &paths.instance).map(|(cfg, _)| cfg)
}

pub(crate) fn resolve_builtin_core_config(config: &Config) -> CoreEndpointConfig {
    let resolved = if config.runtime_herdr_core_socket.is_some() {
        resolve_herdr_core_socket_path(Some(config), &EnvOverrides::default())
    } else {
        EnvOverrides::from_process()
            .and_then(|env| resolve_herdr_core_socket_path(Some(config), &env))
    };
    match resolved {
        Ok(socket) => CoreEndpointConfig::Configured(socket),
        Err(reason) => CoreEndpointConfig::Unconfigured(reason),
    }
}

pub(crate) fn resolve_builtin_tui_config() -> TuiEndpointConfig {
    match RuntimePaths::discover() {
        Ok(paths) => match paths.herdr_socket {
            Some(socket) if !socket.as_os_str().is_empty() => TuiEndpointConfig::Configured(socket),
            _ => TuiEndpointConfig::Unconfigured(
                "Herdr TUI socket path is not configured".to_owned(),
            ),
        },
        Err(reason) => TuiEndpointConfig::Unconfigured(reason),
    }
}

/// CLI read-only `terminal.list` entrypoint for `hm ls` (H1-2).
/// Reuses the exact unified fan-out across built-in Core/TUI and registered
/// tmux/Rex endpoints while supporting Core `--all` and optional test `tmux_bin`.
pub(crate) fn terminal_readonly_list_for_cli(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    params: &Value,
    core_list_all: Option<bool>,
    deadline: Instant,
    tmux_bin_override: Option<&std::path::Path>,
) -> Value {
    handle_list_with_builtins_and_options(
        terminals,
        core_config,
        tui_config,
        TerminalReadAccess::LoopbackUnrestricted,
        params,
        core_list_all,
        deadline,
        resolve_tmux_binary,
        tmux_bin_override,
        ListOutput::Cli,
    )
}

/// CLI read-only single-target metadata resolution entrypoint for `hm get` (H1-2).
/// Discriminates Core/TUI/tmux/Rex through `discriminate_single_route` (failing
/// closed on mixed endpoints before any socket/subprocess I/O) and returns
/// metadata-only projections without reading pane bodies.
pub(crate) fn terminal_readonly_get_for_cli(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    params: &Value,
    deadline: Instant,
    tmux_bin_override: Option<&std::path::Path>,
) -> Value {
    handle_get_with_options(
        terminals,
        core_config,
        tui_config,
        TerminalReadAccess::LoopbackUnrestricted,
        crate::progressive_skills::CORE_TERMINALS_GET_METHOD,
        params,
        deadline,
        tmux_bin_override,
    )
}

/// Shared single-target metadata (`get`) implementation for the legacy
/// `herdr_mcp.core.terminals.get` CLI entrypoint and the unified
/// `herdr_mcp.terminal.get` verb.
#[allow(clippy::too_many_arguments)]
fn handle_get_with_options(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    access: TerminalReadAccess<'_>,
    method: &str,
    params: &Value,
    deadline: Instant,
    tmux_bin_override: Option<&std::path::Path>,
) -> Value {
    let object = match validate_params_object(
        params,
        &[
            "machine",
            "backend_instance",
            "target",
            "terminal_ref",
            "expected_generation",
        ],
    ) {
        Ok(obj) => obj,
        Err(err) => return err.into_json(method),
    };
    if let Err(err) = reject_cross_machine(object) {
        return err.into_json(method);
    }
    let route = match discriminate_single_route(terminals, core_config, tui_config, object) {
        Ok(route) => route,
        Err(err) => return err.into_json(method),
    };
    let write_enabled = access.writes_allowed();
    let kind = route_backend_kind(&route);
    let mut projected = match route {
        SingleRoute::Core => {
            let socket_path = match core_config {
                CoreEndpointConfig::Configured(path) => path.as_path(),
                CoreEndpointConfig::Unconfigured(reason) => {
                    return core_terminal::CoreError::new("herdr_core_socket_unconfigured", reason)
                        .into_json(method);
                }
                CoreEndpointConfig::Disabled => {
                    return core_terminal::CoreError::new(
                        "endpoint_not_registered",
                        "built-in core endpoint is not enabled in this router context",
                    )
                    .into_json(method);
                }
            };
            let resolved =
                match core_terminal::resolve_single_terminal(socket_path, object, deadline) {
                    Ok(resolved) => resolved,
                    Err(err) => return err.into_json(method),
                };
            if !access.allows_object(CORE_BUILTIN_ALIAS, &resolved.record.address) {
                return remote_object_not_allowed_json(
                    method,
                    CORE_BUILTIN_ALIAS,
                    &resolved.record.address,
                );
            }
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
                obj.insert(
                    "capabilities".to_owned(),
                    core_endpoint_capabilities_json(write_enabled, resolved.hello_methods.as_ref()),
                );
            }
            if let Err(err) = project_managed_label(method, &mut projected) {
                return err;
            }
            projected
        }
        SingleRoute::Pty => {
            if access != TerminalReadAccess::LoopbackUnrestricted {
                return terminal_remote_caller_refusal(method);
            }
            pty_get(method, params)
        }
        SingleRoute::Tui => {
            let socket_path = match tui_config {
                TuiEndpointConfig::Configured(path) => path.as_path(),
                TuiEndpointConfig::Unconfigured(reason) => {
                    return tui_terminal::TuiError::new("herdr_tui_socket_unconfigured", reason)
                        .into_json(method);
                }
                TuiEndpointConfig::Disabled => {
                    return tui_terminal::TuiError::new(
                        "endpoint_not_registered",
                        "built-in tui endpoint is not enabled in this router context",
                    )
                    .into_json(method);
                }
            };
            let resolved = match tui_terminal::resolve_single_pane(socket_path, object, deadline) {
                Ok(resolved) => resolved,
                Err(err) => return err.into_json(method),
            };
            if !access.allows_object(TUI_BUILTIN_ALIAS, &resolved.record.pane_id) {
                return remote_object_not_allowed_json(
                    method,
                    TUI_BUILTIN_ALIAS,
                    &resolved.record.pane_id,
                );
            }
            let mut projected = resolved.record.to_list_json(&resolved.info);
            if let Some(obj) = projected.as_object_mut() {
                obj.insert("ok".to_owned(), json!(true));
                obj.insert("fallback_allowed".to_owned(), json!(false));
                obj.insert(
                    "object_generation".to_owned(),
                    json!(resolved.record.object_generation(&resolved.info)),
                );
                obj.insert(
                    "endpoint_generation_changed".to_owned(),
                    json!(resolved.endpoint_generation_changed),
                );
                obj.insert(
                    "previous_endpoint_generation".to_owned(),
                    json!(resolved.previous_endpoint_generation),
                );
                obj.insert(
                    "capabilities".to_owned(),
                    endpoint_capabilities(
                        kind,
                        &provider_capabilities_json(kind, true, write_enabled),
                    ),
                );
            }
            if let Err(err) = project_managed_label(method, &mut projected) {
                return err;
            }
            projected
        }
        SingleRoute::Tmux => {
            let tmux_bin = match tmux_bin_override {
                Some(path) => path.to_path_buf(),
                None => match resolve_tmux_binary() {
                    Ok(bin) => bin,
                    Err(err) => return err.into_json(method),
                },
            };
            let (probe, pane) = match resolve_single_pane(terminals, &tmux_bin, object, deadline) {
                Ok(resolved) => resolved,
                Err(err) => return err.into_json(method),
            };
            if !access.allows_object(&probe.alias, &pane.pane_id) {
                return remote_object_not_allowed_json(method, &probe.alias, &pane.pane_id);
            }
            let mut projected = pane.to_json(&probe);
            if let Some(obj) = projected.as_object_mut() {
                obj.insert("ok".to_owned(), json!(true));
                obj.insert("fallback_allowed".to_owned(), json!(false));
                obj.insert(
                    "object_generation".to_owned(),
                    json!(pane.object_generation(&probe.endpoint_generation)),
                );
                obj.insert("endpoint_generation_changed".to_owned(), json!(false));
                obj.insert("previous_endpoint_generation".to_owned(), Value::Null);
                obj.insert(
                    "capabilities".to_owned(),
                    endpoint_capabilities(
                        kind,
                        &provider_capabilities_json(
                            kind,
                            true,
                            terminals.tmux_write_opt_in.contains(&probe.alias) && write_enabled,
                        ),
                    ),
                );
            }
            if let Err(err) = project_managed_label(method, &mut projected) {
                return err;
            }
            projected
        }
        SingleRoute::Rex(alias) => {
            let (resolved_alias, endpoint, rex_params) =
                match resolve_rex_single_endpoint(method, terminals, object, &alias) {
                    Ok(resolved) => resolved,
                    Err(err_json) => return err_json,
                };
            let budget = remaining_budget(deadline);
            if budget.is_zero() {
                let mut response = rex_error_json(
                    method,
                    &rex_terminal::RexError::new(
                        "deadline_exceeded",
                        "overall terminal.get deadline exceeded before contacting the rex endpoint",
                    )
                    .retryable(),
                );
                response["incomplete"] = json!(true);
                response["deadline_exceeded"] = json!(true);
                return response;
            }
            let mut projected = run_rex_get_single(
                method,
                endpoint,
                rex_params,
                budget,
                access.explicit_objects_for(&resolved_alias).cloned(),
            );
            if projected.get("ok") == Some(&json!(true)) {
                if let Some(obj) = projected.as_object_mut() {
                    obj.insert(
                        "capabilities".to_owned(),
                        endpoint_capabilities(
                            kind,
                            &provider_capabilities_json(kind, true, write_enabled),
                        ),
                    );
                }
                if let Err(err) = project_managed_label(method, &mut projected) {
                    return err;
                }
            }
            projected
        }
    };
    if projected["ok"] == true && kind != TerminalBackendKind::Pty {
        let opted_in = kind != TerminalBackendKind::Tmux
            || projected["backend_instance"]
                .as_str()
                .is_some_and(|alias| terminals.tmux_write_opt_in.contains(alias));
        projected["probe_reason"] = probe_reasons(
            kind,
            &projected["capabilities"],
            None,
            write_enabled,
            opted_in,
        );
    }
    projected
}

fn pty_get(method: &str, params: &Value) -> Value {
    let object = match validate_params_object(
        params,
        &[
            "machine",
            "backend_instance",
            "target",
            "terminal_ref",
            "expected_generation",
        ],
    ) {
        Ok(object) => object,
        Err(err) => return err.into_json(method),
    };
    if let Err(err) = reject_cross_machine(object) {
        return err.into_json(method);
    }
    if let Err(err) = discriminate_single_route(
        &TerminalsConfig::default(),
        &CoreEndpointConfig::Disabled,
        &TuiEndpointConfig::Disabled,
        object,
    ) {
        return err.into_json(method);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let mut projected = pty_terminal::get(method, object);
        if projected.get("ok") == Some(&json!(true))
            && let Some(obj) = projected.as_object_mut()
        {
            let writable = !crate::mutation::readonly_mode();
            let caps = obj.entry("capabilities".to_owned()).or_insert_with(|| {
                provider_capabilities_json(TerminalBackendKind::Pty, true, writable)
            });
            let reasons = probe_reasons(TerminalBackendKind::Pty, caps, None, writable, true);
            obj.insert("probe_reason".to_owned(), reasons);
        }
        projected
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    router_error_json(
        method,
        "pty_unsupported_platform",
        "built-in PTY is supported on macOS and Linux",
    )
}

fn pty_read(
    object: &Map<String, Value>,
    source: tmux_terminal::ReadSource,
    lines: usize,
    max_bytes: usize,
    access: TerminalReadAccess<'_>,
) -> Value {
    if access != TerminalReadAccess::LoopbackUnrestricted {
        return terminal_remote_caller_refusal(TERMINAL_READ_METHOD);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    return pty_terminal::read(object, source, lines, max_bytes);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (object, source, lines, max_bytes);
        router_error_json(
            TERMINAL_READ_METHOD,
            "pty_unsupported_platform",
            "built-in PTY is supported on macOS and Linux",
        )
    }
}

/// CLI read-only `terminal.read` entrypoint for `hm read` (H1-2).
pub(crate) fn terminal_readonly_read_for_cli(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    params: &Value,
    deadline: Instant,
    tmux_bin_override: Option<&std::path::Path>,
) -> Value {
    handle_read_with_tmux_override(
        terminals,
        core_config,
        tui_config,
        TerminalReadAccess::LoopbackUnrestricted,
        params,
        deadline,
        tmux_bin_override,
    )
}

/// CLI read-only `terminal.search` entrypoint for `hm search` (H1-2).
pub(crate) fn terminal_readonly_search_for_cli(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    params: &Value,
    deadline: Instant,
    tmux_bin_override: Option<&std::path::Path>,
) -> Value {
    handle_search_with_tmux_override(
        terminals,
        core_config,
        tui_config,
        TerminalReadAccess::LoopbackUnrestricted,
        params,
        deadline,
        tmux_bin_override,
    )
}

// ---------------------------------------------------------------------------
// Endpoint selection and backend discrimination
// ---------------------------------------------------------------------------

type Backend = TerminalBackendKind;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum SelectedEndpoint<'a> {
    Tmux(&'a str, &'a str),
    Rex(&'a str, &'a str),
    Core,
    Tui,
    Pty,
}

/// Unified endpoint selection across registries plus the built-in Core and TUI
/// endpoints. When `include_builtins_in_bare` is true (`list`, G6), bare
/// selection includes built-in Core and TUI; when false (`search`, G6), bare
/// selection only fans out to explicitly registered tmux/Rex endpoints.
fn select_endpoints<'a>(
    terminals: &'a TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    backend_instance: Option<&'a str>,
    include_builtins_in_bare: bool,
) -> Result<Vec<SelectedEndpoint<'a>>, TmuxError> {
    if let Some(alias) = backend_instance {
        let in_tmux = terminals.tmux.contains_key(alias);
        let in_rex = terminals.rex.contains_key(alias);
        let in_core = core_config.is_enabled() && alias == CORE_BUILTIN_ALIAS;
        let in_tui = tui_config.is_enabled() && alias == TUI_BUILTIN_ALIAS;
        let in_pty = alias == pty_terminal::ALIAS && pty_terminal::SUPPORTED;
        let matches = usize::from(in_tmux)
            + usize::from(in_rex)
            + usize::from(in_core)
            + usize::from(in_tui)
            + usize::from(in_pty);
        if matches > 1 {
            return Err(TmuxError::new(
                "ambiguous_endpoint",
                format!("endpoint alias '{alias}' is registered for multiple backends"),
            ));
        }
        if in_tmux {
            let socket = terminals.tmux.get(alias).expect("checked above");
            return Ok(vec![SelectedEndpoint::Tmux(alias, socket.as_str())]);
        }
        if in_rex {
            let socket = terminals.rex.get(alias).expect("checked above");
            return Ok(vec![SelectedEndpoint::Rex(alias, socket.as_str())]);
        }
        if in_core {
            return Ok(vec![SelectedEndpoint::Core]);
        }
        if in_tui {
            return Ok(vec![SelectedEndpoint::Tui]);
        }
        if in_pty {
            return Ok(vec![SelectedEndpoint::Pty]);
        }
        return Err(TmuxError::new(
            "endpoint_not_registered",
            format!(
                "endpoint '{alias}' is not registered in config.terminals.tmux or config.terminals.rex"
            ),
        ));
    }
    let mut selected = Vec::new();
    for (alias, socket) in &terminals.tmux {
        selected.push(SelectedEndpoint::Tmux(alias.as_str(), socket.as_str()));
    }
    for (alias, socket) in &terminals.rex {
        selected.push(SelectedEndpoint::Rex(alias.as_str(), socket.as_str()));
    }
    if include_builtins_in_bare {
        if core_config.is_enabled() {
            selected.push(SelectedEndpoint::Core);
        }
        if tui_config.is_enabled() {
            selected.push(SelectedEndpoint::Tui);
        }
    }
    Ok(selected)
}

/// Which backend a single-target read/search resolves to.
enum SingleRoute {
    Tmux,
    Rex(String),
    Core,
    Tui,
    Pty,
}

/// Discriminates the backend for a single-target read/search before touching
/// any endpoint, using (in priority order) target prefix, terminal_ref scheme,
/// backend_instance registration and expected_generation prefix. Conflicting
/// hints are invalid; absence of every hint defers to endpoint-count
/// disambiguation.
fn discriminate_single_route(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    object: &Map<String, Value>,
) -> Result<SingleRoute, TmuxError> {
    fn invalid_target_error(message: String) -> TmuxError {
        TmuxError::new("invalid_target", message)
    }

    let explicit_alias = optional_endpoint_alias(object, "backend_instance")?;
    let raw_ref = optional_non_empty_string(object, "terminal_ref", 512)?;
    let raw_target = optional_non_empty_string(object, "target", 256)?;
    let expected_generation = optional_non_empty_string(object, "expected_generation", 256)?;

    if raw_ref.is_none() && raw_target.is_none() {
        return Err(TmuxError::new(
            "invalid_params",
            "requires 'target' (e.g. 'core:t1', 'tui:w1:p1', 'tmux:%0', 'rex:<session>/<block>') or 'terminal_ref'",
        ));
    }

    let mut votes: Vec<Backend> = Vec::new();
    if let Some(target) = raw_target.as_deref() {
        if target.starts_with("tmux:") {
            votes.push(Backend::Tmux);
        } else if target.starts_with("rex:") {
            votes.push(Backend::Rex);
        } else if target.starts_with("core:") {
            votes.push(Backend::Core);
        } else if target.starts_with("tui:") {
            votes.push(Backend::Tui);
        } else if target.starts_with("pty:") {
            votes.push(Backend::Pty);
        } else {
            return Err(invalid_target_error(format!(
                "target '{target}' is not a canonical terminal target ('core:...', 'tui:...', 'tmux:...', or 'rex:...')"
            )));
        }
    }
    if let Some(reference) = raw_ref.as_deref() {
        if reference.starts_with("tmux_ref_v1|") {
            votes.push(Backend::Tmux);
        } else if reference.starts_with("rex_ref_v1|") {
            votes.push(Backend::Rex);
        } else if reference.starts_with(CORE_REF_PREFIX) {
            votes.push(Backend::Core);
        } else if reference.starts_with(TUI_REF_PREFIX) {
            votes.push(Backend::Tui);
        } else if reference.starts_with(pty_terminal::REF_PREFIX) {
            votes.push(Backend::Pty);
        }
        // Unknown opaque refs do not vote: the backend parser rejects them itself.
    }
    if let Some(alias) = explicit_alias.as_deref() {
        let in_tmux = terminals.tmux.contains_key(alias);
        let in_rex = terminals.rex.contains_key(alias);
        let in_core = core_config.is_enabled() && alias == CORE_BUILTIN_ALIAS;
        let in_tui = tui_config.is_enabled() && alias == TUI_BUILTIN_ALIAS;
        let matches =
            usize::from(in_tmux) + usize::from(in_rex) + usize::from(in_core) + usize::from(in_tui);
        if matches > 1 {
            return Err(TmuxError::new(
                "ambiguous_endpoint",
                format!("endpoint alias '{alias}' is registered for multiple backends"),
            ));
        }
        if in_tmux {
            votes.push(Backend::Tmux);
        }
        if in_rex {
            votes.push(Backend::Rex);
        }
        if in_core {
            votes.push(Backend::Core);
        }
        if in_tui {
            votes.push(Backend::Tui);
        }
        // Unregistered alias: the backend resolver reports endpoint_not_registered.
    }
    if let Some(generation) = expected_generation.as_deref() {
        if generation.starts_with("tmuxgen_") {
            votes.push(Backend::Tmux);
        } else if generation.starts_with("rexgen_") {
            votes.push(Backend::Rex);
        } else if generation.starts_with("unix:") {
            votes.push(Backend::Core);
        } else if generation.starts_with(TUI_GENERATION_PREFIX) {
            votes.push(Backend::Tui);
        } else if generation.starts_with(pty_terminal::GENERATION_PREFIX) {
            votes.push(Backend::Pty);
        }
    }

    let backend = if let Some(&first) = votes.first() {
        if votes.iter().any(|&vote| vote != first) {
            return Err(invalid_target_error(
                "conflicting target hints: target/terminal_ref/backend_instance/expected_generation name different backends"
                    .to_owned(),
            ));
        }
        first
    } else if (core_config.is_enabled() || tui_config.is_enabled()) && raw_ref.is_some() {
        return Err(invalid_target_error(
            "malformed terminal_ref: expected 'core_ref_v1|...', 'tui_ref_v1|...', 'tmux_ref_v1|...', or 'rex_ref_v1|...'"
                .to_owned(),
        ));
    } else {
        // No usable hint: disambiguate by the number of registered endpoints.
        match (terminals.tmux.len(), terminals.rex.len()) {
            (0, 0) => {
                return Err(TmuxError::new(
                    "endpoint_not_registered",
                    "no terminal endpoints are registered in config.terminals.tmux or config.terminals.rex",
                ));
            }
            (1, 0) => Backend::Tmux,
            (0, 1) => Backend::Rex,
            _ => {
                return Err(TmuxError::new(
                    "ambiguous_endpoint",
                    "multiple terminal endpoints are registered; specify 'backend_instance' or pass 'terminal_ref'",
                ));
            }
        }
    };

    if backend == Backend::Core {
        if !core_config.is_enabled() {
            return Err(TmuxError::new(
                "endpoint_not_registered",
                "built-in core endpoint is not enabled in this router context",
            ));
        }
        if let Some(alias) = explicit_alias.as_deref()
            && alias != CORE_BUILTIN_ALIAS
        {
            return Err(TmuxError::new(
                "endpoint_not_registered",
                format!(
                    "endpoint '{alias}' is not registered in config.terminals.tmux or config.terminals.rex"
                ),
            ));
        }
        return Ok(SingleRoute::Core);
    }

    if backend == Backend::Tui {
        if !tui_config.is_enabled() {
            return Err(TmuxError::new(
                "endpoint_not_registered",
                "built-in tui endpoint is not enabled in this router context",
            ));
        }
        if let Some(alias) = explicit_alias.as_deref()
            && alias != TUI_BUILTIN_ALIAS
        {
            return Err(TmuxError::new(
                "endpoint_not_registered",
                format!(
                    "endpoint '{alias}' is not registered in config.terminals.tmux or config.terminals.rex"
                ),
            ));
        }
        return Ok(SingleRoute::Tui);
    }
    if backend == Backend::Pty {
        if explicit_alias
            .as_deref()
            .is_some_and(|alias| alias != "pty")
        {
            return Err(TmuxError::new(
                "endpoint_not_registered",
                "pty endpoint alias is 'pty'",
            ));
        }
        return Ok(SingleRoute::Pty);
    }

    let alias = match explicit_alias.as_deref() {
        Some(alias) => Some(alias.to_owned()),
        None => {
            let registry = match backend {
                Backend::Tmux => &terminals.tmux,
                Backend::Rex => &terminals.rex,
                Backend::Core | Backend::Tui | Backend::Pty => unreachable!("handled above"),
            };
            match registry.len() {
                0 => {
                    return Err(TmuxError::new(
                        "endpoint_not_registered",
                        format!(
                            "no {} endpoints are registered",
                            if backend == Backend::Tmux {
                                "tmux"
                            } else {
                                "rex"
                            }
                        ),
                    ));
                }
                1 => registry.keys().next().cloned(),
                _ => {
                    // tmux terminal_ref embeds its endpoint alias; rex refs carry
                    // theirs too, so a ref-read is never ambiguous — the backend
                    // resolver validates it against the registry. Only bare
                    // targets need explicit disambiguation here.
                    if raw_ref.is_none() {
                        return Err(TmuxError::new(
                            "ambiguous_endpoint",
                            format!(
                                "multiple {} endpoints are registered; specify 'backend_instance' or pass 'terminal_ref'",
                                if backend == Backend::Tmux {
                                    "tmux"
                                } else {
                                    "rex"
                                }
                            ),
                        ));
                    }
                    None
                }
            }
        }
    };
    Ok(match backend {
        Backend::Tmux => SingleRoute::Tmux,
        Backend::Rex => SingleRoute::Rex(alias.unwrap_or_default()),
        Backend::Core | Backend::Tui | Backend::Pty => unreachable!("handled above"),
    })
}

// ---------------------------------------------------------------------------
// Rex bridging: bounded blocking pool, one single-threaded runtime per endpoint
// ---------------------------------------------------------------------------

/// One rex endpoint job outcome inside the fanout bridge.
#[cfg_attr(not(unix), allow(dead_code))]
enum RexOutcome {
    /// The rex adapter answered with a typed error.
    Adapter(rex_terminal::RexError),
    /// The adapter never finished within the shared deadline plus grace.
    Stuck,
}

#[cfg(unix)]
#[derive(Clone)]
struct RexFanoutJob {
    alias: String,
    socket_path: String,
    params_override: Option<Value>,
    allowed_objects: Option<BTreeSet<String>>,
}

/// Runs one rex operation on the endpoint, inside the thread's own
/// single-threaded Tokio runtime. The MCP dispatcher is synchronous and there
/// is no ambient runtime in this process, so each rex endpoint operation gets
/// exactly one confined runtime per call — never a shared runtime that a stuck
/// endpoint could poison.
#[cfg(unix)]
fn run_rex_thread(
    endpoint: RexEndpoint,
    operation: &'static str,
    params: Value,
    budget: Duration,
    allowed_objects: Option<BTreeSet<String>>,
) -> Result<Value, rex_terminal::RexError> {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            return Err(rex_terminal::RexError::new(
                "internal_error",
                format!("failed to start the rex endpoint runtime: {error}"),
            ));
        }
    };
    runtime.block_on(rex_terminal::rex_terminal_call_result_with_scope(
        &endpoint,
        operation,
        params,
        budget,
        allowed_objects.as_ref(),
    ))
}

/// Spawns rex fan-out jobs: one thread per endpoint, at most
/// `REX_FANOUT_MAX_THREADS` per chunk. Returns the spawned handles in order.
#[cfg(unix)]
fn spawn_rex_jobs(
    jobs: &[RexFanoutJob],
    operation: &'static str,
    params: &Value,
    deadline: Instant,
) -> Vec<std::thread::JoinHandle<Result<Value, rex_terminal::RexError>>> {
    let mut handles = Vec::with_capacity(jobs.len());
    for job in jobs {
        let alias = job.alias.clone();
        let socket_path = job.socket_path.clone();
        let params = job
            .params_override
            .clone()
            .unwrap_or_else(|| params.clone());
        let allowed_objects = job.allowed_objects.clone();
        let budget = deadline.saturating_duration_since(Instant::now());
        handles.push(std::thread::spawn(move || {
            let endpoint = match RexEndpoint::new(&alias, std::path::PathBuf::from(&socket_path)) {
                Ok(endpoint) => endpoint,
                Err(err) => {
                    return Err(rex_terminal::RexError::new("invalid_endpoint", err.message));
                }
            };
            run_rex_thread(endpoint, operation, params, budget, allowed_objects)
        }));
    }
    handles
}

/// Joins rex fan-out handles with the shared deadline. Each finished handle is
/// joined exactly once; a handle still running past `deadline` + grace is
/// reported `Stuck` and abandoned (its runtime and socket state are confined to
/// that thread and drop when the operation unwinds).
#[cfg(unix)]
fn join_rex_jobs(
    jobs: &[RexFanoutJob],
    handles: Vec<std::thread::JoinHandle<Result<Value, rex_terminal::RexError>>>,
    deadline: Instant,
) -> Vec<(String, Result<Value, RexOutcome>)> {
    let grace = deadline + Duration::from_secs(2);
    let mut pending: Vec<(String, _)> = jobs
        .iter()
        .map(|job| job.alias.clone())
        .zip(handles)
        .collect();
    let mut done: Vec<(String, Result<Value, RexOutcome>)> = Vec::new();
    while !pending.is_empty() {
        let mut still_pending = Vec::new();
        for (alias, handle) in pending {
            if handle.is_finished() {
                let outcome = match handle.join() {
                    Ok(Ok(value)) => Ok(value),
                    Ok(Err(err)) => Err(RexOutcome::Adapter(err)),
                    Err(_) => Err(RexOutcome::Adapter(rex_terminal::RexError::new(
                        "internal_error",
                        "rex endpoint operation panicked inside its isolated runtime",
                    ))),
                };
                done.push((alias, outcome));
            } else if Instant::now() >= grace {
                done.push((alias, Err(RexOutcome::Stuck)));
            } else {
                still_pending.push((alias, handle));
            }
        }
        pending = still_pending;
        if !pending.is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    done
}

#[cfg(not(unix))]
fn rex_unsupported_json() -> Value {
    json!({
        "ok": false,
        "code": "rex_unsupported_platform",
        "runtime": "rex",
        "fallback_allowed": false,
        "delivery_state": "not_delivered",
        "retryable": false,
        "message": "local rex Unix sockets are only supported on Unix platforms",
    })
}

/// Single rex read/search entry: synchronous bridge over the one-endpoint fanout.
fn run_rex_single(
    method: &str,
    endpoint: RexEndpoint,
    operation: &'static str,
    params: Value,
    budget: Duration,
    allowed_objects: Option<BTreeSet<String>>,
) -> Value {
    #[cfg(not(unix))]
    {
        let _ = (endpoint, operation, params, budget, method, allowed_objects);
        rex_unsupported_json()
    }
    #[cfg(unix)]
    {
        let alias = endpoint.alias.clone();
        let socket_path = endpoint.socket_path.display().to_string();
        let jobs = vec![RexFanoutJob {
            alias: alias.clone(),
            socket_path,
            params_override: None,
            allowed_objects,
        }];
        let deadline = Instant::now() + budget;
        let handles = spawn_rex_jobs(&jobs, operation, &params, deadline);
        // Drop the pre-constructed endpoint — validation happens inside the job.
        drop(endpoint);
        let mut results = join_rex_jobs(&jobs, handles, deadline);
        let (_, outcome) = results.pop().expect("one job, one outcome");
        match outcome {
            Ok(value) => value,
            Err(RexOutcome::Adapter(err)) => rex_error_json(method, &err),
            Err(RexOutcome::Stuck) => json!({
                "ok": false,
                "code": "deadline_exceeded",
                "runtime": "rex",
                "fallback_allowed": false,
                "delivery_state": "not_delivered",
                "retryable": true,
                "message": format!("rex endpoint '{alias}' did not finish within its deadline budget"),
                "incomplete": true,
                "deadline_exceeded": true,
            }),
        }
    }
}

/// Single rex `get` entry: synchronous bridge running `rex_terminal::get_single_block`
/// inside one confined single-threaded Tokio runtime.
fn run_rex_get_single(
    method: &str,
    endpoint: RexEndpoint,
    params: Value,
    budget: Duration,
    allowed_objects: Option<BTreeSet<String>>,
) -> Value {
    #[cfg(not(unix))]
    {
        let _ = (endpoint, params, budget, method, allowed_objects);
        rex_unsupported_json()
    }
    #[cfg(unix)]
    {
        let alias = endpoint.alias.clone();
        let socket_path = endpoint.socket_path.display().to_string();
        let deadline = Instant::now() + budget;
        let handle = std::thread::spawn(move || {
            let endpoint = match RexEndpoint::new(&alias, std::path::PathBuf::from(&socket_path)) {
                Ok(endpoint) => endpoint,
                Err(err) => {
                    return Err(rex_terminal::RexError::new("invalid_endpoint", err.message));
                }
            };
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    return Err(rex_terminal::RexError::new(
                        "internal_error",
                        format!("failed to start the rex endpoint runtime: {error}"),
                    ));
                }
            };
            runtime.block_on(rex_terminal::get_single_block(
                &endpoint,
                &params,
                budget,
                allowed_objects.as_ref(),
            ))
        });
        let grace = deadline + Duration::from_secs(2);
        let alias_display = endpoint.alias.clone();
        drop(endpoint);
        while !handle.is_finished() {
            if Instant::now() >= grace {
                return json!({
                    "ok": false,
                    "code": "deadline_exceeded",
                    "runtime": "rex",
                    "fallback_allowed": false,
                    "delivery_state": "not_delivered",
                    "retryable": true,
                    "message": format!("rex endpoint '{alias_display}' did not finish within its deadline budget"),
                    "incomplete": true,
                    "deadline_exceeded": true,
                });
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        match handle.join() {
            Ok(Ok(value)) => value,
            Ok(Err(err)) => rex_error_json(method, &err),
            Err(_) => rex_error_json(
                method,
                &rex_terminal::RexError::new(
                    "internal_error",
                    "rex endpoint get panicked inside its isolated runtime",
                ),
            ),
        }
    }
}

fn rex_endpoint_for(alias: &str, socket_path: &str) -> Result<RexEndpoint, TmuxError> {
    RexEndpoint::new(alias, std::path::PathBuf::from(socket_path)).map_err(|err| {
        TmuxError::new(
            "invalid_endpoint",
            format!(
                "registered rex endpoint '{alias}' is invalid: {}",
                err.message
            ),
        )
    })
}

fn remaining_budget(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

#[cfg_attr(not(unix), allow(dead_code))]
fn params_without_machine(object: &Map<String, Value>) -> Value {
    let mut clone = object.clone();
    clone.remove("machine");
    Value::Object(clone)
}

/// Flattens one rex `list` response (sessions nesting blocks) into unified
/// terminal entries aligned with the tmux entry shape. Non-terminal blocks
/// are inventoried too (they are real objects on the endpoint) but flagged
/// `is_terminal: false`; identity keys mirror the tmux contract.
#[cfg(unix)]
fn flatten_rex_list_entries(value: &mut Value, alias: &str, socket_path: &str) -> Vec<Value> {
    let hashed_identity = rex_terminal::hashed_endpoint_identity(socket_path);
    let endpoint_generation = value["endpoint_generation_string"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let mut entries = Vec::new();
    let Some(sessions) = value.get_mut("sessions").and_then(Value::as_array_mut) else {
        return entries;
    };
    for session in sessions {
        let session_id = session["session_id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let session_label = session.get("label").cloned().unwrap_or(Value::Null);
        let Some(blocks) = session.get_mut("blocks").and_then(Value::as_array_mut) else {
            continue;
        };
        for block in std::mem::take(blocks) {
            let block_id = block["block_id"].as_str().unwrap_or_default().to_owned();
            let canonical = block["canonical"].as_str().unwrap_or_default().to_owned();
            // Same construction as rex object_generation_string: endpoint
            // generation + immutable object ids (content binding is the
            // snapshot id's job, not the generation's).
            let object_generation = format!("{endpoint_generation}:{session_id}:{block_id}");
            entries.push(json!({
                "runtime": "rex",
                "backend_kind": "rex",
                "backend_instance": alias,
                "endpoint_identity": hashed_identity,
                "endpoint_generation": endpoint_generation,
                "pane_id": block_id,
                "session_label": session_label,
                "block_label": block.get("label").cloned().unwrap_or(Value::Null),
                "canonical": canonical,
                "target": canonical,
                "terminal_ref": block["terminal_ref"],
                "object_generation": object_generation,
                "is_terminal": block["is_terminal"],
                "creator_name": block.get("creator_name").cloned().unwrap_or(Value::Null),
                "nesting": block["nesting"],
            }));
        }
    }
    entries
}

// ---------------------------------------------------------------------------
// terminal.list
// ---------------------------------------------------------------------------

fn handle_list(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    access: TerminalReadAccess<'_>,
    params: &Value,
    deadline: Instant,
) -> Value {
    handle_list_with_builtins_and_resolver(
        terminals,
        core_config,
        tui_config,
        access,
        params,
        deadline,
        resolve_tmux_binary,
    )
}

#[cfg(test)]
#[cfg_attr(not(unix), allow(dead_code))]
fn handle_list_with_resolver(
    terminals: &TerminalsConfig,
    params: &Value,
    deadline: Instant,
    tmux_bin_resolver: fn() -> Result<std::path::PathBuf, TmuxError>,
) -> Value {
    handle_list_with_builtins_and_resolver(
        terminals,
        &CoreEndpointConfig::Disabled,
        &TuiEndpointConfig::Disabled,
        TerminalReadAccess::LoopbackUnrestricted,
        params,
        deadline,
        tmux_bin_resolver,
    )
}

fn handle_list_with_builtins_and_resolver(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    access: TerminalReadAccess<'_>,
    params: &Value,
    deadline: Instant,
    tmux_bin_resolver: fn() -> Result<std::path::PathBuf, TmuxError>,
) -> Value {
    handle_list_with_builtins_and_options(
        terminals,
        core_config,
        tui_config,
        access,
        params,
        None,
        deadline,
        tmux_bin_resolver,
        None,
        ListOutput::Full,
    )
}

#[derive(PartialEq, Eq)]
enum ListOutput<'a> {
    Full,
    Cli,
    Providers(Option<(TerminalBackendKind, &'a str)>),
}

#[allow(clippy::too_many_arguments)]
fn handle_list_with_builtins_and_options(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    access: TerminalReadAccess<'_>,
    params: &Value,
    core_list_all: Option<bool>,
    deadline: Instant,
    tmux_bin_resolver: fn() -> Result<std::path::PathBuf, TmuxError>,
    tmux_bin_override: Option<&std::path::Path>,
    output: ListOutput<'_>,
) -> Value {
    use TerminalBackendKind as K;
    let providers_only = matches!(output, ListOutput::Providers(_));
    let method = TERMINAL_LIST_METHOD;
    let object = match validate_params_object(params, &["machine", "backend_instance", "limit"]) {
        Ok(obj) => obj,
        Err(err) => return err.into_json(method),
    };
    if let Err(err) = reject_cross_machine(object) {
        return err.into_json(method);
    }
    let backend_instance = match optional_endpoint_alias(object, "backend_instance") {
        Ok(alias) => alias,
        Err(err) => return err.into_json(method),
    };
    let limit =
        match optional_usize_in_range(object, "limit", 1, LIST_MAX_LIMIT, LIST_DEFAULT_LIMIT) {
            Ok(limit) => limit,
            Err(err) => return err.into_json(method),
        };

    let runtime = list_runtime_tag(
        terminals,
        core_config,
        tui_config,
        backend_instance.as_deref(),
    );
    let mut selected_endpoints = match select_endpoints(
        terminals,
        core_config,
        tui_config,
        backend_instance.as_deref(),
        true,
    ) {
        Ok(endpoints) => endpoints,
        Err(err) => return err.into_json(method),
    };
    if output != ListOutput::Cli
        && pty_terminal::SUPPORTED
        && backend_instance.is_none()
        && access == TerminalReadAccess::LoopbackUnrestricted
    {
        selected_endpoints.push(SelectedEndpoint::Pty);
    }
    if selected_endpoints.is_empty() {
        let providers = ProviderInventory::new(2).into_json(
            terminals,
            core_config,
            tui_config,
            access,
            backend_instance.as_deref(),
        );
        return json!({
            "ok": true,
            "runtime": runtime,
            "fallback_allowed": false,
            "providers": providers,
            "endpoints": [],
            "partial_failures": 0,
            "incomplete": false,
            "deadline_exceeded": false,
            "terminals": [],
            "returned_count": 0,
            "total_count": 0,
            "limit": limit,
            "truncated": false,
            "capabilities": capabilities_json(),
        });
    }

    let tmux_bin_needed = selected_endpoints
        .iter()
        .any(|ep| matches!(ep, SelectedEndpoint::Tmux(_, _)));
    let other_backend_selected = selected_endpoints
        .iter()
        .any(|ep| !matches!(ep, SelectedEndpoint::Tmux(_, _) | SelectedEndpoint::Pty));
    // A missing tmux executable must not starve rex or core endpoints: when other
    // backends are selected the tmux failure degrades into per-endpoint failure
    // summaries instead of a whole-answer error. With tmux-only selection the
    // original fail-closed behavior is kept.
    let tmux_bin = if tmux_bin_needed {
        let resolved_bin = match tmux_bin_override {
            Some(path) => Ok(path.to_path_buf()),
            None => tmux_bin_resolver(),
        };
        match resolved_bin {
            Ok(bin) => Some(Ok(bin)),
            Err(err) => {
                if other_backend_selected {
                    Some(Err(err))
                } else {
                    let mut pv = ProviderInventory::new(selected_endpoints.len());
                    for ep in &selected_endpoints {
                        if let SelectedEndpoint::Tmux(alias, sock) = ep {
                            let id = Some(endpoint_identity_for_socket(sock));
                            pv.err(K::Tmux, alias, id, Some(false), err.code);
                        }
                    }
                    let providers = pv.into_json(
                        terminals,
                        core_config,
                        tui_config,
                        access,
                        backend_instance.as_deref(),
                    );
                    let mut resp = err.into_json(method);
                    if let Some(obj) = resp.as_object_mut() {
                        obj.insert("providers".to_owned(), Value::Array(providers));
                    }
                    return resp;
                }
            }
        }
    } else {
        None
    };

    // Split fan-out: tmux and core endpoints run inline on this thread; rex
    // endpoints each run on their own runtime thread, joined within the shared deadline.
    let mut endpoint_summaries: Vec<Value> = Vec::with_capacity(selected_endpoints.len());
    let mut pv = ProviderInventory::new(selected_endpoints.len() + 2);
    let mut all_panes: Vec<Value> = Vec::new();
    let mut partial_failures = 0usize;
    let mut deadline_exceeded = false;
    let mut upstream_truncated = false;

    struct RexJob {
        alias: String,
        socket_path: String,
    }
    let mut rex_jobs: Vec<RexJob> = Vec::new();

    for endpoint in &selected_endpoints {
        match endpoint {
            SelectedEndpoint::Tmux(alias, socket_path) => {
                if Instant::now() >= deadline {
                    deadline_exceeded = true;
                    partial_failures += 1;
                    let id = Some(endpoint_identity_for_socket(socket_path));
                    pv.err(K::Tmux, alias, id, None, "deadline_exceeded");
                    endpoint_summaries.push(json!({
                        "ok": false,
                        "backend_kind": "tmux",
                        "backend_instance": alias,
                        "endpoint_identity": endpoint_identity_for_socket(socket_path),
                        "code": "deadline_exceeded",
                        "retryable": true,
                        "message": "overall terminal.list deadline exceeded before probing this endpoint",
                    }));
                    continue;
                }
                let tmux_bin = match tmux_bin
                    .as_ref()
                    .expect("tmux resolution recorded when needed")
                {
                    Ok(bin) => bin,
                    Err(err) => {
                        partial_failures += 1;
                        let id = Some(endpoint_identity_for_socket(socket_path));
                        pv.err(K::Tmux, alias, id, Some(false), err.code);
                        endpoint_summaries.push(json!({
                            "ok": false,
                            "backend_kind": "tmux",
                            "backend_instance": alias,
                            "endpoint_identity": endpoint_identity_for_socket(socket_path),
                            "code": err.code,
                            "retryable": err.retryable,
                            "message": err.message,
                        }));
                        continue;
                    }
                };
                match probe_and_list_endpoint(tmux_bin, alias, socket_path, deadline) {
                    Ok((probe, panes)) => {
                        let id = Some(probe.endpoint_identity.clone());
                        let g = Some(probe.endpoint_generation.clone());
                        pv.ok(K::Tmux, &probe.alias, id, g);
                        if providers_only {
                            continue;
                        }
                        let visible_panes: Vec<TmuxPane> = panes
                            .into_iter()
                            .filter(|pane| access.allows_object(alias, &pane.pane_id))
                            .collect();
                        endpoint_summaries.push(json!({
                            "ok": true,
                            "backend_kind": "tmux",
                            "backend_instance": probe.alias,
                            "endpoint_identity": probe.endpoint_identity,
                            "endpoint_generation": probe.endpoint_generation,
                            "tmux_version": probe.tmux_version,
                            "pane_count": visible_panes.len(),
                        }));
                        for pane in visible_panes {
                            all_panes.push(pane.to_json(&probe));
                        }
                    }
                    Err(err) => {
                        if err.code == "deadline_exceeded" {
                            deadline_exceeded = true;
                        }
                        partial_failures += 1;
                        let id = Some(endpoint_identity_for_socket(socket_path));
                        pv.err(K::Tmux, alias, id, None, err.code);
                        endpoint_summaries.push(json!({
                            "ok": false,
                            "backend_kind": "tmux",
                            "backend_instance": alias,
                            "endpoint_identity": endpoint_identity_for_socket(socket_path),
                            "code": err.code,
                            "retryable": err.retryable,
                            "message": err.message,
                        }));
                    }
                }
            }
            SelectedEndpoint::Rex(alias, socket_path) => {
                rex_jobs.push(RexJob {
                    alias: (*alias).to_owned(),
                    socket_path: (*socket_path).to_owned(),
                });
            }
            SelectedEndpoint::Core => {
                if let ListOutput::Providers(Some((K::Core, reason))) = output {
                    pv.err(K::Core, CORE_BUILTIN_ALIAS, None, None, reason);
                    continue;
                }
                if Instant::now() >= deadline {
                    deadline_exceeded = true;
                    partial_failures += 1;
                    pv.err(K::Core, CORE_BUILTIN_ALIAS, None, None, "deadline_exceeded");
                    endpoint_summaries.push(json!({
                        "ok": false,
                        "backend_kind": "core",
                        "backend_instance": CORE_BUILTIN_ALIAS,
                        "endpoint_identity": Value::Null,
                        "code": "deadline_exceeded",
                        "retryable": true,
                        "message": "overall terminal.list deadline exceeded before querying the core endpoint",
                    }));
                    continue;
                }
                match core_config {
                    CoreEndpointConfig::Configured(socket_path) => {
                        match core_terminal::list_endpoint_with_all(
                            socket_path,
                            core_list_all,
                            deadline,
                        ) {
                            Ok(listed) => {
                                let id = Some(listed.info.endpoint_identity.clone());
                                let g = Some(listed.info.endpoint_generation.clone());
                                pv.ok_with_core_methods(
                                    K::Core,
                                    CORE_BUILTIN_ALIAS,
                                    id,
                                    g,
                                    listed.hello_methods,
                                );
                                if providers_only {
                                    continue;
                                }
                                let allowed_scope = access.explicit_objects_for(CORE_BUILTIN_ALIAS);
                                let visible_records: Vec<_> = listed
                                    .terminals
                                    .into_iter()
                                    .filter(|record| {
                                        access.allows_object(CORE_BUILTIN_ALIAS, &record.address)
                                    })
                                    .collect();
                                let endpoint_truncated = match allowed_scope {
                                    Some(allowed) => {
                                        listed.truncated && visible_records.len() < allowed.len()
                                    }
                                    None => listed.truncated,
                                };
                                if endpoint_truncated {
                                    upstream_truncated = true;
                                }
                                let (endpoint_total_count, endpoint_hidden_finished) =
                                    match allowed_scope {
                                        Some(_) => (visible_records.len(), 0u64),
                                        None => (listed.total_count, listed.hidden_finished),
                                    };
                                endpoint_summaries.push(json!({
                                    "ok": true,
                                    "backend_kind": "core",
                                    "backend_instance": CORE_BUILTIN_ALIAS,
                                    "endpoint_identity": listed.info.endpoint_identity,
                                    "endpoint_generation": listed.info.endpoint_generation,
                                    "core_name": listed.info.core_name,
                                    "core_version": listed.info.version,
                                    "protocol_generation": listed.info.protocol_generation,
                                    "terminal_count": visible_records.len(),
                                    "total_count": endpoint_total_count,
                                    "hidden_finished": endpoint_hidden_finished,
                                    "truncated": endpoint_truncated,
                                }));
                                for record in visible_records {
                                    all_panes.push(record.to_list_json(&listed.info));
                                }
                            }
                            Err(err) => {
                                let hello_methods = err.hello_methods;
                                let err = err.error;
                                if err.code == "deadline_exceeded" {
                                    deadline_exceeded = true;
                                }
                                partial_failures += 1;
                                pv.err_with_core_methods(
                                    K::Core,
                                    CORE_BUILTIN_ALIAS,
                                    None,
                                    None,
                                    &err.code,
                                    hello_methods,
                                );
                                endpoint_summaries.push(json!({
                                    "ok": false,
                                    "backend_kind": "core",
                                    "backend_instance": CORE_BUILTIN_ALIAS,
                                    "endpoint_identity": Value::Null,
                                    "code": err.code,
                                    "retryable": err.retryable,
                                    "delivery_state": err.delivery_state,
                                    "message": err.message,
                                }));
                            }
                        }
                    }
                    CoreEndpointConfig::Unconfigured(reason) => {
                        partial_failures += 1;
                        let code = "herdr_core_socket_unconfigured";
                        pv.err(K::Core, CORE_BUILTIN_ALIAS, None, Some(false), code);
                        endpoint_summaries.push(json!({
                            "ok": false,
                            "backend_kind": "core",
                            "backend_instance": CORE_BUILTIN_ALIAS,
                            "endpoint_identity": Value::Null,
                            "code": "herdr_core_socket_unconfigured",
                            "retryable": false,
                            "delivery_state": "not_delivered",
                            "message": reason,
                        }));
                    }
                    CoreEndpointConfig::Disabled => {}
                }
            }
            SelectedEndpoint::Tui => {
                if let ListOutput::Providers(Some((K::Tui, reason))) = output
                    && let TuiEndpointConfig::Configured(path) = tui_config
                {
                    let id = Some(tui_terminal::endpoint_identity_for_path(path));
                    pv.err(K::Tui, TUI_BUILTIN_ALIAS, id, None, reason);
                    continue;
                }
                if Instant::now() >= deadline {
                    deadline_exceeded = true;
                    partial_failures += 1;
                    let endpoint_identity = match tui_config {
                        TuiEndpointConfig::Configured(path) => {
                            json!(tui_terminal::endpoint_identity_for_path(path))
                        }
                        _ => Value::Null,
                    };
                    let id = endpoint_identity.as_str().map(str::to_owned);
                    pv.err(K::Tui, TUI_BUILTIN_ALIAS, id, None, "deadline_exceeded");
                    endpoint_summaries.push(json!({
                        "ok": false,
                        "backend_kind": "tui",
                        "backend_instance": TUI_BUILTIN_ALIAS,
                        "endpoint_identity": endpoint_identity,
                        "code": "deadline_exceeded",
                        "retryable": true,
                        "message": "overall terminal.list deadline exceeded before querying the tui endpoint",
                    }));
                    continue;
                }
                match tui_config {
                    TuiEndpointConfig::Configured(socket_path) => {
                        match tui_terminal::list_endpoint(socket_path, deadline) {
                            Ok(listed) => {
                                let id = Some(listed.info.endpoint_identity.clone());
                                let g = listed.info.endpoint_generation.clone();
                                pv.ok(K::Tui, TUI_BUILTIN_ALIAS, id, g);
                                if providers_only {
                                    continue;
                                }
                                let visible_panes: Vec<_> = listed
                                    .panes
                                    .into_iter()
                                    .filter(|record| {
                                        access.allows_object(TUI_BUILTIN_ALIAS, &record.pane_id)
                                    })
                                    .collect();
                                endpoint_summaries.push(json!({
                                    "ok": true,
                                    "backend_kind": "tui",
                                    "backend_instance": TUI_BUILTIN_ALIAS,
                                    "endpoint_identity": listed.info.endpoint_identity,
                                    "endpoint_generation": listed.info.endpoint_generation,
                                    "generation_established": listed.info.generation_established(),
                                    "tui_version": listed.info.version,
                                    "protocol_version": listed.info.protocol,
                                    "pane_count": visible_panes.len(),
                                }));
                                for record in visible_panes {
                                    all_panes.push(record.to_list_json(&listed.info));
                                }
                            }
                            Err(err) => {
                                if err.code == "deadline_exceeded" {
                                    deadline_exceeded = true;
                                }
                                partial_failures += 1;
                                let id =
                                    Some(tui_terminal::endpoint_identity_for_path(socket_path));
                                // Missing sockets and interrupted connections share this code.
                                let detected = (err.code == "herdr_tui_unreachable"
                                    && !err.retryable)
                                    .then_some(false);
                                pv.err(K::Tui, TUI_BUILTIN_ALIAS, id, detected, &err.code);
                                endpoint_summaries.push(json!({
                                    "ok": false,
                                    "backend_kind": "tui",
                                    "backend_instance": TUI_BUILTIN_ALIAS,
                                    "endpoint_identity": tui_terminal::endpoint_identity_for_path(socket_path),
                                    "code": err.code,
                                    "retryable": err.retryable,
                                    "delivery_state": err.delivery_state,
                                    "message": err.message,
                                }));
                            }
                        }
                    }
                    TuiEndpointConfig::Unconfigured(reason) => {
                        partial_failures += 1;
                        let code = "herdr_tui_socket_unconfigured";
                        pv.err(K::Tui, TUI_BUILTIN_ALIAS, None, Some(false), code);
                        endpoint_summaries.push(json!({
                            "ok": false,
                            "backend_kind": "tui",
                            "backend_instance": TUI_BUILTIN_ALIAS,
                            "endpoint_identity": Value::Null,
                            "code": "herdr_tui_socket_unconfigured",
                            "retryable": false,
                            "delivery_state": "not_delivered",
                            "message": reason,
                        }));
                    }
                    TuiEndpointConfig::Disabled => {}
                }
            }
            SelectedEndpoint::Pty => {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                let listed = if providers_only {
                    pty_terminal::endpoint()
                        .map(|(identity, generation)| (identity, generation, Vec::new()))
                } else {
                    pty_terminal::list()
                };
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                match listed {
                    Ok((identity, generation, entries)) => {
                        pv.ok(
                            K::Pty,
                            pty_terminal::ALIAS,
                            Some(identity.clone()),
                            Some(generation.clone()),
                        );
                        endpoint_summaries.push(json!({"ok": true, "backend_kind":"pty", "backend_instance":"pty",
                            "endpoint_identity":identity, "endpoint_generation":generation, "terminal_count":entries.len()}));
                        all_panes.extend(entries);
                    }
                    Err(err) => {
                        partial_failures += 1;
                        pv.err(K::Pty, pty_terminal::ALIAS, None, None, err.code);
                        endpoint_summaries.push(json!({"ok":false,"backend_kind":"pty","backend_instance":"pty","code":err.code,"message":err.message}));
                    }
                }
            }
        }
    }

    // Run rex endpoint fan-out: one confined runtime thread per endpoint.
    #[cfg(unix)]
    {
        let rex_params = params_without_machine(object);
        let mut remaining: Vec<(String, String)> = rex_jobs
            .iter()
            .map(|job| (job.alias.clone(), job.socket_path.clone()))
            .collect();
        for chunk in remaining.chunks(REX_FANOUT_MAX_THREADS).map(|c| c.to_vec()) {
            if Instant::now() >= deadline {
                deadline_exceeded = true;
                partial_failures += chunk.len();
                for (alias, socket_path) in &chunk {
                    let id = Some(rex_terminal::hashed_endpoint_identity(socket_path));
                    pv.err(K::Rex, alias, id, None, "deadline_exceeded");
                    endpoint_summaries.push(json!({
                        "ok": false,
                        "backend_kind": "rex",
                        "backend_instance": alias,
                        "endpoint_identity": rex_terminal::hashed_endpoint_identity(socket_path),
                        "code": "deadline_exceeded",
                        "retryable": true,
                        "message": "overall terminal.list deadline exceeded before querying this endpoint",
                    }));
                }
                continue;
            }
            let chunk_jobs: Vec<RexFanoutJob> = chunk
                .iter()
                .map(|(alias, socket)| RexFanoutJob {
                    alias: alias.clone(),
                    socket_path: socket.clone(),
                    params_override: None,
                    allowed_objects: access.explicit_objects_for(alias).cloned(),
                })
                .collect();
            let handles = spawn_rex_jobs(&chunk_jobs, "list", &rex_params, deadline);
            for (alias, outcome) in join_rex_jobs(&chunk_jobs, handles, deadline) {
                let socket_path = chunk
                    .iter()
                    .find(|(a, _)| a == &alias)
                    .map(|(_, s)| s.clone())
                    .unwrap_or_default();
                let id = Some(rex_terminal::hashed_endpoint_identity(&socket_path));
                match outcome {
                    Ok(mut value) => {
                        let g = value["endpoint_generation_string"]
                            .as_str()
                            .map(str::to_owned);
                        pv.ok(K::Rex, &alias, id, g);
                        if providers_only {
                            continue;
                        }
                        let entries: Vec<Value> =
                            flatten_rex_list_entries(&mut value, &alias, &socket_path)
                                .into_iter()
                                .filter(|entry| {
                                    entry
                                        .get("canonical")
                                        .and_then(Value::as_str)
                                        .and_then(|c| c.strip_prefix("rex:"))
                                        .is_some_and(|obj_id| access.allows_object(&alias, obj_id))
                                })
                                .collect();
                        endpoint_summaries.push(json!({
                            "ok": true,
                            "backend_kind": "rex",
                            "backend_instance": alias,
                            "endpoint_identity": rex_terminal::hashed_endpoint_identity(&socket_path),
                            "endpoint_generation": value["endpoint_generation_string"],
                            "block_count": entries.len(),
                        }));
                        all_panes.extend(entries);
                    }
                    Err(RexOutcome::Adapter(err)) => {
                        if err.kind == "deadline_exceeded" {
                            deadline_exceeded = true;
                        }
                        partial_failures += 1;
                        pv.err(K::Rex, &alias, id, None, err.kind);
                        endpoint_summaries.push(json!({
                            "ok": false,
                            "backend_kind": "rex",
                            "backend_instance": alias,
                            "endpoint_identity": rex_terminal::hashed_endpoint_identity(&socket_path),
                            "code": err.kind,
                            "retryable": err.retryable,
                            "message": err.message,
                        }));
                    }
                    Err(RexOutcome::Stuck) => {
                        deadline_exceeded = true;
                        partial_failures += 1;
                        pv.err(K::Rex, &alias, id, None, "deadline_exceeded");
                        endpoint_summaries.push(json!({
                            "ok": false,
                            "backend_kind": "rex",
                            "backend_instance": alias,
                            "endpoint_identity": rex_terminal::hashed_endpoint_identity(&socket_path),
                            "code": "deadline_exceeded",
                            "retryable": true,
                            "message": "rex endpoint list did not finish within its deadline budget",
                        }));
                    }
                }
            }
        }
        remaining.clear();
    }
    #[cfg(not(unix))]
    for job in &rex_jobs {
        partial_failures += 1;
        let id = Some(rex_terminal::hashed_endpoint_identity(&job.socket_path));
        pv.err(K::Rex, &job.alias, id, None, "rex_unsupported_platform");
        endpoint_summaries.push(json!({
            "ok": false,
            "backend_kind": "rex",
            "backend_instance": job.alias,
            "endpoint_identity": rex_terminal::hashed_endpoint_identity(&job.socket_path),
            "code": "rex_unsupported_platform",
            "retryable": false,
            "message": "local rex Unix sockets are only supported on Unix platforms",
        }));
    }

    let providers = pv.into_json(
        terminals,
        core_config,
        tui_config,
        access,
        backend_instance.as_deref(),
    );

    if providers_only {
        return json!({"providers": providers});
    }
    // Inventory is sorted independently of fan-out order. Bind by backend and
    // instance so a failed probe cannot inherit a sibling's capabilities.
    let mut projections = BTreeMap::new();
    for provider in &providers {
        let kind = match provider["kind"].as_str() {
            Some("herdr-core") => K::Core,
            Some("tui") => K::Tui,
            Some("tmux") => K::Tmux,
            Some("rex") => K::Rex,
            Some("pty") => K::Pty,
            _ => continue,
        };
        let backend = if kind == K::Core {
            "core"
        } else {
            provider_kind_str(kind)
        };
        let instance = provider["instance"].as_str().unwrap_or_default();
        let caps = endpoint_capabilities(kind, &provider["capabilities"]);
        let reasons = probe_reasons(
            kind,
            &caps,
            provider["reason"].as_str(),
            access.writes_allowed(),
            provider["write_opt_in"] != false,
        );
        projections.insert((backend, instance), (caps, reasons));
    }
    for row in endpoint_summaries
        .iter_mut()
        .chain(all_panes.iter_mut().take(limit))
    {
        let key = (
            row["backend_kind"].as_str().unwrap_or_default(),
            row["backend_instance"].as_str().unwrap_or_default(),
        );
        if let Some((caps, reasons)) = projections.get(&key).cloned() {
            row["capabilities"] = caps;
            row["probe_reason"] = reasons;
        }
    }

    // If a single explicit endpoint was requested and failed, fail closed at the top level.
    if backend_instance.is_some() && partial_failures == endpoint_summaries.len() {
        let first = &endpoint_summaries[0];
        let failed_runtime = match first["backend_kind"].as_str() {
            Some("rex") => "rex",
            Some("core") => "core",
            Some("tui") => "tui",
            _ => runtime,
        };
        let delivery_state = first
            .get("delivery_state")
            .and_then(Value::as_str)
            .unwrap_or("not_delivered");
        let mut response = json!({
            "ok": false,
            "code": first["code"],
            "method": method,
            "runtime": failed_runtime,
            "fallback_allowed": false,
            "delivery_state": delivery_state,
            "retryable": first["retryable"],
            "message": first["message"],
            "providers": providers,
            "endpoints": endpoint_summaries,
        });
        apply_timeout_flags(
            &mut response,
            first["code"].as_str().unwrap_or_default(),
            deadline_exceeded,
        );
        return response;
    }

    let total_count = all_panes.len();
    let truncated = upstream_truncated || total_count > limit;
    let mut returned: Vec<Value> = all_panes.into_iter().take(limit).collect();
    // Project managed labels (runtime-owned metadata, `terminal.label`) onto
    // every returned row. Rows without identity keys or without a metadata row
    // keep explicit `null`. Store failures fail closed: a dropped or corrupted
    // label must never be silently replaced with `null`.
    if !returned.is_empty() {
        let store = match core_terminal::open_default_state_store() {
            Ok(store) => store,
            Err(error) => return router_error_json(method, "state_store_unavailable", error),
        };
        for row in &mut returned {
            if let Err(error) = crate::terminal_metadata::apply_label_projection(&store, row) {
                return router_error_json(method, "state_store_unavailable", error);
            }
        }
    }
    for row in &mut returned {
        if row.get("label").is_none() {
            row["label"] = Value::Null;
        }
    }
    let returned_count = returned.len();
    let incomplete = deadline_exceeded || partial_failures > 0 || truncated;

    json!({
        "ok": true,
        "runtime": runtime,
        "fallback_allowed": false,
        "providers": providers,
        "endpoints": endpoint_summaries,
        "partial_failures": partial_failures,
        "incomplete": incomplete,
        "deadline_exceeded": deadline_exceeded,
        "terminals": returned,
        "returned_count": returned_count,
        "total_count": total_count,
        "limit": limit,
        "truncated": truncated,
    })
}

// ---------------------------------------------------------------------------
// terminal.wait / terminal.events shared observation surface
// ---------------------------------------------------------------------------

fn terminal_selector_object(object: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for key in [
        "machine",
        "backend_instance",
        "target",
        "terminal_ref",
        "expected_generation",
    ] {
        if let Some(value) = object.get(key) {
            out.insert(key.to_owned(), value.clone());
        }
    }
    out
}

fn terminal_observation_error(
    method: &str,
    code: &'static str,
    message: impl Into<String>,
) -> Value {
    router_error_json(method, code, message.into())
}

fn terminal_observation_state(get: &Value) -> String {
    if get.get("exit").is_some_and(|v| !v.is_null())
        || get.get("status").and_then(Value::as_str) == Some("exited")
        || get.get("state").and_then(Value::as_str) == Some("finished")
        || get.get("pane_dead").and_then(Value::as_bool) == Some(true)
    {
        "exited".to_owned()
    } else if get.get("status").and_then(Value::as_str) == Some("running")
        || get.get("state").and_then(Value::as_str) == Some("running")
    {
        "running".to_owned()
    } else {
        "unknown".to_owned()
    }
}

/// Core projections historically emit `backend_kind: "core"` while the unified
/// provider vocabulary (descriptor table, verb support, provider summaries)
/// uses `"herdr-core"`. Cursor payloads carry the canonical provider kind so
/// the cross-provider validation compares like with like; the outward-facing
/// list/get/read shapes are unchanged.
fn observation_backend_kind(get: &Value) -> Value {
    match get.get("backend_kind").and_then(Value::as_str) {
        Some("core") => json!("herdr-core"),
        other => other.map(|s| json!(s)).unwrap_or(Value::Null),
    }
}

fn terminal_observation_cursor_payload(read: &Value, get: &Value) -> Value {
    json!({
        "schema_version": 1,
        "backend_kind": observation_backend_kind(get),
        "backend_instance": get.get("backend_instance").cloned().unwrap_or(Value::Null),
        "endpoint_identity": get.get("endpoint_identity").cloned().unwrap_or(Value::Null),
        "endpoint_generation": get.get("endpoint_generation").cloned().unwrap_or(Value::Null),
        "object_id": get.get("object_id").cloned()
            .or_else(|| get.get("pane_id").cloned())
            .unwrap_or(Value::Null),
        "object_generation": get.get("object_generation").cloned().unwrap_or(Value::Null),
        "state": terminal_observation_state(get),
        "output_revision": read.get("snapshot_id").cloned().unwrap_or(Value::Null),
        "label": get.get("label").cloned().unwrap_or(Value::Null),
    })
}

fn terminal_encode_cursor(payload: &Value) -> String {
    use base64::Engine as _;
    format!(
        "toc1.{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(payload).unwrap_or_default())
    )
}

fn terminal_decode_cursor(method: &str, cursor: &str) -> Result<Value, Value> {
    use base64::Engine as _;
    let Some(encoded) = cursor.strip_prefix("toc1.") else {
        return Err(terminal_observation_error(
            method,
            "invalid_cursor",
            "terminal events cursor must use the toc1 schema",
        ));
    };
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| {
            terminal_observation_error(
                method,
                "invalid_cursor",
                "terminal events cursor is not valid base64url",
            )
        })?;
    let payload: Value = serde_json::from_slice(&bytes).map_err(|_| {
        terminal_observation_error(
            method,
            "invalid_cursor",
            "terminal events cursor is not valid JSON",
        )
    })?;
    if payload.get("schema_version").and_then(Value::as_u64) != Some(1) {
        return Err(terminal_observation_error(
            method,
            "invalid_cursor",
            "terminal events cursor schema_version is unsupported",
        ));
    }
    Ok(payload)
}

/// Extracts the provider object id embedded in a `terminal_ref` or canonical
/// `target` selector, or `None` when the selector shape is unrecognized. Used
/// by `terminal.events` to reject cursors that belong to a different object
/// before any observation: refs are pipe-segmented `<schema>|<instance>|
/// <identity>|<generation>|<object…>` tuples, canonical targets carry the id
/// after the provider prefix (Rex uses the trailing `block:<id>` component).
fn selector_object_id_part(object: &Map<String, Value>) -> Option<String> {
    if let Some(reference) = object.get("terminal_ref").and_then(Value::as_str) {
        let parts: Vec<&str> = reference.split('|').collect();
        match parts.as_slice() {
            ["pty_ref_v1", _, _, _, object_id, _]
            | ["core_ref_v1", _, _, _, object_id, _]
            | ["tui_ref_v1", _, _, _, object_id, _]
            | ["tmux_ref_v1", _, _, _, object_id, _] => return Some((*object_id).to_owned()),
            ["rex_ref_v1", _, _, _, _, block_id] => return Some((*block_id).to_owned()),
            _ => return None,
        }
    }
    let target = object.get("target").and_then(Value::as_str)?;
    // Only canonical selectors embed the provider's object id. tmux human
    // selectors ('tmux:<session>:<window>.<pane>') name a position, not the
    // canonical '%<id>' pane object the cursor binds, so they are not
    // statically extractable: the provider resolver canonicalises them and
    // the post-observation object_id comparison catches any genuine drift.
    if let Some(rest) = target.strip_prefix("tmux:") {
        if rest.len() > 1 && rest.starts_with('%') && rest[1..].bytes().all(|b| b.is_ascii_digit())
        {
            return Some(rest.to_owned());
        }
        return None;
    }
    for prefix in ["pty:", "core:", "tui:"] {
        if let Some(id) = target.strip_prefix(prefix) {
            return Some(id.to_owned());
        }
    }
    if target.starts_with("rex:session:") && target.contains("/block:") {
        // The provider object id keeps the `block:` prefix (it is the full
        // canonical block id), so the trailing path component is extracted
        // verbatim — never stripped — to match cursor/observation object_id.
        return target.rsplit('/').next().map(str::to_owned);
    }
    None
}

fn unsupported_observation_provider(method: &str, verb: &str, route: &SingleRoute) -> Value {
    let kind = match route {
        SingleRoute::Core => TerminalBackendKind::Core,
        SingleRoute::Tui => TerminalBackendKind::Tui,
        SingleRoute::Tmux => TerminalBackendKind::Tmux,
        SingleRoute::Rex(_) => TerminalBackendKind::Rex,
        SingleRoute::Pty => TerminalBackendKind::Pty,
    };
    router_error_json(
        method,
        "unsupported_capability",
        format!(
            "terminal.{verb} is not opened for provider '{}'; the verb table marks this pair unsupported",
            provider_kind_str(kind)
        ),
    )
}

fn route_backend_kind(route: &SingleRoute) -> TerminalBackendKind {
    match route {
        SingleRoute::Core => TerminalBackendKind::Core,
        SingleRoute::Tui => TerminalBackendKind::Tui,
        SingleRoute::Tmux => TerminalBackendKind::Tmux,
        SingleRoute::Rex(_) => TerminalBackendKind::Rex,
        SingleRoute::Pty => TerminalBackendKind::Pty,
    }
}

/// Projects the managed `label` metadata onto a non-PTY terminal projection.
/// Metadata corruption or an unavailable store fails closed with
/// `state_store_unavailable` (same honesty rule as the PTY provider) instead
/// of fabricating `label: null`.
fn project_managed_label(method: &str, projected: &mut Value) -> Result<(), Value> {
    let store = core_terminal::open_default_state_store()
        .map_err(|error| terminal_observation_error(method, "state_store_unavailable", error))?;
    crate::terminal_metadata::apply_label_projection(&store, projected)
        .map_err(|error| terminal_observation_error(method, "state_store_unavailable", error))
}

/// PTY output capture for observation. On platforms without the built-in PTY
/// host the provider is unavailable: reads fail closed as unsupported instead
/// of fabricating output.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn pty_observation_read(
    selector: &Map<String, Value>,
    source: tmux_terminal::ReadSource,
    lines: usize,
    max_bytes: usize,
) -> Value {
    pty_terminal::read(selector, source, lines, max_bytes)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn pty_observation_read(
    _selector: &Map<String, Value>,
    _source: tmux_terminal::ReadSource,
    _lines: usize,
    _max_bytes: usize,
) -> Value {
    json!({"ok": false, "code": "unsupported_capability", "message": "built-in PTY is not available on this platform", "retryable": false, "fallback_allowed": false})
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn pty_observation_get(method: &str, selector: &Map<String, Value>) -> Value {
    pty_terminal::get(method, selector)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn pty_observation_get(method: &str, _selector: &Map<String, Value>) -> Value {
    json!({"ok": false, "code": "unsupported_capability", "method": method, "message": "built-in PTY is not available on this platform", "retryable": false, "fallback_allowed": false})
}

/// Shared read+metadata observation capture for `terminal.wait` and
/// `terminal.events` across every provider. The read proves current output;
/// the metadata projection proves state, generation identity and managed
/// label. Both go through the exact `terminal.read`/`terminal.get` routing so
/// endpoint/object admission and generation pins are identical.
#[allow(clippy::too_many_arguments)]
fn capture_observation(
    method: &str,
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    access: TerminalReadAccess<'_>,
    object: &Map<String, Value>,
    route: &SingleRoute,
    source: tmux_terminal::ReadSource,
    lines: usize,
    max_bytes: usize,
    deadline: Instant,
) -> Result<(Value, Value), Value> {
    let selector = terminal_selector_object(object);
    let selector_value = Value::Object(selector.clone());
    let read = if matches!(route, SingleRoute::Pty) {
        pty_observation_read(&selector, source, lines, max_bytes)
    } else {
        let mut params = selector_value.clone();
        if let Some(obj) = params.as_object_mut() {
            obj.insert("source".to_owned(), json!(source.as_str()));
            obj.insert("lines".to_owned(), json!(lines));
            obj.insert("max_bytes".to_owned(), json!(max_bytes));
        }
        handle_read(
            terminals,
            core_config,
            tui_config,
            access,
            &params,
            deadline,
        )
    };
    if read.get("ok") != Some(&json!(true)) {
        let mut read = read;
        read["method"] = json!(method);
        return Err(read);
    }
    let get = if matches!(route, SingleRoute::Pty) {
        pty_observation_get(method, &selector)
    } else {
        handle_get_with_options(
            terminals,
            core_config,
            tui_config,
            access,
            method,
            &selector_value,
            deadline,
            None,
        )
    };
    if get.get("ok") != Some(&json!(true)) {
        return Err(get);
    }
    Ok((read, get))
}

fn terminal_wait_cancelled(request_cancellation: Option<&AtomicBool>) -> bool {
    request_cancellation.is_some_and(|cancelled| cancelled.load(Ordering::SeqCst))
}

fn terminal_wait_cancelled_response(method: &str) -> Value {
    terminal_observation_error(
        method,
        "request_cancelled",
        "terminal wait was cancelled by the caller",
    )
}

fn handle_wait(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    access: TerminalReadAccess<'_>,
    params: &Value,
    deadline: Instant,
    request_cancellation: Option<&AtomicBool>,
) -> Value {
    let method = TERMINAL_WAIT_METHOD;
    let object = match validate_params_object(
        params,
        &[
            "machine",
            "backend_instance",
            "target",
            "terminal_ref",
            "expected_generation",
            "text",
            "state",
            "timeout_ms",
            "source",
            "lines",
            "max_bytes",
        ],
    ) {
        Ok(obj) => obj,
        Err(err) => return err.into_json(method),
    };
    if let Err(err) = reject_cross_machine(object) {
        return err.into_json(method);
    }
    let text = match object.get("text") {
        None | Some(Value::Null) => None,
        Some(Value::String(text))
            if !text.is_empty() && text.len() <= 512 && !text.contains('\0') =>
        {
            Some(text.clone())
        }
        _ => {
            return terminal_observation_error(
                method,
                "invalid_params",
                "wait text must be a non-empty string of at most 512 bytes without NUL",
            );
        }
    };
    let wait_for_exit = match object.get("state") {
        None | Some(Value::Null) => false,
        Some(Value::String(state)) if state == "exited" => true,
        _ => {
            return terminal_observation_error(
                method,
                "invalid_params",
                "wait state currently supports only 'exited'",
            );
        }
    };
    if text.is_none() && !wait_for_exit {
        return terminal_observation_error(
            method,
            "invalid_params",
            "wait requires a text condition or state:'exited'",
        );
    }
    let timeout_ms = match object.get("timeout_ms") {
        None | Some(Value::Null) => 1_000,
        Some(Value::Number(n)) if n.as_u64().is_some_and(|v| v <= 15_000) => n.as_u64().unwrap(),
        _ => {
            return terminal_observation_error(
                method,
                "invalid_params",
                "timeout_ms must be an integer in 0..=15000",
            );
        }
    };
    let source = match optional_read_source(object) {
        Ok(source) => source,
        Err(err) => return err.into_json(method),
    };
    let lines =
        match optional_usize_in_range(object, "lines", 1, READ_MAX_LINES, READ_DEFAULT_LINES) {
            Ok(lines) => lines,
            Err(err) => return err.into_json(method),
        };
    let max_bytes = match optional_usize_in_range(
        object,
        "max_bytes",
        1,
        READ_MAX_BYTES,
        READ_DEFAULT_MAX_BYTES,
    ) {
        Ok(max_bytes) => max_bytes,
        Err(err) => return err.into_json(method),
    };
    let route = match discriminate_single_route(terminals, core_config, tui_config, object) {
        Ok(route) => route,
        Err(err) => return err.into_json(method),
    };
    if !provider_supports(route_backend_kind(&route), "wait") {
        return unsupported_observation_provider(method, "wait", &route);
    }

    if terminal_wait_cancelled(request_cancellation) {
        return terminal_wait_cancelled_response(method);
    }
    let _wait_serial = loop {
        if terminal_wait_cancelled(request_cancellation) {
            return terminal_wait_cancelled_response(method);
        }
        match TERMINAL_WAIT_SERIAL.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(std::sync::TryLockError::Poisoned(err)) => break err.into_inner(),
        }
    };
    let started = Instant::now();
    let wait_deadline = started
        + Duration::from_millis(timeout_ms).min(deadline.saturating_duration_since(Instant::now()));
    let mut polls = 0u64;
    loop {
        if terminal_wait_cancelled(request_cancellation) {
            return terminal_wait_cancelled_response(method);
        }
        polls += 1;
        let (read, get) = match capture_observation(
            method,
            terminals,
            core_config,
            tui_config,
            access,
            object,
            &route,
            source,
            lines,
            max_bytes,
            deadline,
        ) {
            Ok(observed) => observed,
            Err(err) => return err,
        };
        let state = terminal_observation_state(&get);
        let truncated = read
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || read
                .get("observation_gap")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            || read.get("complete").and_then(Value::as_bool) == Some(false);
        let visible_match = text.as_deref().is_some_and(|needle| {
            read.get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .contains(needle)
        });
        let text_matched = visible_match && !truncated;
        let state_matched = wait_for_exit && state == "exited";
        let outcome = if text_matched || state_matched {
            Some(if text_matched {
                "matched"
            } else {
                "state_reached"
            })
        } else if state == "exited" {
            Some("exited")
        } else if Instant::now() >= wait_deadline {
            Some("checkpoint")
        } else {
            None
        };
        if let Some(outcome) = outcome {
            let mut response = read;
            response["method"] = json!(method);
            response["wait"] = json!({
                "outcome": outcome,
                "text_matched": text_matched,
                "state_matched": state_matched,
                "state": state,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "timeout_ms": timeout_ms,
                "polls": polls,
                "observation_gap": truncated,
                "gap_reason": if truncated { json!("snapshot_truncated_or_incomplete") } else { Value::Null },
            });
            response["state"] = json!(state);
            response["label"] = get.get("label").cloned().unwrap_or(Value::Null);
            return response;
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn handle_events(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    access: TerminalReadAccess<'_>,
    params: &Value,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_EVENTS_METHOD;
    let object = match validate_params_object(
        params,
        &[
            "machine",
            "backend_instance",
            "target",
            "terminal_ref",
            "expected_generation",
            "cursor",
            "limit",
        ],
    ) {
        Ok(obj) => obj,
        Err(err) => return err.into_json(method),
    };
    if let Err(err) = reject_cross_machine(object) {
        return err.into_json(method);
    }
    let limit = match optional_usize_in_range(object, "limit", 1, 100, 50) {
        Ok(limit) => limit,
        Err(err) => return err.into_json(method),
    };
    let prior = match object.get("cursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(cursor)) if cursor.len() <= 2048 => {
            match terminal_decode_cursor(method, cursor) {
                Ok(cursor) => Some(cursor),
                Err(err) => return err,
            }
        }
        _ => {
            return terminal_observation_error(
                method,
                "invalid_params",
                "cursor must be a string of at most 2048 bytes",
            );
        }
    };
    let route = match discriminate_single_route(terminals, core_config, tui_config, object) {
        Ok(route) => route,
        Err(err) => return err.into_json(method),
    };
    if !provider_supports(route_backend_kind(&route), "events") {
        return unsupported_observation_provider(method, "events", &route);
    }
    if let Some(prior) = prior.as_ref() {
        if prior.get("backend_kind").and_then(Value::as_str)
            != Some(provider_kind_str(route_backend_kind(&route)))
        {
            return terminal_observation_error(
                method,
                "invalid_cursor",
                "terminal events cursor belongs to a different provider",
            );
        }
        if let Some(object_id) = selector_object_id_part(object)
            && prior.get("object_id").and_then(Value::as_str) != Some(object_id.as_str())
        {
            return terminal_observation_error(
                method,
                "stale_cursor",
                "terminal events cursor belongs to a different object",
            );
        }
    }
    let caller_expected_generation = object.contains_key("expected_generation")
        && !object
            .get("expected_generation")
            .is_some_and(Value::is_null);

    let observed = capture_observation(
        method,
        terminals,
        core_config,
        tui_config,
        access,
        object,
        &route,
        tmux_terminal::ReadSource::History,
        READ_MAX_LINES,
        READ_MAX_BYTES,
        deadline,
    );
    let (read, get) = match observed {
        Ok(observed) => observed,
        Err(err) => {
            let code = err.get("code").and_then(Value::as_str).unwrap_or_default();
            if matches!(
                code,
                "invalid_params" | "invalid_target" | "stale_generation"
            ) {
                return err;
            }
            if code == "stale_target" && caller_expected_generation {
                // The caller pinned the generation explicitly: the mismatch is
                // a caller-visible contract violation, never a silent removal.
                return err;
            }
            // Confirmed removal only: the provider positively reported the
            // object absent. `stale_target` is a generation mismatch — it
            // proves nothing about the object's existence, so it falls
            // through to the observation_gap branch below with the cursor
            // kept, identically for every provider.
            if let Some(prior) = prior.as_ref()
                && code == "target_not_found"
            {
                let already_removed = prior.get("removed").and_then(Value::as_bool) == Some(true);
                let mut removed_cursor = prior.clone();
                removed_cursor["removed"] = json!(true);
                let events = if already_removed {
                    Vec::new()
                } else {
                    vec![json!({"kind":"removed","reason":code})]
                };
                let event_count = events.len();
                return json!({
                    "ok": true,
                    "method": method,
                    "fallback_allowed": false,
                    "events": events,
                    "event_count": event_count,
                    "next_cursor": terminal_encode_cursor(&removed_cursor),
                    "observation_gap": false,
                    "truncated": false,
                });
            }
            if prior.is_some() {
                return json!({
                    "ok": true,
                    "method": method,
                    "fallback_allowed": false,
                    "events": [{"kind":"observation_gap","reason":"endpoint_observation_failed","code":code}],
                    "event_count": 1,
                    "next_cursor": object.get("cursor").cloned().unwrap_or(Value::Null),
                    "observation_gap": true,
                    "truncated": false,
                });
            }
            return err;
        }
    };
    let current = terminal_observation_cursor_payload(&read, &get);
    let next_cursor = terminal_encode_cursor(&current);
    let truncated = read
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || read
            .get("observation_gap")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || read.get("complete").and_then(Value::as_bool) == Some(false);
    let mut events = Vec::new();
    if let Some(prior) = prior {
        for key in [
            "object_id",
            "object_generation",
            "backend_instance",
            "endpoint_identity",
        ] {
            if prior.get(key) != current.get(key) {
                return terminal_observation_error(
                    method,
                    "stale_cursor",
                    format!("terminal events cursor does not match current {key}"),
                );
            }
        }
        if prior.get("endpoint_generation") != current.get("endpoint_generation") {
            events.push(json!({"kind":"observation_gap","reason":"endpoint_generation_changed"}));
        }
        if prior.get("state") != current.get("state") {
            events.push(json!({
                "kind":"state_changed",
                "from": prior.get("state").cloned().unwrap_or(Value::Null),
                "to": current.get("state").cloned().unwrap_or(Value::Null),
            }));
        }
        if prior.get("output_revision") != current.get("output_revision") {
            events.push(json!({
                "kind":"output_changed",
                "from": prior.get("output_revision").cloned().unwrap_or(Value::Null),
                "to": current.get("output_revision").cloned().unwrap_or(Value::Null),
            }));
        }
        if prior.get("label") != current.get("label") {
            events.push(json!({
                "kind":"label_changed",
                "from": prior.get("label").cloned().unwrap_or(Value::Null),
                "to": current.get("label").cloned().unwrap_or(Value::Null),
            }));
        }
    } else {
        events.push(
            json!({"kind":"baseline","state":current.get("state").cloned().unwrap_or(Value::Null)}),
        );
    }
    if truncated {
        events.push(json!({"kind":"observation_gap","reason":"snapshot_truncated_or_incomplete"}));
    }
    let total = events.len();
    let events: Vec<Value> = events.into_iter().take(limit).collect();
    let events_truncated = total > events.len();
    json!({
        "ok": true,
        "method": method,
        "fallback_allowed": false,
        "backend_kind": provider_kind_str(route_backend_kind(&route)),
        "backend_instance": get.get("backend_instance").cloned().unwrap_or(Value::Null),
        "target": get.get("target").cloned().unwrap_or(Value::Null),
        "terminal_ref": get.get("terminal_ref").cloned().unwrap_or(Value::Null),
        "object_generation": current.get("object_generation").cloned().unwrap_or(Value::Null),
        "events": events,
        "event_count": events.len(),
        "events_truncated": events_truncated,
        "next_cursor": next_cursor,
        "observation_gap": truncated || events_truncated,
        "truncated": truncated,
    })
}

// ---------------------------------------------------------------------------
// terminal.read
// ---------------------------------------------------------------------------

fn handle_read(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    access: TerminalReadAccess<'_>,
    params: &Value,
    deadline: Instant,
) -> Value {
    handle_read_with_tmux_override(
        terminals,
        core_config,
        tui_config,
        access,
        params,
        deadline,
        None,
    )
}

fn handle_read_with_tmux_override(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    access: TerminalReadAccess<'_>,
    params: &Value,
    deadline: Instant,
    tmux_bin_override: Option<&std::path::Path>,
) -> Value {
    let method = TERMINAL_READ_METHOD;
    let object = match validate_params_object(
        params,
        &[
            "machine",
            "backend_instance",
            "target",
            "terminal_ref",
            "expected_generation",
            "source",
            "lines",
            "max_bytes",
        ],
    ) {
        Ok(obj) => obj,
        Err(err) => return err.into_json(method),
    };
    if let Err(err) = reject_cross_machine(object) {
        return err.into_json(method);
    }
    let source = match optional_read_source(object) {
        Ok(source) => source,
        Err(err) => return err.into_json(method),
    };
    let lines =
        match optional_usize_in_range(object, "lines", 1, READ_MAX_LINES, READ_DEFAULT_LINES) {
            Ok(lines) => lines,
            Err(err) => return err.into_json(method),
        };
    let max_bytes = match optional_usize_in_range(
        object,
        "max_bytes",
        1,
        READ_MAX_BYTES,
        READ_DEFAULT_MAX_BYTES,
    ) {
        Ok(max_bytes) => max_bytes,
        Err(err) => return err.into_json(method),
    };

    let route = match discriminate_single_route(terminals, core_config, tui_config, object) {
        Ok(route) => route,
        Err(err) => return err.into_json(method),
    };

    match route {
        SingleRoute::Core => {
            core_terminal::handle_read(core_config, object, source, lines, max_bytes, deadline)
        }
        SingleRoute::Tui => {
            tui_terminal::handle_read(tui_config, object, source, lines, max_bytes, deadline)
        }
        SingleRoute::Pty => pty_read(object, source, lines, max_bytes, access),
        SingleRoute::Tmux => {
            let tmux_bin = match tmux_bin_override {
                Some(path) => path.to_path_buf(),
                None => match resolve_tmux_binary() {
                    Ok(bin) => bin,
                    Err(err) => return err.into_json(method),
                },
            };
            let (probe, pane) = match resolve_single_pane(terminals, &tmux_bin, object, deadline) {
                Ok(resolved) => resolved,
                Err(err) => return err.into_json(method),
            };
            if !access.allows_object(&probe.alias, &pane.pane_id) {
                return remote_object_not_allowed_json(method, &probe.alias, &pane.pane_id);
            }
            let snapshot = match capture_pane_snapshot(
                &tmux_bin, &probe, &pane, source, lines, max_bytes, deadline,
            ) {
                Ok(snapshot) => snapshot,
                Err(err) => return err.into_json(method),
            };
            json!({
                "ok": true,
                "runtime": "tmux",
                "fallback_allowed": false,
                "backend_instance": probe.alias,
                "endpoint_identity": probe.endpoint_identity,
                "endpoint_generation": probe.endpoint_generation,
                "pane_id": pane.pane_id,
                "target": format!("tmux:{}", pane.pane_id),
                "terminal_ref": pane.terminal_ref(&probe),
                "identity": {
                    "backend_kind": "tmux",
                    "backend_instance": probe.alias,
                    "endpoint_identity": probe.endpoint_identity,
                    "endpoint_generation": probe.endpoint_generation,
                    "object_id": pane.pane_id,
                    "object_generation": pane.object_generation(&probe.endpoint_generation),
                },
                "requested_source": snapshot.requested_source.as_str(),
                "captured_source": snapshot.captured_source,
                "status": snapshot.status,
                "complete": snapshot.complete,
                "truncated": snapshot.truncated,
                "metadata_drifted": snapshot.metadata_drifted,
                "degraded": snapshot.degraded,
                "degraded_reason": snapshot.degraded_reason,
                "alternate_screen": snapshot.alternate_screen,
                "lines_requested": lines,
                "lines_returned": snapshot.lines_returned,
                "max_bytes": max_bytes,
                "bytes_returned": snapshot.bytes_returned,
                "history_size": snapshot.history_size,
                "history_limit": snapshot.history_limit,
                "omitted_history_lines": snapshot.omitted_history_lines,
                "snapshot_id": snapshot.snapshot_id,
                "plain_text": true,
                "text": snapshot.text,
            })
        }
        SingleRoute::Rex(alias) => {
            let (resolved_alias, endpoint, rex_params) =
                match resolve_rex_single_endpoint(method, terminals, object, &alias) {
                    Ok(resolved) => resolved,
                    Err(err_json) => return err_json,
                };
            let budget = remaining_budget(deadline);
            if budget.is_zero() {
                let mut response = rex_error_json(
                    method,
                    &rex_terminal::RexError::new(
                        "deadline_exceeded",
                        "overall terminal.read deadline exceeded before contacting the rex endpoint",
                    )
                    .retryable(),
                );
                response["incomplete"] = json!(true);
                response["deadline_exceeded"] = json!(true);
                return response;
            }
            run_rex_single(
                method,
                endpoint,
                "read",
                rex_params,
                budget,
                access.explicit_objects_for(&resolved_alias).cloned(),
            )
        }
    }
}

/// Resolves the registered socket path, validated `terminal_ref` identity, and
/// `backend_instance`-injected param payload for a Rex single-target call in one pass.
fn resolve_rex_single_endpoint(
    method: &str,
    terminals: &TerminalsConfig,
    object: &Map<String, Value>,
    alias_hint: &str,
) -> Result<(String, RexEndpoint, Value), Value> {
    let explicit = object
        .get("backend_instance")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let parsed_ref = object
        .get("terminal_ref")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(rex_terminal::parse_terminal_ref)
        .transpose()
        .map_err(|err| rex_error_json(method, &err))?;
    let alias = match (explicit, parsed_ref.as_ref()) {
        (Some(ea), Some(pr)) if ea != pr.backend_instance => {
            return Err(rex_error_json(
                method,
                &rex_terminal::RexError::new(
                    "invalid_params",
                    "backend_instance conflicts with terminal_ref endpoint",
                ),
            ));
        }
        (Some(ea), _) => ea.to_owned(),
        (None, Some(pr)) => pr.backend_instance.clone(),
        (None, None) if !alias_hint.is_empty() => alias_hint.to_owned(),
        (None, None) => {
            return Err(TmuxError::new(
                "ambiguous_endpoint",
                "multiple rex endpoints are registered; specify 'backend_instance' or pass 'terminal_ref'",
            )
            .into_json(method));
        }
    };
    let socket = terminals.rex.get(&alias).ok_or_else(|| {
        TmuxError::new(
            "endpoint_not_registered",
            format!("rex endpoint '{alias}' is not registered in config.terminals.rex"),
        )
        .into_json(method)
    })?;
    if let Some(pr) = parsed_ref.as_ref()
        && pr.endpoint_identity != rex_terminal::hashed_endpoint_identity(socket)
    {
        return Err(rex_error_json(
            method,
            &rex_terminal::RexError::new(
                "stale_target",
                "terminal_ref endpoint_identity no longer matches registered endpoint",
            ),
        ));
    }
    let endpoint = rex_endpoint_for(&alias, socket).map_err(|err| err.into_json(method))?;
    let mut clone = object.clone();
    clone.remove("machine");
    clone.insert("backend_instance".to_owned(), json!(alias));
    Ok((alias, endpoint, Value::Object(clone)))
}

// ---------------------------------------------------------------------------
// terminal.search
// ---------------------------------------------------------------------------

fn handle_search(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    access: TerminalReadAccess<'_>,
    params: &Value,
    deadline: Instant,
) -> Value {
    handle_search_with_tmux_override(
        terminals,
        core_config,
        tui_config,
        access,
        params,
        deadline,
        None,
    )
}

fn handle_search_with_tmux_override(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    access: TerminalReadAccess<'_>,
    params: &Value,
    deadline: Instant,
    tmux_bin_override: Option<&std::path::Path>,
) -> Value {
    let method = TERMINAL_SEARCH_METHOD;
    let object = match validate_params_object(
        params,
        &[
            "machine",
            "backend_instance",
            "target",
            "terminal_ref",
            "expected_generation",
            "query",
            "case_sensitive",
            "source",
            "lines",
            "max_bytes",
            "max_matches",
            "max_panes",
        ],
    ) {
        Ok(obj) => obj,
        Err(err) => return err.into_json(method),
    };
    if let Err(err) = reject_cross_machine(object) {
        return err.into_json(method);
    }
    let query = match required_search_query(object) {
        Ok(query) => query,
        Err(err) => return err.into_json(method),
    };
    let case_sensitive = match optional_bool(object, "case_sensitive", true) {
        Ok(value) => value,
        Err(err) => return err.into_json(method),
    };
    let source = match optional_read_source(object) {
        Ok(source) => source,
        Err(err) => return err.into_json(method),
    };
    let lines =
        match optional_usize_in_range(object, "lines", 1, READ_MAX_LINES, READ_DEFAULT_LINES) {
            Ok(lines) => lines,
            Err(err) => return err.into_json(method),
        };
    let max_bytes = match optional_usize_in_range(
        object,
        "max_bytes",
        1,
        READ_MAX_BYTES,
        READ_DEFAULT_MAX_BYTES,
    ) {
        Ok(max_bytes) => max_bytes,
        Err(err) => return err.into_json(method),
    };
    let max_matches = match optional_usize_in_range(
        object,
        "max_matches",
        1,
        SEARCH_MAX_MATCHES,
        SEARCH_DEFAULT_MAX_MATCHES,
    ) {
        Ok(limit) => limit,
        Err(err) => return err.into_json(method),
    };
    let max_panes = match optional_usize_in_range(
        object,
        "max_panes",
        1,
        SEARCH_MAX_PANES,
        SEARCH_DEFAULT_MAX_PANES,
    ) {
        Ok(limit) => limit,
        Err(err) => return err.into_json(method),
    };

    let has_single_target = object
        .get("target")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty())
        || object
            .get("terminal_ref")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty());

    if has_single_target {
        return handle_search_single(
            terminals,
            core_config,
            tui_config,
            access,
            object,
            &query,
            case_sensitive,
            source,
            lines,
            max_bytes,
            max_matches,
            deadline,
            tmux_bin_override,
        );
    }
    if object
        .get("backend_instance")
        .and_then(Value::as_str)
        .is_some_and(|alias| alias.trim() == pty_terminal::ALIAS)
    {
        return router_error_json(
            method,
            "invalid_params",
            "PTY search requires a target or terminal_ref",
        );
    }

    if object
        .get("expected_generation")
        .is_some_and(|v| !v.is_null())
    {
        return TmuxError::new(
            "invalid_params",
            "expected_generation requires a single target or terminal_ref",
        )
        .into_json(method);
    }

    handle_search_aggregate(
        terminals,
        core_config,
        tui_config,
        access,
        object,
        &query,
        case_sensitive,
        source,
        lines,
        max_bytes,
        max_matches,
        max_panes,
        deadline,
        tmux_bin_override,
    )
}

#[allow(clippy::too_many_arguments)]
fn handle_search_single(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    access: TerminalReadAccess<'_>,
    object: &Map<String, Value>,
    query: &str,
    case_sensitive: bool,
    source: tmux_terminal::ReadSource,
    lines: usize,
    max_bytes: usize,
    max_matches: usize,
    deadline: Instant,
    tmux_bin_override: Option<&std::path::Path>,
) -> Value {
    let method = TERMINAL_SEARCH_METHOD;
    let route = match discriminate_single_route(terminals, core_config, tui_config, object) {
        Ok(route) => route,
        Err(err) => return err.into_json(method),
    };

    match route {
        SingleRoute::Core => core_terminal::handle_search_single(
            core_config,
            object,
            query,
            case_sensitive,
            source,
            lines,
            max_bytes,
            max_matches,
            deadline,
        ),
        SingleRoute::Tui => tui_terminal::handle_search_single(
            tui_config,
            object,
            query,
            case_sensitive,
            source,
            lines,
            max_bytes,
            max_matches,
            deadline,
        ),
        SingleRoute::Pty => {
            let snapshot = pty_read(object, source, lines, max_bytes, access);
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            return pty_terminal::search(snapshot, query, case_sensitive, max_matches);
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            snapshot
        }
        SingleRoute::Tmux => {
            let tmux_bin = match tmux_bin_override {
                Some(path) => path.to_path_buf(),
                None => match resolve_tmux_binary() {
                    Ok(bin) => bin,
                    Err(err) => return err.into_json(method),
                },
            };
            let (probe, pane) = match resolve_single_pane(terminals, &tmux_bin, object, deadline) {
                Ok(resolved) => resolved,
                Err(err) => return err.into_json(method),
            };
            if !access.allows_object(&probe.alias, &pane.pane_id) {
                return remote_object_not_allowed_json(method, &probe.alias, &pane.pane_id);
            }
            let mut errors: Vec<Value> = Vec::new();
            let mut deadline_exceeded = false;
            let mut matches: Vec<Value> = Vec::new();
            let mut truncated_panes = 0usize;
            let searched_panes;
            match capture_pane_snapshot(
                &tmux_bin, &probe, &pane, source, lines, max_bytes, deadline,
            ) {
                Ok(snapshot) => {
                    searched_panes = 1usize;
                    if !snapshot.complete {
                        truncated_panes += 1;
                    }
                    for hit in search_literal_lines(&snapshot.text, query, case_sensitive) {
                        if matches.len() >= max_matches {
                            break;
                        }
                        matches.push(json!({
                            "backend_instance": probe.alias,
                            "endpoint_identity": probe.endpoint_identity,
                            "endpoint_generation": probe.endpoint_generation,
                            "pane_id": pane.pane_id,
                            "target": format!("tmux:{}", pane.pane_id),
                            "terminal_ref": pane.terminal_ref(&probe),
                            "line_number": hit.line_number,
                            "column": hit.column,
                            "line": truncate_utf8_prefix(&hit.line, SEARCH_LINE_EXCERPT_MAX_BYTES),
                            "snapshot_id": snapshot.snapshot_id,
                            "snapshot_status": snapshot.status,
                            "snapshot_complete": snapshot.complete,
                            "snapshot_truncated": snapshot.truncated,
                        }));
                    }
                }
                Err(err) => {
                    searched_panes = 0usize;
                    if err.code == "deadline_exceeded" {
                        deadline_exceeded = true;
                    }
                    errors.push(json!({
                        "backend_instance": probe.alias,
                        "endpoint_identity": probe.endpoint_identity,
                        "pane_id": pane.pane_id,
                        "code": err.code,
                        "retryable": err.retryable,
                        "message": err.message,
                    }));
                }
            }
            let matches_truncated = matches.len() >= max_matches;
            let incomplete =
                deadline_exceeded || matches_truncated || truncated_panes > 0 || !errors.is_empty();
            json!({
                "ok": true,
                "runtime": "tmux",
                "fallback_allowed": false,
                "backend_instance": probe.alias,
                "endpoint_identity": probe.endpoint_identity,
                "endpoint_generation": probe.endpoint_generation,
                "object_generation": pane.object_generation(&probe.endpoint_generation),
                "query": query,
                "case_sensitive": case_sensitive,
                "requested_source": source.as_str(),
                "matches": matches,
                "match_count": matches.len(),
                "matches_truncated": matches_truncated,
                "searched_panes": searched_panes,
                "panes_truncated": false,
                "truncated_panes": truncated_panes,
                "incomplete": incomplete,
                "deadline_exceeded": deadline_exceeded,
                "errors": errors,
                "search_scope_note": "literal match over bounded pane snapshots only; no matches indicates absence within the captured range",
            })
        }
        SingleRoute::Rex(alias) => {
            let (resolved_alias, endpoint, rex_params) =
                match resolve_rex_single_endpoint(method, terminals, object, &alias) {
                    Ok(resolved) => resolved,
                    Err(err_json) => return err_json,
                };
            let budget = remaining_budget(deadline);
            if budget.is_zero() {
                let mut response = rex_error_json(
                    method,
                    &rex_terminal::RexError::new(
                        "deadline_exceeded",
                        "overall terminal.search deadline exceeded before contacting the rex endpoint",
                    )
                    .retryable(),
                );
                response["incomplete"] = json!(true);
                response["deadline_exceeded"] = json!(true);
                return response;
            }
            run_rex_single(
                method,
                endpoint,
                "search",
                rex_params,
                budget,
                access.explicit_objects_for(&resolved_alias).cloned(),
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_search_aggregate(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    access: TerminalReadAccess<'_>,
    object: &Map<String, Value>,
    query: &str,
    case_sensitive: bool,
    source: tmux_terminal::ReadSource,
    lines: usize,
    max_bytes: usize,
    max_matches: usize,
    max_panes: usize,
    deadline: Instant,
    tmux_bin_override: Option<&std::path::Path>,
) -> Value {
    handle_search_aggregate_with_builtins_and_options(
        terminals,
        core_config,
        tui_config,
        access,
        object,
        query,
        case_sensitive,
        source,
        lines,
        max_bytes,
        max_matches,
        max_panes,
        deadline,
        resolve_tmux_binary,
        tmux_bin_override,
    )
}

#[cfg(test)]
#[cfg_attr(not(unix), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
fn handle_search_aggregate_with_resolver(
    terminals: &TerminalsConfig,
    object: &Map<String, Value>,
    query: &str,
    case_sensitive: bool,
    source: tmux_terminal::ReadSource,
    lines: usize,
    max_bytes: usize,
    max_matches: usize,
    max_panes: usize,
    deadline: Instant,
    tmux_bin_resolver: fn() -> Result<std::path::PathBuf, TmuxError>,
) -> Value {
    handle_search_aggregate_with_builtins_and_options(
        terminals,
        &CoreEndpointConfig::Disabled,
        &TuiEndpointConfig::Disabled,
        TerminalReadAccess::LoopbackUnrestricted,
        object,
        query,
        case_sensitive,
        source,
        lines,
        max_bytes,
        max_matches,
        max_panes,
        deadline,
        tmux_bin_resolver,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn handle_search_aggregate_with_builtins_and_options(
    terminals: &TerminalsConfig,
    core_config: &CoreEndpointConfig,
    tui_config: &TuiEndpointConfig,
    access: TerminalReadAccess<'_>,
    object: &Map<String, Value>,
    query: &str,
    case_sensitive: bool,
    source: tmux_terminal::ReadSource,
    lines: usize,
    max_bytes: usize,
    max_matches: usize,
    max_panes: usize,
    deadline: Instant,
    tmux_bin_resolver: fn() -> Result<std::path::PathBuf, TmuxError>,
    tmux_bin_override: Option<&std::path::Path>,
) -> Value {
    let method = TERMINAL_SEARCH_METHOD;
    let runtime = runtime_tag(terminals);
    let backend_instance = match optional_endpoint_alias(object, "backend_instance") {
        Ok(alias) => alias,
        Err(err) => return err.into_json(method),
    };
    // G6: bare `search` never includes built-in Core or TUI; only an explicit
    // `backend_instance: "core" | "tui"` (or single-target selector) reads
    // built-in bodies.
    let selected_endpoints = match select_endpoints(
        terminals,
        core_config,
        tui_config,
        backend_instance.as_deref(),
        false,
    ) {
        Ok(endpoints) => endpoints,
        Err(err) => return err.into_json(method),
    };

    if matches!(selected_endpoints.as_slice(), [SelectedEndpoint::Core]) {
        return core_terminal::handle_search_endpoint(
            core_config,
            query,
            case_sensitive,
            source,
            lines,
            max_bytes,
            max_matches,
            max_panes,
            deadline,
            access.explicit_objects_for(CORE_BUILTIN_ALIAS),
        );
    }

    if matches!(selected_endpoints.as_slice(), [SelectedEndpoint::Tui]) {
        return tui_terminal::handle_search_endpoint(
            tui_config,
            query,
            case_sensitive,
            source,
            lines,
            max_bytes,
            max_matches,
            max_panes,
            deadline,
            access.explicit_objects_for(TUI_BUILTIN_ALIAS),
        );
    }

    let any_visible_builtin = (core_config.is_enabled()
        && access.allows_endpoint(CORE_BUILTIN_ALIAS))
        || (tui_config.is_enabled() && access.allows_endpoint(TUI_BUILTIN_ALIAS));
    if selected_endpoints.is_empty() && backend_instance.is_none() && any_visible_builtin {
        return json!({
            "ok": true,
            "runtime": "terminal",
            "fallback_allowed": false,
            "query": query,
            "case_sensitive": case_sensitive,
            "requested_source": source.as_str(),
            "matches": [],
            "match_count": 0,
            "matches_truncated": false,
            "searched_panes": 0,
            "panes_truncated": false,
            "truncated_panes": 0,
            "incomplete": false,
            "deadline_exceeded": false,
            "errors": [],
            "search_scope_note": "no registered tmux/rex endpoints; built-in endpoints (such as 'core' and 'tui') are excluded from bare search — call herdr_mcp.terminal.list first and pass backend_instance, target, or terminal_ref to search a specific endpoint",
        });
    }

    let tmux_bin_needed = selected_endpoints
        .iter()
        .any(|ep| matches!(ep, SelectedEndpoint::Tmux(_, _)));
    let rex_selected = selected_endpoints
        .iter()
        .any(|ep| matches!(ep, SelectedEndpoint::Rex(_, _)));
    let tmux_bin = if tmux_bin_needed {
        let resolved_bin = match tmux_bin_override {
            Some(path) => Ok(path.to_path_buf()),
            None => tmux_bin_resolver(),
        };
        match resolved_bin {
            Ok(bin) => Some(Ok(bin)),
            Err(err) => {
                if rex_selected {
                    Some(Err(err))
                } else {
                    return err.into_json(method);
                }
            }
        }
    } else {
        None
    };

    let mut targets: Vec<(EndpointProbe, TmuxPane)> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();
    let mut panes_truncated = false;
    let mut deadline_exceeded = false;

    struct RexSearchJob {
        alias: String,
        socket_path: String,
    }
    let mut rex_jobs: Vec<RexSearchJob> = Vec::new();

    for endpoint in &selected_endpoints {
        match endpoint {
            SelectedEndpoint::Tmux(alias, socket_path) => {
                if panes_truncated || targets.len() >= max_panes {
                    // The pane budget is already filled by earlier endpoints:
                    // skip probing further tmux servers, but keep iterating so
                    // every selected rex endpoint is still collected below and
                    // honestly reported as unsearched. The skipped tmux endpoint
                    // itself is recorded too — symmetric with the rex path.
                    panes_truncated = true;
                    let (code, retryable, message) = if deadline_exceeded {
                        (
                            "deadline_exceeded",
                            true,
                            "overall terminal.search deadline exceeded before listing this endpoint",
                        )
                    } else {
                        (
                            "pane_budget_exhausted",
                            false,
                            "pane budget exhausted before this endpoint was listed; raise max_panes or narrow backend_instance",
                        )
                    };
                    errors.push(json!({
                        "backend_instance": alias,
                        "endpoint_identity": endpoint_identity_for_socket(socket_path),
                        "code": code,
                        "retryable": retryable,
                        "message": message,
                    }));
                    continue;
                }
                if Instant::now() >= deadline {
                    deadline_exceeded = true;
                    errors.push(json!({
                        "backend_instance": alias,
                        "endpoint_identity": endpoint_identity_for_socket(socket_path),
                        "code": "deadline_exceeded",
                        "message": "overall terminal.search deadline exceeded before listing endpoint",
                    }));
                    panes_truncated = true;
                    continue;
                }
                let tmux_bin = match tmux_bin
                    .as_ref()
                    .expect("tmux resolution recorded when needed")
                {
                    Ok(bin) => bin,
                    Err(err) => {
                        errors.push(json!({
                            "backend_instance": alias,
                            "endpoint_identity": endpoint_identity_for_socket(socket_path),
                            "code": err.code,
                            "retryable": err.retryable,
                            "message": err.message,
                        }));
                        continue;
                    }
                };
                match probe_and_list_endpoint(tmux_bin, alias, socket_path, deadline) {
                    Ok((probe, panes)) => {
                        for pane in panes {
                            if !access.allows_object(alias, &pane.pane_id) {
                                continue;
                            }
                            if targets.len() >= max_panes {
                                panes_truncated = true;
                                break;
                            }
                            targets.push((probe.clone(), pane));
                        }
                    }
                    Err(err) => {
                        if err.code == "deadline_exceeded" {
                            deadline_exceeded = true;
                        }
                        errors.push(json!({
                            "backend_instance": alias,
                            "endpoint_identity": endpoint_identity_for_socket(socket_path),
                            "code": err.code,
                            "retryable": err.retryable,
                            "message": err.message,
                        }));
                    }
                }
            }
            SelectedEndpoint::Rex(alias, socket_path) => {
                rex_jobs.push(RexSearchJob {
                    alias: (*alias).to_owned(),
                    socket_path: (*socket_path).to_owned(),
                });
            }
            SelectedEndpoint::Core | SelectedEndpoint::Tui | SelectedEndpoint::Pty => {
                unreachable!("builtin-only search handled above; bare search excludes builtins")
            }
        }
    }

    // Capture tmux pane snapshots first (synchronous, inline).
    let mut matches: Vec<Value> = Vec::new();
    let mut matches_truncated = false;
    let mut searched_panes = 0usize;
    let mut truncated_panes = 0usize;
    let mut seen_pane_keys: BTreeSet<(String, String)> = BTreeSet::new();

    #[cfg(unix)]
    let mut tmux_consumed_panes = 0usize;
    for (probe, pane) in targets {
        // Extra guard: never search the same real (endpoint_identity, %pane_id) twice.
        if !seen_pane_keys.insert((probe.endpoint_identity.clone(), pane.pane_id.clone())) {
            continue;
        }
        if Instant::now() >= deadline {
            deadline_exceeded = true;
            errors.push(json!({
                "backend_instance": probe.alias,
                "endpoint_identity": probe.endpoint_identity,
                "pane_id": pane.pane_id,
                "code": "deadline_exceeded",
                "message": "overall terminal.search deadline exceeded before capturing remaining panes",
            }));
            panes_truncated = true;
            break;
        }
        searched_panes += 1;
        #[cfg(unix)]
        {
            tmux_consumed_panes += 1;
        }
        let tmux_bin = match tmux_bin
            .as_ref()
            .expect("tmux resolution recorded when needed")
        {
            Ok(bin) => bin,
            Err(_) => unreachable!("no tmux targets are collected when the binary is missing"),
        };
        match capture_pane_snapshot(tmux_bin, &probe, &pane, source, lines, max_bytes, deadline) {
            Ok(snapshot) => {
                if !snapshot.complete {
                    truncated_panes += 1;
                }
                let pane_matches = search_literal_lines(&snapshot.text, query, case_sensitive);
                for hit in pane_matches {
                    if matches.len() >= max_matches {
                        matches_truncated = true;
                        break;
                    }
                    matches.push(json!({
                        "backend_instance": probe.alias,
                        "endpoint_identity": probe.endpoint_identity,
                        "endpoint_generation": probe.endpoint_generation,
                        "pane_id": pane.pane_id,
                        "target": format!("tmux:{}", pane.pane_id),
                        "terminal_ref": pane.terminal_ref(&probe),
                        "line_number": hit.line_number,
                        "column": hit.column,
                        "line": truncate_utf8_prefix(&hit.line, SEARCH_LINE_EXCERPT_MAX_BYTES),
                        "snapshot_id": snapshot.snapshot_id,
                        "snapshot_status": snapshot.status,
                        "snapshot_complete": snapshot.complete,
                        "snapshot_truncated": snapshot.truncated,
                    }));
                }
                if matches_truncated {
                    break;
                }
            }
            Err(err) => {
                if err.code == "deadline_exceeded" {
                    deadline_exceeded = true;
                }
                errors.push(json!({
                    "backend_instance": probe.alias,
                    "endpoint_identity": probe.endpoint_identity,
                    "pane_id": pane.pane_id,
                    "code": err.code,
                    "retryable": err.retryable,
                    "message": err.message,
                }));
            }
        }
    }

    // Rex fan-out: endpoint-wide aggregate searches, one runtime thread per
    // endpoint. The pane budget is global across every backend: after the
    // tmux capture phase consumed its share, the remaining budget is
    // pre-allocated across rex endpoints (endpoints within one parallel
    // chunk cannot coordinate). An endpoint whose allocation is zero is
    // reported unsearched instead of silently exceeding the caller's cap.
    #[cfg(unix)]
    {
        let rex_endpoint_count = rex_jobs.len();
        let unsearched_budget_message = "pane budget exhausted before this endpoint was queried; raise max_panes or narrow backend_instance";
        if rex_endpoint_count > 0 && matches_truncated {
            // The tmux capture phase already hit max_matches: no rex endpoint
            // is queried at all. They must not vanish from the answer — every
            // one is reported, and because coverage is observably partial the
            // truncation flags reflect it.
            panes_truncated = true;
            let remaining_budget_panes = max_panes.saturating_sub(tmux_consumed_panes);
            for job in &rex_jobs {
                let (code, message) = if remaining_budget_panes == 0 {
                    (
                        "pane_budget_exhausted",
                        unsearched_budget_message.to_owned(),
                    )
                } else {
                    (
                        "match_budget_exhausted",
                        "match budget (max_matches) exhausted during the tmux capture phase before this endpoint was queried".to_owned(),
                    )
                };
                errors.push(json!({
                    "backend_instance": job.alias,
                    "endpoint_identity": rex_terminal::hashed_endpoint_identity(&job.socket_path),
                    "code": code,
                    "retryable": false,
                    "message": message,
                }));
            }
        }
        if rex_endpoint_count > 0 && !matches_truncated {
            let mut remaining_budget_panes = max_panes.saturating_sub(tmux_consumed_panes);
            if remaining_budget_panes == 0 {
                panes_truncated = true;
                for job in &rex_jobs {
                    errors.push(json!({
                        "backend_instance": job.alias,
                        "endpoint_identity": rex_terminal::hashed_endpoint_identity(&job.socket_path),
                        "code": "pane_budget_exhausted",
                        "retryable": false,
                        "message": unsearched_budget_message,
                    }));
                }
            } else {
                // Pre-allocate per endpoint: the first `remaining` endpoints
                // (in deterministic registry order) receive an even share,
                // the rest are reported unsearched.
                let funded = rex_endpoint_count.min(remaining_budget_panes);
                let mut allocations: Vec<usize> = Vec::with_capacity(rex_endpoint_count);
                for index in 0..rex_endpoint_count {
                    if index >= funded {
                        allocations.push(0);
                        continue;
                    }
                    let endpoints_left = funded - index;
                    let share = remaining_budget_panes / endpoints_left;
                    allocations.push(share);
                    remaining_budget_panes = remaining_budget_panes.saturating_sub(share);
                }
                let jobs: Vec<RexFanoutJob> = rex_jobs
                    .iter()
                    .zip(allocations.iter())
                    .map(|(job, allocation)| {
                        let allowed_objects = access.explicit_objects_for(&job.alias).cloned();
                        if *allocation == 0 {
                            RexFanoutJob {
                                alias: job.alias.clone(),
                                socket_path: job.socket_path.clone(),
                                params_override: None,
                                allowed_objects,
                            }
                        } else {
                            let mut per_endpoint = object.clone();
                            per_endpoint.remove("machine");
                            per_endpoint.insert(
                                "max_panes".to_owned(),
                                Value::Number((*allocation as u64).into()),
                            );
                            RexFanoutJob {
                                alias: job.alias.clone(),
                                socket_path: job.socket_path.clone(),
                                params_override: Some(Value::Object(per_endpoint)),
                                allowed_objects,
                            }
                        }
                    })
                    .collect();
                for (job, allocation) in rex_jobs.iter().zip(allocations.iter()) {
                    if *allocation == 0 {
                        panes_truncated = true;
                        errors.push(json!({
                            "backend_instance": job.alias,
                            "endpoint_identity": rex_terminal::hashed_endpoint_identity(&job.socket_path),
                            "code": "pane_budget_exhausted",
                            "retryable": false,
                            "message": unsearched_budget_message,
                        }));
                    }
                }
                let funded_jobs: Vec<RexFanoutJob> = jobs
                    .into_iter()
                    .filter(|job| job.params_override.is_some())
                    .collect();
                let base_params = {
                    let mut base = object.clone();
                    base.remove("machine");
                    Value::Object(base)
                };
                for chunk in funded_jobs
                    .chunks(REX_FANOUT_MAX_THREADS)
                    .map(|c| c.to_vec())
                {
                    if Instant::now() >= deadline {
                        deadline_exceeded = true;
                        for job in &chunk {
                            errors.push(json!({
                                "backend_instance": job.alias,
                                "endpoint_identity": rex_terminal::hashed_endpoint_identity(&job.socket_path),
                                "code": "deadline_exceeded",
                                "message": "overall terminal.search deadline exceeded before querying this endpoint",
                            }));
                        }
                        continue;
                    }
                    let handles = spawn_rex_jobs(&chunk, "search", &base_params, deadline);
                    for (alias, outcome) in join_rex_jobs(&chunk, handles, deadline) {
                        let socket_path = chunk
                            .iter()
                            .find(|job| job.alias == alias)
                            .map(|job| job.socket_path.clone())
                            .unwrap_or_default();
                        match outcome {
                            Ok(value) => {
                                searched_panes +=
                                    value["searched_panes"].as_u64().unwrap_or(0) as usize;
                                truncated_panes +=
                                    value["truncated_panes"].as_u64().unwrap_or(0) as usize;
                                if value["panes_truncated"].as_bool().unwrap_or(false) {
                                    panes_truncated = true;
                                }
                                if value["matches_truncated"].as_bool().unwrap_or(false) {
                                    matches_truncated = true;
                                }
                                if let Some(rex_matches) = value["matches"].as_array() {
                                    for entry in rex_matches {
                                        if matches.len() >= max_matches {
                                            matches_truncated = true;
                                            break;
                                        }
                                        matches.push(entry.clone());
                                    }
                                }
                            }
                            Err(RexOutcome::Adapter(err)) => {
                                if err.kind == "deadline_exceeded" {
                                    deadline_exceeded = true;
                                }
                                errors.push(json!({
                                    "backend_instance": alias,
                                    "endpoint_identity": rex_terminal::hashed_endpoint_identity(&socket_path),
                                    "code": err.kind,
                                    "retryable": err.retryable,
                                    "message": err.message,
                                }));
                            }
                            Err(RexOutcome::Stuck) => {
                                deadline_exceeded = true;
                                errors.push(json!({
                                    "backend_instance": alias,
                                    "endpoint_identity": rex_terminal::hashed_endpoint_identity(&socket_path),
                                    "code": "deadline_exceeded",
                                    "retryable": true,
                                    "message": "rex endpoint search did not finish within its deadline budget",
                                }));
                            }
                        }
                    }
                }
            }
        }
    }
    #[cfg(not(unix))]
    for job in &rex_jobs {
        errors.push(json!({
            "backend_instance": job.alias,
            "endpoint_identity": rex_terminal::hashed_endpoint_identity(&job.socket_path),
            "code": "rex_unsupported_platform",
            "retryable": false,
            "message": "local rex Unix sockets are only supported on Unix platforms",
        }));
    }

    // Explicit single-endpoint aggregate failure fails closed at the top level.
    if backend_instance.is_some() && matches.is_empty() && !errors.is_empty() && searched_panes == 0
    {
        let first = &errors[0];
        let first_code = first["code"].as_str().unwrap_or_default();
        let mut response = json!({
            "ok": false,
            "code": first["code"],
            "method": method,
            "runtime": runtime,
            "fallback_allowed": false,
            "delivery_state": "not_delivered",
            "retryable": first["retryable"],
            "message": first["message"],
            "errors": errors,
        });
        apply_timeout_flags(&mut response, first_code, deadline_exceeded);
        return response;
    }

    let incomplete = deadline_exceeded
        || panes_truncated
        || matches_truncated
        || truncated_panes > 0
        || !errors.is_empty();

    json!({
        "ok": true,
        "runtime": runtime,
        "fallback_allowed": false,
        "query": query,
        "case_sensitive": case_sensitive,
        "requested_source": source.as_str(),
        "matches": matches,
        "match_count": matches.len(),
        "matches_truncated": matches_truncated,
        "searched_panes": searched_panes,
        "panes_truncated": panes_truncated,
        "truncated_panes": truncated_panes,
        "incomplete": incomplete,
        "deadline_exceeded": deadline_exceeded,
        "errors": errors,
        "search_scope_note": "literal match over bounded pane snapshots only; no matches indicates absence within the captured range",
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmux_terminal::TmuxError;

    #[test]
    #[cfg_attr(
        windows,
        ignore = "asserts Unix tmux deadline path; Windows returns tmux_unsupported_platform (follow-up: add Windows-specific expectation)"
    )]
    fn unregistered_and_cross_machine_requests_fail_closed_with_tmux_metadata() {
        let _env_guard = crate::test_env::lock();
        let empty = TerminalsConfig::default();

        // Empty registry lists nothing without error.
        let list_res = terminal_readonly_call_with_config(&empty, TERMINAL_LIST_METHOD, &json!({}));
        assert_eq!(list_res["ok"], json!(true));
        assert_eq!(list_res["runtime"], json!("tmux"));
        assert_eq!(list_res["fallback_allowed"], json!(false));
        assert_eq!(list_res["returned_count"], json!(0));
        assert_eq!(list_res["incomplete"], json!(false));

        // Expired overall deadline returns partial/incomplete without spawning tmux.
        let mut reg = TerminalsConfig::default();
        reg.tmux
            .insert("a".to_owned(), "/tmp/nonexistent-a.sock".to_owned());
        reg.tmux
            .insert("b".to_owned(), "/tmp/nonexistent-b.sock".to_owned());
        let expired_list = terminal_readonly_call_with_deadline(
            &reg,
            TERMINAL_LIST_METHOD,
            &json!({}),
            Instant::now() - Duration::from_secs(1),
        );
        assert_eq!(expired_list["ok"], json!(true));
        assert_eq!(expired_list["incomplete"], json!(true));
        assert_eq!(expired_list["deadline_exceeded"], json!(true));
        assert_eq!(expired_list["runtime"], json!("tmux"));
        assert_eq!(expired_list["fallback_allowed"], json!(false));

        // Explicit single-endpoint list failure on expired deadline also carries both flags.
        let expired_explicit_list = terminal_readonly_call_with_deadline(
            &reg,
            TERMINAL_LIST_METHOD,
            &json!({"backend_instance": "a"}),
            Instant::now() - Duration::from_secs(1),
        );
        assert_eq!(expired_explicit_list["ok"], json!(false));
        assert_eq!(expired_explicit_list["code"], json!("deadline_exceeded"));
        assert_eq!(expired_explicit_list["incomplete"], json!(true));
        assert_eq!(expired_explicit_list["deadline_exceeded"], json!(true));

        // TmuxError::into_json carries both flags for the overall deadline and
        // only `incomplete` for a per-command timeout.
        let read_timeout_json = TmuxError::retryable("deadline_exceeded", "budget expired")
            .into_json(TERMINAL_READ_METHOD);
        assert_eq!(read_timeout_json["incomplete"], json!(true));
        assert_eq!(read_timeout_json["deadline_exceeded"], json!(true));
        let search_timeout_json =
            TmuxError::retryable("tmux_timeout", "cli timed out").into_json(TERMINAL_SEARCH_METHOD);
        assert_eq!(search_timeout_json["incomplete"], json!(true));
        assert_eq!(search_timeout_json["deadline_exceeded"], json!(false));

        // Unregistered explicit endpoint fails closed.
        let unreg = terminal_readonly_call_with_config(
            &empty,
            TERMINAL_LIST_METHOD,
            &json!({"backend_instance": "ghost"}),
        );
        assert_eq!(unreg["ok"], json!(false));
        assert_eq!(unreg["code"], json!("endpoint_not_registered"));
        assert_eq!(unreg["runtime"], json!("tmux"));
        assert_eq!(unreg["fallback_allowed"], json!(false));

        // Cross-machine is rejected on all three methods.
        for method in [
            TERMINAL_LIST_METHOD,
            TERMINAL_READ_METHOD,
            TERMINAL_SEARCH_METHOD,
        ] {
            let res = terminal_readonly_call_with_config(
                &empty,
                method,
                &json!({"machine": "macbookair"}),
            );
            assert_eq!(res["ok"], json!(false), "{method}: {res}");
            assert_eq!(
                res["code"],
                json!("cross_machine_unsupported"),
                "{method}: {res}"
            );
            assert_eq!(res["runtime"], json!("tmux"));
            assert_eq!(res["fallback_allowed"], json!(false));
        }

        // Unknown raw socket parameter is rejected.
        let raw_sock = terminal_readonly_call_with_config(
            &empty,
            TERMINAL_LIST_METHOD,
            &json!({"socket_path": "/tmp/evil.sock"}),
        );
        assert_eq!(raw_sock["ok"], json!(false));
        assert_eq!(raw_sock["code"], json!("invalid_params"));
        assert_eq!(raw_sock["runtime"], json!("tmux"));
        assert_eq!(raw_sock["fallback_allowed"], json!(false));
    }

    #[cfg(unix)]
    mod live_tmux_tests {
        use super::*;
        use crate::child_process;
        use std::env;
        use std::fs;
        use std::path::{Path, PathBuf};
        use std::process::Command;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::thread;

        static TEST_SEQ: AtomicU64 = AtomicU64::new(0);
        const TEST_TMUX_CMD_TIMEOUT: Duration = Duration::from_secs(5);

        pub(super) struct TestTmuxServer {
            tmux_bin: PathBuf,
            dir: PathBuf,
            socket: PathBuf,
            // Last field: released after the server is torn down.
            _env_guard: Option<crate::test_env::TestEnvGuard>,
        }

        impl TestTmuxServer {
            pub(super) fn new(tmux_bin: &Path, tag: &str) -> Self {
                // Reads through this server open the default state store from
                // process env; hold the env lock for the server's lifetime.
                let env_guard = crate::test_env::lock_unless_owned();
                let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
                let base = if Path::new("/private/tmp").is_dir() {
                    PathBuf::from("/private/tmp")
                } else {
                    env::temp_dir()
                };
                let dir = base.join(format!("hm-tm-{}-{}-{}", std::process::id(), tag, seq));
                let _ = fs::remove_dir_all(&dir);
                fs::create_dir_all(&dir).unwrap();
                let socket = dir.join("s.sock");
                Self {
                    tmux_bin: tmux_bin.to_path_buf(),
                    dir,
                    socket,
                    _env_guard: env_guard,
                }
            }

            pub(super) fn socket_str(&self) -> String {
                self.socket.to_string_lossy().into_owned()
            }

            pub(super) fn socket(&self) -> &Path {
                &self.socket
            }

            /// The single tmux invocation shape used by every test here;
            /// `-f /dev/null` isolates test servers from user ~/.tmux.conf and hooks.
            fn command(&self, args: &[&str]) -> child_process::BoundedOutput {
                let mut cmd = Command::new(&self.tmux_bin);
                cmd.env_remove("TMUX").env_remove("TMUX_PANE");
                cmd.arg("-f")
                    .arg("/dev/null")
                    .arg("-S")
                    .arg(&self.socket)
                    .args(args);
                let out =
                    child_process::run_bounded_output(&mut cmd, TEST_TMUX_CMD_TIMEOUT, 64 * 1024)
                        .expect("spawn tmux test command")
                        .unwrap_or_else(|| {
                            panic!(
                                "tmux {:?} timed out after {}s",
                                args,
                                TEST_TMUX_CMD_TIMEOUT.as_secs()
                            )
                        });
                assert!(
                    out.status.success(),
                    "tmux {:?} failed: stdout={} stderr={}",
                    args,
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                out
            }

            pub(super) fn run(&self, args: &[&str]) {
                let _ = self.command(args);
                if matches!(args.first().copied(), Some("new-session")) {
                    crate::test_env::ensure_tmux_server_watchdog(&self.tmux_bin, &self.socket)
                        .expect("arm tmux server watchdog");
                }
            }

            /// Same invocation, but returns trimmed stdout for assertions.
            pub(super) fn stdout(&self, args: &[&str]) -> String {
                let out = self.command(args);
                String::from_utf8_lossy(&out.stdout).trim().to_owned()
            }

            fn kill_server(&self) -> Result<(), String> {
                if !self.socket.exists() {
                    return Ok(());
                }
                let mut cmd = Command::new(&self.tmux_bin);
                cmd.env_remove("TMUX").env_remove("TMUX_PANE");
                cmd.arg("-N").arg("-S").arg(&self.socket).arg("kill-server");
                let out =
                    child_process::run_bounded_output(&mut cmd, TEST_TMUX_CMD_TIMEOUT, 16 * 1024)
                        .map_err(|e| format!("spawn kill-server failed: {e}"))?
                        .ok_or_else(|| {
                            format!(
                                "tmux kill-server timed out after {}s",
                                TEST_TMUX_CMD_TIMEOUT.as_secs()
                            )
                        })?;
                if !out.status.success() {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let lower = stderr.to_ascii_lowercase();
                    if !lower.contains("no server running")
                        && !lower.contains("no such file or directory")
                    {
                        return Err(format!("tmux kill-server failed: {stderr}"));
                    }
                }
                // tmux does not always unlink the socket path on exit; verify the server
                // actually stopped accepting connections before removing the socket file.
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    match std::os::unix::net::UnixStream::connect(&self.socket) {
                        Err(err)
                            if matches!(
                                err.kind(),
                                std::io::ErrorKind::NotFound
                                    | std::io::ErrorKind::ConnectionRefused
                            ) =>
                        {
                            let _ = fs::remove_file(&self.socket);
                            return Ok(());
                        }
                        Ok(_) | Err(_) => {
                            if Instant::now() >= deadline {
                                return Err(format!(
                                    "tmux server on {} still accepting connections after kill-server wait",
                                    self.socket.display()
                                ));
                            }
                            thread::sleep(Duration::from_millis(25));
                        }
                    }
                }
            }
        }

        impl Drop for TestTmuxServer {
            fn drop(&mut self) {
                match self.kill_server() {
                    Ok(()) => {
                        let _ = fs::remove_dir_all(&self.dir);
                    }
                    Err(err) => {
                        eprintln!(
                            "TestTmuxServer cleanup warning ({}): {err}",
                            self.dir.display()
                        );
                    }
                }
            }
        }

        use crate::tmux_terminal::{TMUX_MIN_VERSION, parse_tmux_version};

        fn require_live_tmux() -> Option<PathBuf> {
            let Ok(bin) = resolve_tmux_binary() else {
                eprintln!("SKIPPED: tmux executable not available in this environment");
                return None;
            };
            let mut cmd = Command::new(&bin);
            cmd.arg("-V");
            let Ok(Some(out)) =
                child_process::run_bounded_output(&mut cmd, TEST_TMUX_CMD_TIMEOUT, 4096)
            else {
                eprintln!("SKIPPED: failed or timed out probing tmux -V");
                return None;
            };
            if !out.status.success() {
                eprintln!("SKIPPED: tmux -V returned non-zero");
                return None;
            }
            let ver_text = String::from_utf8_lossy(&out.stdout);
            let ver_token = ver_text
                .trim()
                .strip_prefix("tmux ")
                .unwrap_or(ver_text.trim());
            match parse_tmux_version(ver_token) {
                Some(v) if v >= TMUX_MIN_VERSION => Some(bin),
                _ => {
                    eprintln!(
                        "SKIPPED: tmux version '{}' is below minimum {}.{}",
                        ver_text.trim(),
                        TMUX_MIN_VERSION.0,
                        TMUX_MIN_VERSION.1
                    );
                    None
                }
            }
        }

        fn wait_for_pane_text(cfg: &TerminalsConfig, alias: &str, target: &str, needle: &str) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                let res = terminal_readonly_call_with_config(
                    cfg,
                    TERMINAL_READ_METHOD,
                    &json!({
                        "backend_instance": alias,
                        "target": target,
                        "source": "visible",
                    }),
                );
                if res["ok"] == json!(true)
                    && res["text"]
                        .as_str()
                        .is_some_and(|text| text.contains(needle))
                {
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
            panic!("timed out waiting for '{needle}' in {alias}/{target}");
        }

        #[test]
        fn two_sockets_pane_id_collision_and_absent_socket_no_autostart() {
            let Some(tmux_bin) = require_live_tmux() else {
                return;
            };
            let alpha = TestTmuxServer::new(&tmux_bin, "alpha");
            let beta = TestTmuxServer::new(&tmux_bin, "beta");
            let absent_dir = alpha.dir.join("absent");
            let absent_sock = absent_dir.join("never-created.sock");

            alpha.run(&[
                "new-session",
                "-d",
                "-s",
                "work",
                "-x",
                "80",
                "-y",
                "10",
                "sh -c 'echo ALPHA_UNIQUE_MARKER; sleep 30'",
            ]);
            beta.run(&[
                "new-session",
                "-d",
                "-s",
                "work",
                "-x",
                "80",
                "-y",
                "10",
                "sh -c 'echo BETA_UNIQUE_MARKER; sleep 30'",
            ]);

            let mut cfg = TerminalsConfig::default();
            cfg.tmux.insert("alpha".to_owned(), alpha.socket_str());
            cfg.tmux.insert("beta".to_owned(), beta.socket_str());
            cfg.tmux.insert(
                "absent".to_owned(),
                absent_sock.to_string_lossy().into_owned(),
            );

            wait_for_pane_text(&cfg, "alpha", "tmux:%0", "ALPHA_UNIQUE_MARKER");
            wait_for_pane_text(&cfg, "beta", "tmux:%0", "BETA_UNIQUE_MARKER");

            // 1. List across all registered endpoints: both %0 panes appear with distinct identities,
            //    and the absent endpoint fails partially WITHOUT creating its socket.
            let listed = terminal_readonly_call_with_config(&cfg, TERMINAL_LIST_METHOD, &json!({}));
            assert_eq!(listed["ok"], json!(true), "{listed}");
            assert_eq!(listed["runtime"], json!("tmux"));
            assert_eq!(listed["fallback_allowed"], json!(false));
            assert_eq!(listed["partial_failures"], json!(1));
            assert!(!absent_sock.exists(), "absent socket must never be created");

            let terminals = listed["terminals"].as_array().unwrap();
            assert_eq!(terminals.len(), 2, "{listed}");
            let a_pane = terminals
                .iter()
                .find(|t| t["backend_instance"] == "alpha")
                .unwrap();
            let b_pane = terminals
                .iter()
                .find(|t| t["backend_instance"] == "beta")
                .unwrap();
            assert_eq!(a_pane["pane_id"], json!("%0"));
            assert_eq!(b_pane["pane_id"], json!("%0"));
            assert_ne!(a_pane["endpoint_identity"], b_pane["endpoint_identity"]);
            assert_ne!(a_pane["endpoint_generation"], b_pane["endpoint_generation"]);
            assert_ne!(a_pane["terminal_ref"], b_pane["terminal_ref"]);

            // 2. Reading %0 without backend_instance is rejected as ambiguous.
            let ambig = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({"target": "tmux:%0"}),
            );
            assert_eq!(ambig["ok"], json!(false));
            assert_eq!(ambig["code"], json!("ambiguous_endpoint"));
            assert_eq!(ambig["runtime"], json!("tmux"));
            assert_eq!(ambig["fallback_allowed"], json!(false));

            // 3. Reading by terminal_ref disambiguates colliding %0 cleanly.
            let read_a = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({"terminal_ref": a_pane["terminal_ref"]}),
            );
            assert_eq!(read_a["ok"], json!(true), "{read_a}");
            assert!(
                read_a["text"]
                    .as_str()
                    .unwrap()
                    .contains("ALPHA_UNIQUE_MARKER")
            );
            assert!(
                !read_a["text"]
                    .as_str()
                    .unwrap()
                    .contains("BETA_UNIQUE_MARKER")
            );

            let read_b = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({"terminal_ref": b_pane["terminal_ref"]}),
            );
            assert_eq!(read_b["ok"], json!(true), "{read_b}");
            assert!(
                read_b["text"]
                    .as_str()
                    .unwrap()
                    .contains("BETA_UNIQUE_MARKER")
            );
            assert!(
                !read_b["text"]
                    .as_str()
                    .unwrap()
                    .contains("ALPHA_UNIQUE_MARKER")
            );

            // 4. Direct list/read/search against absent endpoint fails closed & never starts tmux.
            let absent_list = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_LIST_METHOD,
                &json!({"backend_instance": "absent"}),
            );
            assert_eq!(absent_list["ok"], json!(false));
            assert_eq!(absent_list["code"], json!("socket_not_found"));
            assert_eq!(absent_list["runtime"], json!("tmux"));
            assert_eq!(absent_list["fallback_allowed"], json!(false));
            assert!(!absent_sock.exists(), "absent socket must never be created");
        }

        #[test]
        fn linked_window_deduplicates_pane_and_preserves_all_locations() {
            let Some(tmux_bin) = require_live_tmux() else {
                return;
            };
            let srv = TestTmuxServer::new(&tmux_bin, "linked");
            srv.run(&[
                "new-session",
                "-d",
                "-s",
                "s1",
                "-n",
                "shared",
                "-x",
                "80",
                "-y",
                "10",
                "sh -c 'echo LINKED_PANE_NEEDLE; sleep 30'",
            ]);
            srv.run(&[
                "new-session",
                "-d",
                "-s",
                "s2",
                "-n",
                "other",
                "sh -c 'echo OTHER_PANE_TEXT; sleep 30'",
            ]);
            srv.run(&["link-window", "-s", "s1:0", "-t", "s2:1"]);

            let mut cfg = TerminalsConfig::default();
            cfg.tmux.insert("main".to_owned(), srv.socket_str());
            wait_for_pane_text(&cfg, "main", "tmux:%0", "LINKED_PANE_NEEDLE");

            let listed = terminal_readonly_call_with_config(&cfg, TERMINAL_LIST_METHOD, &json!({}));
            assert_eq!(listed["ok"], json!(true), "{listed}");
            let terminals = listed["terminals"].as_array().unwrap();
            // 2 real panes (%0 linked in s1 & s2, %1 only in s2) -> NOT 3.
            assert_eq!(terminals.len(), 2, "{listed}");
            let linked = terminals.iter().find(|t| t["pane_id"] == "%0").unwrap();
            assert_eq!(linked["linked_locations_count"], json!(2));
            let locs = linked["locations"].as_array().unwrap();
            assert_eq!(locs.len(), 2);
            let session_names: Vec<&str> = locs
                .iter()
                .map(|loc| loc["session_name"].as_str().unwrap())
                .collect();
            assert!(session_names.contains(&"s1"));
            assert!(session_names.contains(&"s2"));

            // Search finds the linked pane's needle exactly once.
            let searched = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_SEARCH_METHOD,
                &json!({"query": "LINKED_PANE_NEEDLE"}),
            );
            assert_eq!(searched["ok"], json!(true), "{searched}");
            assert_eq!(searched["runtime"], json!("tmux"));
            assert_eq!(searched["fallback_allowed"], json!(false));
            assert_eq!(searched["match_count"], json!(1), "{searched}");
            assert_eq!(searched["searched_panes"], json!(2));
        }

        #[test]
        fn rename_invalidates_human_selector_conflict_rejected_and_restart_invalidates_terminal_ref()
         {
            let Some(tmux_bin) = require_live_tmux() else {
                return;
            };
            let srv = TestTmuxServer::new(&tmux_bin, "gen");
            srv.run(&[
                "new-session",
                "-d",
                "-s",
                "orig",
                "-x",
                "80",
                "-y",
                "10",
                "sh -c 'echo GEN_ONE_MARKER; sleep 30'",
            ]);

            let mut cfg = TerminalsConfig::default();
            cfg.tmux.insert("dev".to_owned(), srv.socket_str());
            wait_for_pane_text(&cfg, "dev", "tmux:%0", "GEN_ONE_MARKER");

            let listed = terminal_readonly_call_with_config(&cfg, TERMINAL_LIST_METHOD, &json!({}));
            let pane = &listed["terminals"][0];
            let old_ref = pane["terminal_ref"].as_str().unwrap().to_owned();
            let old_gen = pane["endpoint_generation"].as_str().unwrap().to_owned();

            // Exact human selector works before rename.
            let read_sel = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({"target": "tmux:orig:0.0"}),
            );
            assert_eq!(read_sel["ok"], json!(true), "{read_sel}");

            // Conflicting selector + terminal_ref fails with invalid_params (not silently ignored).
            let conflict_sel = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({
                    "terminal_ref": &old_ref,
                    "target": "tmux:other_session:0.0",
                }),
            );
            assert_eq!(conflict_sel["ok"], json!(false), "{conflict_sel}");
            assert_eq!(conflict_sel["code"], json!("invalid_params"));

            let conflict_pid = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({
                    "terminal_ref": &old_ref,
                    "target": "tmux:%99",
                }),
            );
            assert_eq!(conflict_pid["ok"], json!(false), "{conflict_pid}");
            assert_eq!(conflict_pid["code"], json!("invalid_params"));

            // Rename session: old human selector fails closed, stable terminal_ref still works.
            srv.run(&["rename-session", "-t", "orig", "renamed"]);
            let stale_sel = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({"target": "tmux:orig:0.0"}),
            );
            assert_eq!(stale_sel["ok"], json!(false));
            assert_eq!(stale_sel["code"], json!("target_not_found"));
            assert_eq!(stale_sel["runtime"], json!("tmux"));
            assert_eq!(stale_sel["fallback_allowed"], json!(false));

            let still_valid = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({"terminal_ref": &old_ref}),
            );
            assert_eq!(still_valid["ok"], json!(true), "{still_valid}");

            // Restart tmux server on the SAME socket path: old terminal_ref & expected_generation
            // must fail closed with stale_target.
            srv.kill_server().unwrap();
            srv.run(&[
                "new-session",
                "-d",
                "-s",
                "renamed",
                "-x",
                "80",
                "-y",
                "10",
                "sh -c 'echo GEN_TWO_MARKER; sleep 30'",
            ]);
            wait_for_pane_text(&cfg, "dev", "tmux:%0", "GEN_TWO_MARKER");

            let stale_ref = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({"terminal_ref": &old_ref}),
            );
            assert_eq!(stale_ref["ok"], json!(false), "{stale_ref}");
            assert_eq!(stale_ref["code"], json!("stale_target"));
            assert_eq!(stale_ref["runtime"], json!("tmux"));
            assert_eq!(stale_ref["fallback_allowed"], json!(false));

            let stale_gen = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({
                    "backend_instance": "dev",
                    "target": "tmux:%0",
                    "expected_generation": &old_gen,
                }),
            );
            assert_eq!(stale_gen["ok"], json!(false), "{stale_gen}");
            assert_eq!(stale_gen["code"], json!("stale_target"));
        }

        #[test]
        fn alternate_screen_and_history_truncation_report_honest_bounds() {
            let Some(tmux_bin) = require_live_tmux() else {
                return;
            };
            let srv = TestTmuxServer::new(&tmux_bin, "trunc");
            // Pane 0: 30 numbered lines in a 5-row pane -> history_size > 20.
            srv.run(&[
                "new-session",
                "-d",
                "-s",
                "hist",
                "-x",
                "80",
                "-y",
                "5",
                "sh -c 'i=1; while [ $i -le 30 ]; do printf \"\\033[32mhist-line-%02d\\033[0m\\n\" $i; i=$((i+1)); done; sleep 30'",
            ]);
            // Pane 1: alternate screen active.
            srv.run(&[
                "new-window",
                "-t",
                "hist",
                "-n",
                "alt",
                "sh -c 'printf \"\\033[?1049h\\033[31mALT_SCREEN_MARKER\\033[0m\\n\"; sleep 30'",
            ]);

            let mut cfg = TerminalsConfig::default();
            cfg.tmux.insert("t".to_owned(), srv.socket_str());
            wait_for_pane_text(&cfg, "t", "tmux:hist:0.0", "hist-line-30");
            wait_for_pane_text(&cfg, "t", "tmux:hist:1.0", "ALT_SCREEN_MARKER");

            // History read with tight line limit -> truncated=true, complete=false, plain text only.
            let hist_trunc = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({
                    "backend_instance": "t",
                    "target": "tmux:hist:0.0",
                    "source": "history",
                    "lines": 8,
                }),
            );
            assert_eq!(hist_trunc["ok"], json!(true), "{hist_trunc}");
            assert_eq!(hist_trunc["status"], json!("truncated"));
            assert_eq!(hist_trunc["complete"], json!(false));
            assert_eq!(hist_trunc["truncated"], json!(true));
            assert_eq!(hist_trunc["plain_text"], json!(true));
            assert!(hist_trunc["omitted_history_lines"].as_u64().unwrap() > 0);
            let hist_text = hist_trunc["text"].as_str().unwrap();
            assert!(hist_text.contains("hist-line-30"));
            assert!(!hist_text.contains('\x1b'));

            // Tight byte cap -> truncated=true and bytes_returned <= max_bytes.
            let byte_trunc = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({
                    "backend_instance": "t",
                    "target": "tmux:hist:0.0",
                    "source": "visible",
                    "max_bytes": 16,
                }),
            );
            assert_eq!(byte_trunc["ok"], json!(true), "{byte_trunc}");
            assert_eq!(byte_trunc["status"], json!("truncated"));
            assert_eq!(byte_trunc["truncated"], json!(true));
            assert!(byte_trunc["bytes_returned"].as_u64().unwrap() <= 16);

            // Alternate screen with source="history" -> status="unavailable", degraded=true,
            // without switching screens or emitting ANSI.
            let alt_hist = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({
                    "backend_instance": "t",
                    "target": "tmux:hist:1.0",
                    "source": "history",
                }),
            );
            assert_eq!(alt_hist["ok"], json!(true), "{alt_hist}");
            assert_eq!(alt_hist["alternate_screen"], json!(true));
            assert_eq!(alt_hist["status"], json!("unavailable"));
            assert_eq!(alt_hist["complete"], json!(false));
            assert_eq!(alt_hist["degraded"], json!(true));
            assert_eq!(
                alt_hist["degraded_reason"],
                json!("alternate_screen_history_unavailable")
            );
            assert_eq!(alt_hist["captured_source"], json!("visible_alternate_only"));
            let alt_text = alt_hist["text"].as_str().unwrap();
            assert!(alt_text.contains("ALT_SCREEN_MARKER"));
            assert!(!alt_text.contains('\x1b'));
        }

        #[test]
        fn configured_after_hooks_are_rejected_across_global_session_window_and_pane_scopes() {
            let Some(tmux_bin) = require_live_tmux() else {
                return;
            };
            let srv = TestTmuxServer::new(&tmux_bin, "hooks");
            srv.run(&[
                "new-session",
                "-d",
                "-s",
                "h1",
                "-x",
                "80",
                "-y",
                "10",
                "sh -c 'echo HOOK_TEST_MARKER; sleep 30'",
            ]);
            srv.run(&[
                "new-window",
                "-t",
                "h1:1",
                "sh -c 'echo SECOND_PANE; sleep 30'",
            ]);

            let mut cfg = TerminalsConfig::default();
            cfg.tmux.insert("hooked".to_owned(), srv.socket_str());
            wait_for_pane_text(&cfg, "hooked", "tmux:%0", "HOOK_TEST_MARKER");

            // 1. Session-level after-capture-pane hook -> rejected fail-closed.
            srv.run(&[
                "set-hook",
                "-t",
                "h1",
                "after-capture-pane",
                "display-message -p hook",
            ]);
            let session_hook_err = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_LIST_METHOD,
                &json!({"backend_instance": "hooked"}),
            );
            assert_eq!(session_hook_err["ok"], json!(false), "{session_hook_err}");
            assert_eq!(session_hook_err["code"], json!("tmux_hooks_present"));
            assert_eq!(session_hook_err["runtime"], json!("tmux"));
            assert_eq!(session_hook_err["fallback_allowed"], json!(false));

            // Remove session hook -> clean again.
            srv.run(&["set-hook", "-u", "-t", "h1", "after-capture-pane"]);
            let clean_again = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_LIST_METHOD,
                &json!({"backend_instance": "hooked"}),
            );
            assert_eq!(clean_again["ok"], json!(true), "{clean_again}");

            // 2. Window-scope hooks that cannot fire on slice-1 read commands
            //    (`pane-mode-changed`) live only in the explicit window table. The
            //    window layer must classify them without refusing the endpoint, which
            //    also proves that layer is actually queried.
            srv.run(&[
                "set-hook",
                "-w",
                "-t",
                "@0",
                "pane-mode-changed",
                "display-message -p mode",
            ]);
            // 3. Pane-scope hooks (`pane-died`) live only in the explicit pane table;
            //    same classification-only expectation.
            srv.run(&[
                "set-hook",
                "-p",
                "-t",
                "%1",
                "pane-died",
                "display-message -p died",
            ]);
            let non_read_hooks = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_LIST_METHOD,
                &json!({"backend_instance": "hooked"}),
            );
            assert_eq!(non_read_hooks["ok"], json!(true), "{non_read_hooks}");
            srv.run(&["set-hook", "-u", "-w", "-t", "@0", "pane-mode-changed"]);
            srv.run(&["set-hook", "-u", "-p", "-t", "%1", "pane-died"]);

            // 4. Window-level after-capture-pane hook (`set-hook -w`) -> rejected.
            //    tmux fixes a hook's scope by its name, so this write lands in the
            //    session table and only the target-resolved window view reports it;
            //    `show-hooks -w` alone returns nothing (the defect this covers).
            srv.run(&[
                "set-hook",
                "-w",
                "-t",
                "@1",
                "after-capture-pane",
                "display-message -p window-hook",
            ]);
            let window_hook_err = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_LIST_METHOD,
                &json!({"backend_instance": "hooked"}),
            );
            assert_eq!(window_hook_err["ok"], json!(false), "{window_hook_err}");
            assert_eq!(window_hook_err["code"], json!("tmux_hooks_present"));
            assert_eq!(window_hook_err["runtime"], json!("tmux"));
            assert_eq!(window_hook_err["fallback_allowed"], json!(false));
            srv.run(&["set-hook", "-u", "-w", "-t", "@1", "after-capture-pane"]);

            // 5. Pane-level after-capture-pane hook (`set-hook -p -t <pane>`) -> rejected.
            srv.run(&[
                "set-hook",
                "-p",
                "-t",
                "%1",
                "after-capture-pane",
                "display-message -p pane-hook",
            ]);
            let pane_hook_err = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({"backend_instance": "hooked", "target": "tmux:%1"}),
            );
            assert_eq!(pane_hook_err["ok"], json!(false), "{pane_hook_err}");
            assert_eq!(pane_hook_err["code"], json!("tmux_hooks_present"));
            assert_eq!(pane_hook_err["runtime"], json!("tmux"));
            assert_eq!(pane_hook_err["fallback_allowed"], json!(false));
            srv.run(&["set-hook", "-u", "-p", "-t", "%1", "after-capture-pane"]);

            // 6. Global-level after-list-panes hook -> rejected fail-closed.
            srv.run(&[
                "set-hook",
                "-g",
                "after-list-panes",
                "display-message -p global-hook",
            ]);
            let global_hook_err = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({"backend_instance": "hooked", "target": "tmux:%0"}),
            );
            assert_eq!(global_hook_err["ok"], json!(false), "{global_hook_err}");
            assert_eq!(global_hook_err["code"], json!("tmux_hooks_present"));
            assert_eq!(global_hook_err["runtime"], json!("tmux"));
            assert_eq!(global_hook_err["fallback_allowed"], json!(false));
        }

        /// Detached session whose pane runs `exec cat`, i.e. lives until killed.
        const ORPHAN_SESSION: [&str; 9] = [
            "new-session",
            "-d",
            "-s",
            "orphan",
            "-x",
            "80",
            "-y",
            "10",
            "sh -c 'exec cat'",
        ];

        /// `kill -0` liveness, without depending on libc bindings.
        fn pid_alive(pid: u32) -> bool {
            Command::new("/bin/kill")
                .args(["-0", &pid.to_string()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        }

        /// Bounded poll: true as soon as `cond` holds, the last probe otherwise.
        fn wait_until(seconds: u64, mut cond: impl FnMut() -> bool) -> bool {
            let deadline = Instant::now() + Duration::from_secs(seconds);
            while Instant::now() < deadline {
                if cond() {
                    return true;
                }
                thread::sleep(Duration::from_millis(50));
            }
            cond()
        }

        /// True once nothing accepts connections on the tmux control socket.
        fn socket_refuses(socket: &Path) -> bool {
            matches!(
                std::os::unix::net::UnixStream::connect(socket),
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    )
            )
        }

        /// An owner process that dies as soon as its stdin pipe closes, so a test
        /// can simulate a caller that never runs `Drop`.
        fn spawn_owner() -> std::process::Child {
            Command::new("/bin/sh")
                .args(["-c", "read -r _"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn owner process")
        }

        /// user developer | Given a live tmux test server whose detached
        /// watchdog is armed for an owning process other than this test | When
        /// that owning process dies without running `Drop` or `kill-server` |
        /// Then the watchdog terminates the server and its `exec cat` pane
        /// within a bounded deadline, without adding panes or entering
        /// view-mode.
        #[test]
        fn user_test_tmux_server_dies_when_owning_process_disappears() {
            let Some(tmux_bin) = require_live_tmux() else {
                return;
            };
            let srv = TestTmuxServer::new(&tmux_bin, "wd-orphan");
            srv.run(&ORPHAN_SESSION);

            // One tmux call proves the watchdog added no pane and no view-mode.
            let row = srv.stdout(&[
                "list-panes",
                "-a",
                "-F",
                "#{pane_id}|#{pane_pid}|#{pane_in_mode}|#{pid}",
            ]);
            let fields: Vec<&str> = row.split('|').collect();
            assert_eq!(fields.len(), 4, "unexpected pane row: {row:?}");
            assert_eq!(fields[0], "%0", "watchdog must not create panes: {row:?}");
            assert_eq!(fields[2], "0", "watchdog must not enter view-mode: {row:?}");
            let pane_pid: u32 = fields[1].parse().expect("valid pane_pid");
            let server_pid: u32 = fields[3].parse().expect("valid server pid");

            let mut owner = spawn_owner();
            crate::test_env::ensure_tmux_server_watchdog_for_pid(
                &tmux_bin,
                srv.socket(),
                owner.id(),
            )
            .expect("arm tmux server watchdog");
            let _ = owner.kill();
            let _ = owner.wait();

            assert!(
                wait_until(10, || {
                    socket_refuses(srv.socket()) && !pid_alive(server_pid) && !pid_alive(pane_pid)
                }),
                "watchdog must kill tmux server pid={server_pid} and pane pid={pane_pid} after the owning process died"
            );
        }

        /// user developer | Given a watchdog armed for a tmux server generation
        /// that has since been replaced on the same socket | When its owning
        /// process dies | Then the restarted server keeps running its pane,
        /// because the generation check refuses to kill a server this watchdog
        /// did not arm.
        #[test]
        fn user_tmux_server_given_stale_watchdog_generation_when_owner_dies_then_survives() {
            let Some(tmux_bin) = require_live_tmux() else {
                return;
            };
            let srv = TestTmuxServer::new(&tmux_bin, "wd-gen");
            let start = |srv: &TestTmuxServer| {
                srv.run(&ORPHAN_SESSION);
                srv.stdout(&["display-message", "-p", "#{pid}_#{start_time}"])
            };
            let server_pid_of = |server_gen: &str| -> u32 {
                server_gen
                    .split_once('_')
                    .expect("pid_starttime")
                    .0
                    .parse()
                    .expect("pid")
            };

            let gen_a = start(&srv);
            assert!(
                srv.kill_server().is_ok(),
                "fixture must restart the server on the same socket"
            );
            let gen_b = start(&srv);
            assert_ne!(
                gen_a, gen_b,
                "the restarted server must have a fresh generation"
            );
            let server_b_pid = server_pid_of(&gen_b);

            let mut owner = spawn_owner();
            // tmux kills its own jobs together with the server, so a watchdog
            // armed for generation A cannot outlive A; arm the stale generation
            // directly to reach that branch deterministically. The trailing
            // subshell marker is the observable proof the check ran.
            let marker = srv
                .socket()
                .parent()
                .unwrap()
                .join("stale-generation-check");
            let watchdog = crate::test_env::build_tmux_watchdog_command(
                &tmux_bin,
                srv.socket(),
                server_b_pid,
                &gen_a,
                owner.id(),
            );
            srv.run(&[
                "run-shell",
                "-b",
                &format!("( {watchdog} ); printf checked > '{}'", marker.display()),
            ]);
            let _ = owner.kill();
            let _ = owner.wait();

            assert!(
                wait_until(10, || marker.exists()),
                "the stale watchdog must finish its generation check"
            );
            assert!(
                pid_alive(server_b_pid) && !socket_refuses(srv.socket()),
                "a watchdog armed for generation '{gen_a}' must not kill restarted server pid={server_b_pid} ('{gen_b}')"
            );
            assert_eq!(
                srv.stdout(&["list-panes", "-a", "-F", "#{pane_id}"]),
                "%0",
                "the restarted server must keep its pane"
            );
        }
    }

    // -- Slice B unified routing over mock rex endpoints -------------------

    /// Starts one full-behavior mock rex server on a multi-threaded runtime
    /// and returns it together with its registered socket path string.
    #[cfg(all(test, unix))]
    async fn start_mock_rex(content: &'static str) -> (MockRexFixture, String) {
        use crate::rex_terminal::mock::{MockServer, full_behavior};
        // Reads through this server open the default state store from process
        // env; hold the env lock for the server's lifetime.
        let env_guard = crate::test_env::lock_unless_owned();
        let server = MockServer::start(full_behavior(content)).await;
        let socket = server.socket_path.to_string_lossy().into_owned();
        (
            MockRexFixture {
                server,
                _env_guard: env_guard,
            },
            socket,
        )
    }

    #[cfg(all(test, unix))]
    struct MockRexFixture {
        server: crate::rex_terminal::mock::MockServer,
        // Last field: released after the server is dropped.
        _env_guard: Option<crate::test_env::TestEnvGuard>,
    }

    #[cfg(all(test, unix))]
    impl std::ops::Deref for MockRexFixture {
        type Target = crate::rex_terminal::mock::MockServer;

        fn deref(&self) -> &Self::Target {
            &self.server
        }
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn aggregate_list_fans_out_to_rex_and_merges_entries() {
        let (server, socket) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("work".to_owned(), socket.clone());

        let result =
            terminal_readonly_call_with_config(&terminals, TERMINAL_LIST_METHOD, &json!({}));
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(result["runtime"], json!("rex"));
        assert_eq!(result["fallback_allowed"], json!(false));
        assert_eq!(result["partial_failures"], json!(0));
        // The flattened entries carry the unified identity contract.
        let entries = result["terminals"].as_array().expect("terminals array");
        assert!(
            !entries.is_empty(),
            "mock inventory must list blocks: {result}"
        );
        let first = &entries[0];
        assert_eq!(first["backend_kind"], json!("rex"));
        assert_eq!(first["backend_instance"], json!("work"));
        assert!(
            first["endpoint_identity"]
                .as_str()
                .unwrap_or_default()
                .starts_with("rex_ep_"),
            "endpoint identity must be hashed: {first}"
        );
        assert!(
            first["terminal_ref"]
                .as_str()
                .unwrap_or_default()
                .starts_with("rex_ref_v1|"),
            "terminal_ref must be generation-bound: {first}"
        );
        assert_eq!(first["nesting"]["state"], json!("unknown"));
        assert_eq!(first["capabilities"]["send_keys"], json!("unsupported"));
        // Raw socket path never leaks into the output.
        let serialized = serde_json::to_string(&result).expect("serialize");
        assert!(
            !serialized.contains(&socket),
            "socket path must not leak: {serialized}"
        );
        // Endpoint summary carries backend_kind.
        let endpoints = result["endpoints"].as_array().expect("endpoints");
        assert!(
            endpoints
                .iter()
                .any(|endpoint| endpoint["backend_kind"] == "rex")
        );
        drop(server);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn aggregate_list_merges_tmux_and_rex_with_partial_failure_tolerance() {
        // One live rex endpoint plus one absent rex socket: partial failure
        // must degrade, never fail the aggregate.
        let (server, socket) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("live".to_owned(), socket);
        terminals.rex.insert(
            "ghost".to_owned(),
            "/tmp/definitely-absent-rex-socket.sock".to_owned(),
        );

        let result =
            terminal_readonly_call_with_config(&terminals, TERMINAL_LIST_METHOD, &json!({}));
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(result["runtime"], json!("rex"));
        assert_eq!(result["partial_failures"], json!(1), "{result}");
        assert_eq!(result["incomplete"], json!(true));
        let endpoints = result["endpoints"].as_array().expect("endpoints");
        let failed: Vec<&Value> = endpoints
            .iter()
            .filter(|e| e["ok"] == json!(false))
            .collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0]["backend_instance"], json!("ghost"));
        assert!(
            entries_has_entries(&result),
            "the live endpoint still answers: {result}"
        );
        // The failure summary must name the alias or the hashed identity —
        // never the raw filesystem socket path.
        let serialized = serde_json::to_string(&result).expect("serialize");
        assert!(
            !serialized.contains("/tmp/definitely-absent-rex-socket.sock"),
            "raw socket path must not leak into failure output: {serialized}"
        );
        drop(server);

        fn entries_has_entries(result: &Value) -> bool {
            !result["terminals"]
                .as_array()
                .map(|a| a.is_empty())
                .unwrap_or(true)
        }
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn single_target_read_routes_to_rex_by_canonical_target() {
        use crate::rex_terminal::mock::{BLOCK_ID, SESSION_ID};
        let (server, socket) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("work".to_owned(), socket);

        let target = format!("rex:{SESSION_ID}/{BLOCK_ID}");
        let result = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_READ_METHOD,
            &json!({"target": target}),
        );
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(result["runtime"], json!("rex"));
        assert!(
            result["content"]
                .as_str()
                .unwrap_or_default()
                .contains("marker-here"),
            "read returns the block content: {result}"
        );
        assert!(
            result["terminal_ref"]
                .as_str()
                .unwrap_or_default()
                .starts_with("rex_ref_v1|")
        );
        drop(server);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn single_target_read_by_terminal_ref_and_expected_generation() {
        use crate::rex_terminal::mock::{BLOCK_ID, SESSION_ID};
        let (server, socket) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("work".to_owned(), socket);

        // First list to obtain a valid generation-bound terminal_ref.
        let listed =
            terminal_readonly_call_with_config(&terminals, TERMINAL_LIST_METHOD, &json!({}));
        let entries = listed["terminals"].as_array().expect("terminals");
        let terminal_ref = entries[0]["terminal_ref"].as_str().expect("ref").to_owned();
        let object_generation = entries[0]["object_generation"]
            .as_str()
            .expect("object generation")
            .to_owned();

        // terminal_ref alone routes and disambiguates.
        let result = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_READ_METHOD,
            &json!({"terminal_ref": terminal_ref}),
        );
        assert_eq!(result["ok"], json!(true), "{result}");

        // Correct object generation passes; wrong generation is a stale_target conflict.
        let pinned = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_READ_METHOD,
            &json!({"terminal_ref": terminal_ref, "expected_generation": object_generation}),
        );
        assert_eq!(pinned["ok"], json!(true), "{pinned}");

        let target = format!("rex:{SESSION_ID}/{BLOCK_ID}");
        let stale = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_READ_METHOD,
            &json!({"target": target, "expected_generation": "rexgen_deadbeef_0_0_0"}),
        );
        assert_eq!(stale["ok"], json!(false), "{stale}");
        assert_eq!(stale["code"], json!("stale_target"), "{stale}");
        drop(server);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cross_backend_hints_fail_closed_without_fallback() {
        let (server, socket) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("work".to_owned(), socket);
        terminals
            .tmux
            .insert("dev".to_owned(), "/tmp/absent-tmux.sock".to_owned());

        // tmux target prefix + rex-only backend_instance conflict.
        let conflict = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_READ_METHOD,
            &json!({"target": "tmux:%1", "backend_instance": "work"}),
        );
        assert_eq!(conflict["ok"], json!(false), "{conflict}");
        assert!(
            matches!(
                conflict["code"].as_str().unwrap_or_default(),
                "invalid_target" | "invalid_params"
            ),
            "conflicting hints refuse: {conflict}"
        );

        // Unknown target prefix fails closed.
        let unknown = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_READ_METHOD,
            &json!({"target": "zellij:%1"}),
        );
        assert_eq!(unknown["ok"], json!(false));
        assert_eq!(unknown["code"], json!("invalid_target"), "{unknown}");

        // Unregistered backend_instance fails closed at selection.
        let ghost = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_READ_METHOD,
            &json!({"target": "rex:session:x/block:y", "backend_instance": "ghost"}),
        );
        assert_eq!(ghost["ok"], json!(false));
        assert_eq!(ghost["code"], json!("endpoint_not_registered"), "{ghost}");
        drop(server);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn aggregate_search_fans_out_to_rex_endpoints() {
        let (server_a, socket_a) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let (server_b, socket_b) = start_mock_rex("nothing interesting here").await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("one".to_owned(), socket_a);
        terminals.rex.insert("two".to_owned(), socket_b);

        let result = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "marker-here"}),
        );
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(result["runtime"], json!("rex"));
        let matches = result["matches"].as_array().expect("matches");
        assert!(
            !matches.is_empty(),
            "the canned marker must match: {result}"
        );
        assert_eq!(matches[0]["backend_instance"], json!("one"));
        assert!(
            matches[0]["terminal_ref"]
                .as_str()
                .unwrap_or_default()
                .starts_with("rex_ref_v1|")
        );
        // Both endpoints searched: searched_panes counts blocks across endpoints.
        assert!(
            result["searched_panes"].as_u64().unwrap_or(0) >= 2,
            "both endpoints searched: {result}"
        );
        // Literal query semantics: regex metacharacters match literally.
        let regex_probe = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "marker.*"}),
        );
        assert!(
            regex_probe["matches"]
                .as_array()
                .map(|m| m.is_empty())
                .unwrap_or(true),
            "regex metacharacters must not act as regex: {regex_probe}"
        );
        drop(server_a);
        drop(server_b);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn write_verbs_are_explicitly_refused_before_any_backend() {
        let (server, socket) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("work".to_owned(), socket);

        for verb in [
            "herdr_mcp.terminal.write",
            "herdr_mcp.terminal.send_keys",
            "herdr_mcp.terminal.input",
            "herdr_mcp.terminal.exec",
            "herdr_mcp.terminal.resize",
            "herdr_mcp.terminal.close",
            "herdr_mcp.terminal.kill",
            "herdr_mcp.terminal.attach",
        ] {
            let result = terminal_namespace_call(None, verb, &json!({}));
            assert_eq!(result["ok"], json!(false), "{verb}: {result}");
            assert_eq!(result["code"], json!("write_refused"), "{verb}: {result}");
            assert_eq!(result["fallback_allowed"], json!(false));
            assert_eq!(result["delivery_state"], json!("not_delivered"));
        }
        // A write refusal never touches the mock server at all.
        let received = server.received.lock().expect("received lock").len();
        assert_eq!(
            received, 0,
            "write refusals must reach no backend: {received} frames"
        );
        drop(server);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mixed_tmux_and_rex_aggregate_list_and_search_merge_both_backends() {
        use crate::rex_terminal::mock::{CANNED_SCREEN, MockServer, full_behavior};
        use crate::tmux_terminal::resolve_tmux_binary;

        // Both backends open the default state store from process env while
        // answering, so this test must hold the crate-wide env lock. The tmux
        // server itself comes from `TestTmuxServer`, which takes the lock for its
        // own lifetime when the caller does not already hold it.
        let _env_guard = crate::test_env::lock_unless_owned();

        let Some(tmux_bin) = resolve_tmux_binary().ok() else {
            eprintln!("skip: no tmux binary");
            return;
        };

        // Isolated tmux server with one pane printing a unique marker.
        let tmux_srv = live_tmux_tests::TestTmuxServer::new(&tmux_bin, "mix");
        tmux_srv.run(&[
            "new-session",
            "-d",
            "-x",
            "200",
            "-y",
            "50",
            "-s",
            "mixs",
            "sh",
        ]);
        tmux_srv.run(&[
            "send-keys",
            "-t",
            "mixs",
            "echo TMUX_MIX_MARKER; sleep 60",
            "Enter",
        ]);

        // Mock rex endpoint.
        let server = MockServer::start(full_behavior(CANNED_SCREEN)).await;
        let rex_socket = server.socket_path.to_string_lossy().into_owned();

        let mut terminals = TerminalsConfig::default();
        terminals
            .tmux
            .insert("dev".to_owned(), tmux_srv.socket_str());
        terminals.rex.insert("work".to_owned(), rex_socket);

        // Give the tmux pane a moment to print.
        std::thread::sleep(std::time::Duration::from_millis(1200));

        // 1. Aggregate list merges both backends.
        let listed =
            terminal_readonly_call_with_config(&terminals, TERMINAL_LIST_METHOD, &json!({}));
        assert_eq!(listed["ok"], json!(true), "{listed}");
        assert_eq!(
            listed["runtime"],
            json!("terminal"),
            "mixed registry is terminal-tagged: {listed}"
        );
        assert_eq!(listed["partial_failures"], json!(0), "{listed}");
        let entries = listed["terminals"].as_array().expect("terminals");
        let kinds: std::collections::BTreeSet<&str> = entries
            .iter()
            .filter_map(|e| e["backend_kind"].as_str())
            .collect();
        assert!(kinds.contains("tmux"), "tmux entries present: {listed}");
        assert!(kinds.contains("rex"), "rex entries present: {listed}");

        // 2. Aggregate search over tmux content finds the tmux marker.
        let tmux_hit = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "TMUX_MIX_MARKER"}),
        );
        assert_eq!(tmux_hit["ok"], json!(true), "{tmux_hit}");
        let matches = tmux_hit["matches"].as_array().expect("matches");
        assert!(
            matches
                .iter()
                .any(|m| m["backend_instance"] == json!("dev")),
            "tmux match present: {tmux_hit}"
        );

        // 3. Aggregate search over rex content finds the rex marker from the same call surface.
        let rex_hit = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "marker-here"}),
        );
        assert_eq!(rex_hit["ok"], json!(true), "{rex_hit}");
        let matches = rex_hit["matches"].as_array().expect("matches");
        assert!(
            matches
                .iter()
                .any(|m| m["backend_instance"] == json!("work")),
            "rex match present: {rex_hit}"
        );

        drop(server);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rex_block_env_never_upgrades_nesting() {
        // REX_BLOCK env leftovers are explicitly banned as nesting evidence:
        // with or without it, nesting stays unknown.
        let _env_guard = crate::test_env::lock();
        unsafe { std::env::set_var("REX_BLOCK", "block:whatever") };
        let (server, socket) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("work".to_owned(), socket);
        let result =
            terminal_readonly_call_with_config(&terminals, TERMINAL_LIST_METHOD, &json!({}));
        let entries = result["terminals"].as_array().expect("terminals");
        for entry in entries {
            assert_eq!(
                entry["nesting"]["state"],
                json!("unknown"),
                "REX_BLOCK must not escalate: {entry}"
            );
        }
        unsafe { std::env::remove_var("REX_BLOCK") };
        drop(server);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn aggregate_search_enforces_global_pane_budget_across_rex_endpoints() {
        // Three rex endpoints, one block each, max_panes=1: the first endpoint
        // in registry order is funded with allocation [1, 0, 0], the other two
        // must be reported unsearched — and the pre-allocation loop must never
        // underflow when endpoints outnumber the remaining budget.
        let (server_a, socket_a) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let (server_b, socket_b) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let (server_c, socket_c) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("aaa".to_owned(), socket_a);
        terminals.rex.insert("mmm".to_owned(), socket_b);
        terminals.rex.insert("zzz".to_owned(), socket_c);

        let result = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "marker-here", "max_panes": 1}),
        );
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(
            result["searched_panes"],
            json!(1),
            "the global pane budget caps total coverage: {result}"
        );
        assert_eq!(result["panes_truncated"], json!(true), "{result}");
        assert_eq!(result["incomplete"], json!(true), "{result}");
        let errors = result["errors"].as_array().expect("errors");
        let budget_errors: Vec<&Value> = errors
            .iter()
            .filter(|e| e["code"] == json!("pane_budget_exhausted"))
            .collect();
        assert_eq!(
            budget_errors.len(),
            2,
            "both unfunded endpoints are reported: {result}"
        );
        let unfunded: Vec<&str> = budget_errors
            .iter()
            .map(|e| e["backend_instance"].as_str().unwrap_or_default())
            .collect();
        assert!(unfunded.contains(&"mmm"), "{unfunded:?}");
        assert!(unfunded.contains(&"zzz"), "{unfunded:?}");
        drop(server_a);
        drop(server_b);
        drop(server_c);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn aggregate_search_truncates_long_match_lines_to_excerpt_cap() {
        // A matched line longer than 512 bytes must be excerpted, never
        // replayed whole into the aggregate response.
        let long_line = format!("{}marker-here{}", "x".repeat(400), "y".repeat(400));
        let content: &'static str = Box::leak(long_line.into_boxed_str());
        let (server, socket) = start_mock_rex(content).await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("work".to_owned(), socket);

        let result = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "marker-here"}),
        );
        assert_eq!(result["ok"], json!(true), "{result}");
        let matches = result["matches"].as_array().expect("matches");
        assert_eq!(matches.len(), 1, "{result}");
        let line = matches[0]["line"].as_str().expect("line excerpt");
        assert!(
            line.len() <= 512,
            "excerpt must be capped at 512 bytes, got {}: {result}",
            line.len()
        );
        drop(server);
    }

    #[cfg(all(test, unix))]
    fn missing_tmux_binary() -> Result<std::path::PathBuf, TmuxError> {
        Err(TmuxError::new(
            "tmux_not_installed",
            "tmux executable not found in PATH or standard system directories",
        ))
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn missing_tmux_binary_degrades_tmux_endpoints_but_rex_still_answers() {
        // Mixed registry + missing tmux executable: the tmux endpoint degrades
        // into a failure summary while the rex endpoint still answers — in
        // both list and aggregate search.
        use crate::rex_terminal::mock::{MockServer, full_behavior};
        // The rex read opens the default state store from process env; hold the
        // lock for the whole body, including the tmux-only tail after the
        // server is dropped.
        let _env_guard = crate::test_env::lock_unless_owned();
        let server =
            MockServer::start(full_behavior(crate::rex_terminal::mock::CANNED_SCREEN)).await;
        let socket = server.socket_path.to_string_lossy().into_owned();
        let mut terminals = TerminalsConfig::default();
        terminals
            .tmux
            .insert("dev".to_owned(), "/tmp/unused-missing-tmux.sock".to_owned());
        terminals.rex.insert("work".to_owned(), socket);

        let deadline = Instant::now() + Duration::from_secs(15);
        let listed =
            handle_list_with_resolver(&terminals, &json!({}), deadline, missing_tmux_binary);
        assert_eq!(listed["ok"], json!(true), "{listed}");
        assert_eq!(listed["partial_failures"], json!(1), "{listed}");
        let endpoints = listed["endpoints"].as_array().expect("endpoints");
        let tmux_summary = endpoints
            .iter()
            .find(|e| e["backend_kind"] == json!("tmux"))
            .expect("tmux summary");
        assert_eq!(tmux_summary["ok"], json!(false));
        assert_eq!(tmux_summary["code"], json!("tmux_not_installed"));
        let rex_entries = listed["terminals"]
            .as_array()
            .expect("terminals")
            .iter()
            .filter(|e| e["backend_kind"] == json!("rex"))
            .count();
        assert!(rex_entries > 0, "rex entries still merge: {listed}");

        let searched = handle_search_aggregate_with_resolver(
            &terminals,
            &json!({"query": "marker-here"})
                .as_object()
                .expect("object")
                .clone(),
            "marker-here",
            true,
            tmux_terminal::ReadSource::Visible,
            120,
            32 * 1024,
            50,
            25,
            Instant::now() + Duration::from_secs(15),
            missing_tmux_binary,
        );
        assert_eq!(searched["ok"], json!(true), "{searched}");
        let search_errors = searched["errors"].as_array().expect("errors");
        assert!(
            search_errors
                .iter()
                .any(|e| e["code"] == json!("tmux_not_installed")),
            "tmux degradation recorded: {searched}"
        );
        assert!(
            !searched["matches"].as_array().expect("matches").is_empty(),
            "rex matches still merge: {searched}"
        );
        drop(server);

        // tmux-only registry: the original fail-closed behavior is kept.
        let mut tmux_only = TerminalsConfig::default();
        tmux_only
            .tmux
            .insert("dev".to_owned(), "/tmp/unused-missing-tmux.sock".to_owned());
        let refused = handle_list_with_resolver(
            &tmux_only,
            &json!({}),
            Instant::now() + Duration::from_secs(15),
            missing_tmux_binary,
        );
        assert_eq!(refused["ok"], json!(false), "{refused}");
        assert_eq!(refused["code"], json!("tmux_not_installed"));
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rex_endpoint_reported_unsearched_when_tmux_fills_pane_budget() {
        // Mixed registry, max_panes=1 and the tmux pane consumes the whole
        // budget: the rex endpoint must still be collected and reported as
        // pane_budget_exhausted instead of vanishing from the answer.
        let tmux_bin = match resolve_tmux_binary() {
            Ok(bin) => bin,
            Err(_) => {
                eprintln!("SKIPPED: tmux executable not available");
                return;
            }
        };
        let server_fixture = live_tmux_tests::TestTmuxServer::new(&tmux_bin, "budget");
        server_fixture.run(&[
            "new-session",
            "-d",
            "-s",
            "b",
            "-x",
            "80",
            "-y",
            "10",
            "sh -c 'echo TMUX_FILLER; sleep 30'",
        ]);
        let mut terminals = TerminalsConfig::default();
        terminals
            .tmux
            .insert("adev".to_owned(), server_fixture.socket_str());
        let (server, socket) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        terminals.rex.insert("zrex".to_owned(), socket);

        let result = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "anything-at-all", "max_panes": 1}),
        );
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(result["panes_truncated"], json!(true), "{result}");
        let errors = result["errors"].as_array().expect("errors");
        assert!(
            errors
                .iter()
                .any(|e| e["code"] == json!("pane_budget_exhausted")
                    && e["backend_instance"] == json!("zrex")),
            "the rex endpoint is reported unsearched: {result}"
        );
        drop(server);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rex_endpoint_reported_when_tmux_hits_match_budget_first() {
        // max_panes=1, max_matches=1 and the tmux pane yields >=2 matches:
        // the rex endpoint is never queried, yet it must appear in errors[]
        // and the truncation flags must reflect partial coverage.
        let tmux_bin = match resolve_tmux_binary() {
            Ok(bin) => bin,
            Err(_) => {
                eprintln!("SKIPPED: tmux executable not available");
                return;
            }
        };
        let server_fixture = live_tmux_tests::TestTmuxServer::new(&tmux_bin, "matchcap");
        server_fixture.run(&[
            "new-session",
            "-d",
            "-s",
            "m",
            "-x",
            "80",
            "-y",
            "10",
            "sh -c 'echo NEEDLE-one; echo NEEDLE-two; sleep 30'",
        ]);
        let mut terminals = TerminalsConfig::default();
        terminals
            .tmux
            .insert("adev".to_owned(), server_fixture.socket_str());
        let (server, socket) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        terminals.rex.insert("zrex".to_owned(), socket);

        let result = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "NEEDLE", "max_panes": 1, "max_matches": 1}),
        );
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(result["matches_truncated"], json!(true), "{result}");
        assert_eq!(result["panes_truncated"], json!(true), "{result}");
        assert_eq!(result["incomplete"], json!(true), "{result}");
        let errors = result["errors"].as_array().expect("errors");
        assert!(
            errors
                .iter()
                .any(|e| e["backend_instance"] == json!("zrex")),
            "the rex endpoint must be reported: {result}"
        );
        drop(server);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn skipped_tmux_endpoint_is_recorded_when_pane_budget_fills() {
        // Two tmux endpoints + max_panes=1: the second endpoint is never
        // probed, yet it must appear in errors[] as pane_budget_exhausted.
        let tmux_bin = match resolve_tmux_binary() {
            Ok(bin) => bin,
            Err(_) => {
                eprintln!("SKIPPED: tmux executable not available");
                return;
            }
        };
        let first = live_tmux_tests::TestTmuxServer::new(&tmux_bin, "skipa");
        first.run(&[
            "new-session",
            "-d",
            "-s",
            "a",
            "-x",
            "80",
            "-y",
            "10",
            "sh -c 'echo FIRST_PANE; sleep 30'",
        ]);
        let second = live_tmux_tests::TestTmuxServer::new(&tmux_bin, "skipb");
        second.run(&[
            "new-session",
            "-d",
            "-s",
            "b",
            "-x",
            "80",
            "-y",
            "10",
            "sh -c 'echo SECOND_PANE; sleep 30'",
        ]);
        let mut terminals = TerminalsConfig::default();
        terminals.tmux.insert("aaa".to_owned(), first.socket_str());
        terminals.tmux.insert("zzz".to_owned(), second.socket_str());

        let result = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "PANE", "max_panes": 1}),
        );
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(result["panes_truncated"], json!(true), "{result}");
        let errors = result["errors"].as_array().expect("errors");
        assert!(
            errors
                .iter()
                .any(|e| e["code"] == json!("pane_budget_exhausted")
                    && e["backend_instance"] == json!("zzz")),
            "the skipped tmux endpoint must be recorded: {result}"
        );
    }

    #[test]
    fn write_refusal_sanitizes_control_characters_and_caps_length() {
        let hostile = format!(
            "herdr_mcp.terminal.write\u{0007}\u{001b}[2J{}",
            "x".repeat(200)
        );
        let result = terminal_write_refusal(&hostile);
        assert_eq!(result["ok"], json!(false));
        assert_eq!(result["code"], json!("write_refused"));
        let echoed = result["method"].as_str().expect("method echo");
        assert!(
            echoed.len() <= 96,
            "echo must be capped at 96 chars, got {}",
            echoed.len()
        );
        assert!(
            !echoed.chars().any(|c| c.is_control()),
            "control characters must be stripped: {echoed:?}"
        );
        let message = result["message"].as_str().expect("message");
        assert!(
            !message.chars().any(|c| c.is_control() && c != '\n'),
            "message must not echo control characters: {message:?}"
        );
    }

    #[cfg(unix)]
    fn resolve_hc_binary_for_test() -> Option<std::path::PathBuf> {
        if let Ok(path_env) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path_env) {
                let candidate = dir.join("hc");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            let candidate = std::path::PathBuf::from(home).join(".local/bin/hc");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    #[cfg(unix)]
    struct IsolatedHcServer {
        hc_bin: std::path::PathBuf,
        state_dir: std::path::PathBuf,
        session: String,
    }

    #[cfg(unix)]
    impl IsolatedHcServer {
        fn start(hc_bin: std::path::PathBuf, tag: &str) -> Self {
            let base = if std::path::Path::new("/private/tmp").is_dir() {
                std::path::PathBuf::from("/private/tmp")
            } else {
                std::env::temp_dir()
            };
            let state_dir = base.join(format!("hm-hc-{}-{}", std::process::id(), tag));
            let _ = std::fs::remove_dir_all(&state_dir);
            for dir in ["home", "config", "cache", "tmp"] {
                std::fs::create_dir_all(state_dir.join(dir)).unwrap();
            }
            let session = format!("b2{tag}");
            std::fs::create_dir_all(state_dir.join("herdr-core").join(&session)).unwrap();
            let server = Self {
                hc_bin,
                state_dir,
                session,
            };
            let out = server.cmd(&["server", "start", "--json"]);
            assert!(
                out.status.success(),
                "isolated hc server start failed: stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            server.arm_watchdog();
            server
        }

        fn arm_watchdog(&self) {
            crate::test_env::ensure_herdr_core_watchdog(
                &self.hc_bin,
                &self.state_dir,
                &self.session,
                &self.socket_path(),
            )
            .expect("arm isolated herdr-core watchdog");
        }

        fn socket_path(&self) -> std::path::PathBuf {
            self.state_dir
                .join("herdr-core")
                .join(&self.session)
                .join(format!("{}.sock", self.session))
        }

        fn build_cmd(&self, args: &[&str]) -> std::process::Command {
            let mut cmd = std::process::Command::new(&self.hc_bin);
            cmd.env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .env("HOME", self.state_dir.join("home"))
                .env("XDG_STATE_HOME", &self.state_dir)
                .env("XDG_CONFIG_HOME", self.state_dir.join("config"))
                .env("XDG_CACHE_HOME", self.state_dir.join("cache"))
                .env("TMPDIR", self.state_dir.join("tmp"))
                .env("HC_SESSION", &self.session)
                .env("HC_SOCKET", self.socket_path())
                .args(args);
            cmd
        }

        fn cmd(&self, args: &[&str]) -> std::process::Output {
            self.build_cmd(args).output().expect("spawn isolated hc")
        }
    }

    #[cfg(unix)]
    impl Drop for IsolatedHcServer {
        fn drop(&mut self) {
            let _ = self.build_cmd(&["server", "stop"]).output();
            let _ = std::fs::remove_dir_all(&self.state_dir);
        }
    }

    #[cfg(unix)]
    fn core_pid_alive(pid: u32) -> bool {
        std::process::Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    #[cfg(unix)]
    fn core_wait_until(seconds: u64, mut cond: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
        while std::time::Instant::now() < deadline {
            if cond() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        cond()
    }

    #[cfg(unix)]
    fn core_socket_refuses(socket: &std::path::Path) -> bool {
        matches!(
            std::os::unix::net::UnixStream::connect(socket),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                )
        )
    }

    #[cfg(unix)]
    fn spawn_core_watchdog_owner() -> std::process::Child {
        std::process::Command::new("/bin/sh")
            .args(["-c", "read -r _"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn owner process")
    }

    #[cfg(unix)]
    fn parse_hc_status(hc: &IsolatedHcServer) -> (String, u32, Vec<u32>) {
        let out = hc.cmd(&["server", "status", "--json"]);
        assert!(
            out.status.success(),
            "isolated hc server status failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let status: Value = serde_json::from_slice(&out.stdout).expect("hc server status json");
        let core_id = status["core"]["id"]
            .as_str()
            .expect("server status core.id")
            .to_owned();
        let core_pid = status["pid"]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .expect("server status core pid");
        let holder_pids: Vec<u32> = status["holders"]
            .as_array()
            .expect("server status holders")
            .iter()
            .filter_map(|holder| holder["pid"].as_u64().and_then(|v| u32::try_from(v).ok()))
            .collect();
        (core_id, core_pid, holder_pids)
    }

    /// user developer | Given a live isolated herdr-core fixture running a kept
    /// terminal (`exec cat`) whose detached watchdog is armed for a separate
    /// owning process | When that owning process is killed with SIGKILL without
    /// running `Drop` or `server stop` | Then the watchdog stops the core
    /// daemon, its `herdr-core hold` holder, and the child shell within a
    /// bounded deadline and removes the socket.
    #[cfg(unix)]
    #[test]
    fn user_isolated_herdr_core_dies_when_owning_process_disappears() {
        let Some(hc_bin) = resolve_hc_binary_for_test() else {
            eprintln!("SKIPPED: hc binary not installed");
            return;
        };
        let hc = IsolatedHcServer::start(hc_bin, "wdog");
        let run_out = hc.cmd(&[
            "run", "--bg", "--keep", "--json", "--", "sh", "-c", "exec cat",
        ]);
        assert!(
            run_out.status.success(),
            "isolated hc run failed: stdout={} stderr={}",
            String::from_utf8_lossy(&run_out.stdout),
            String::from_utf8_lossy(&run_out.stderr)
        );
        let created: Value = serde_json::from_slice(&run_out.stdout).expect("hc run json");
        let address = created["address"]
            .as_str()
            .expect("hc run terminal address")
            .to_owned();

        let (_core_id, core_pid, holder_pids) = parse_hc_status(&hc);
        assert!(
            !holder_pids.is_empty(),
            "isolated hc server must report at least one holder pid"
        );

        let mut fg_pid: Option<u32> = None;
        core_wait_until(5, || {
            let get_out = hc.cmd(&["get", &address, "--json"]);
            if !get_out.status.success() {
                return false;
            }
            let Ok(got) = serde_json::from_slice::<Value>(&get_out.stdout) else {
                return false;
            };
            let terminal = got.get("terminal").unwrap_or(&got);
            fg_pid = terminal["foreground"]["pid"]
                .as_u64()
                .or_else(|| terminal["pid"].as_u64())
                .and_then(|v| u32::try_from(v).ok());
            fg_pid.is_some()
        });

        let mut owner = spawn_core_watchdog_owner();
        crate::test_env::ensure_herdr_core_watchdog_for_pid(
            &hc.hc_bin,
            &hc.state_dir,
            &hc.session,
            &hc.socket_path(),
            owner.id(),
        )
        .expect("arm herdr-core watchdog for simulated owner");

        let socket = hc.socket_path();
        assert!(
            core_pid_alive(core_pid),
            "core pid {core_pid} must be alive"
        );
        for &holder_pid in &holder_pids {
            assert!(
                core_pid_alive(holder_pid),
                "holder pid {holder_pid} must be alive"
            );
        }
        assert!(
            !core_socket_refuses(&socket),
            "isolated core socket must accept connections before owner death"
        );

        let _ = owner.kill();
        let _ = owner.wait();

        let stopped = core_wait_until(15, || {
            !core_pid_alive(core_pid)
                && holder_pids.iter().all(|&pid| !core_pid_alive(pid))
                && fg_pid.is_none_or(|pid| !core_pid_alive(pid))
                && core_socket_refuses(&socket)
        });
        assert!(
            stopped,
            "isolated herdr-core must stop after owner dies: core_pid={core_pid}(alive={}), holders={:?}, fg_pid={fg_pid:?}(alive={:?}), socket_refuses={}",
            core_pid_alive(core_pid),
            holder_pids
                .iter()
                .map(|&pid| (pid, core_pid_alive(pid)))
                .collect::<Vec<_>>(),
            fg_pid.map(core_pid_alive),
            core_socket_refuses(&socket),
        );
    }

    /// user developer | Given a detached watchdog armed for an earlier
    /// `core.id` on a fixture socket path and a freshly recreated isolated
    /// herdr-core with a new `core.id` on that same path | When the earlier
    /// owner process dies | Then the stale watchdog finishes its identity check
    /// without stopping the recreated core.
    #[cfg(unix)]
    #[test]
    fn user_isolated_herdr_core_given_stale_watchdog_core_id_when_owner_dies_then_survives() {
        let Some(hc_bin) = resolve_hc_binary_for_test() else {
            eprintln!("SKIPPED: hc binary not installed");
            return;
        };
        let hc = IsolatedHcServer::start(hc_bin, "wdstale");
        let (core_id_a, _core_pid_a, _) = parse_hc_status(&hc);

        let stop_out = hc.cmd(&["server", "stop", "--json"]);
        assert!(
            stop_out.status.success(),
            "isolated hc server stop failed: stdout={} stderr={}",
            String::from_utf8_lossy(&stop_out.stdout),
            String::from_utf8_lossy(&stop_out.stderr)
        );
        let core_json = hc
            .state_dir
            .join("herdr-core")
            .join(&hc.session)
            .join("core.json");
        let _ = std::fs::remove_file(&core_json);

        let start_out = hc.cmd(&["server", "start", "--json"]);
        assert!(
            start_out.status.success(),
            "isolated hc server restart failed: stdout={} stderr={}",
            String::from_utf8_lossy(&start_out.stdout),
            String::from_utf8_lossy(&start_out.stderr)
        );
        hc.arm_watchdog();
        let (core_id_b, core_pid_b, _) = parse_hc_status(&hc);
        assert_ne!(
            core_id_a, core_id_b,
            "wiping core.json must produce a distinct core.id"
        );

        let mut owner = spawn_core_watchdog_owner();
        let socket = hc.socket_path();
        let marker = hc.state_dir.join("stale-watchdog-finished");
        let script = crate::test_env::build_herdr_core_watchdog_script_with_outcome(
            &hc.hc_bin,
            &hc.state_dir,
            &hc.session,
            &socket,
            &core_id_a,
            owner.id(),
            Some(&marker),
        );
        crate::test_env::spawn_detached_herdr_core_watchdog_script(&script)
            .expect("spawn stale watchdog script");

        let _ = owner.kill();
        let _ = owner.wait();

        assert!(
            core_wait_until(10, || marker.exists()),
            "the stale watchdog must finish its core.id check"
        );
        let outcome = std::fs::read_to_string(&marker).expect("read stale watchdog outcome");
        assert_eq!(
            outcome.trim(),
            "core_id_mismatch",
            "stale watchdog must reach core.id comparison and observe mismatch, got: {outcome:?}"
        );
        assert!(
            core_pid_alive(core_pid_b) && !core_socket_refuses(&socket),
            "a watchdog armed for core.id '{core_id_a}' must not stop recreated core pid={core_pid_b} ('{core_id_b}')"
        );
    }

    /// Main-path acceptance on a real isolated `hc` instance (never the user's
    /// live Core): list/read/search through `herdr_mcp.terminal.*`, verify
    /// `core.id` + listener fingerprint + `core_ref_v1`, restart Core and prove
    /// old refs re-resolve for read with visible generation change while
    /// Core-only write verbs without a Core selector remain refused.
    #[cfg(unix)]
    #[test]
    fn core_backend_list_read_search_and_restart_reresolve_on_isolated_hc() {
        let Some(hc_bin) = resolve_hc_binary_for_test() else {
            eprintln!("SKIPPED: hc binary not installed");
            return;
        };
        let hc = IsolatedHcServer::start(hc_bin, "main");
        let run_out = hc.cmd(&[
            "run",
            "--bg",
            "--keep",
            "--json",
            "--",
            "sh",
            "-c",
            "echo B2_CORE_MARKER_ALPHA; sleep 30",
        ]);
        assert!(
            run_out.status.success(),
            "isolated hc run failed: {}",
            String::from_utf8_lossy(&run_out.stderr)
        );

        let socket_path = hc.socket_path();
        let socket_str = socket_path.to_string_lossy().into_owned();
        let config_path = hc.state_dir.join("config.json");
        let cfg = Config {
            runtime_herdr_core_socket: Some(socket_str.clone()),
            ..Default::default()
        };
        std::fs::write(&config_path, cfg.render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );

        let _env_guard = crate::test_env::lock();
        let previous_herdr_socket = std::env::var_os("HERDR_SOCKET_PATH");
        unsafe {
            std::env::set_var("HERDR_SOCKET_PATH", hc.state_dir.join("absent-tui.sock"));
        }
        struct RestoreHerdrSocket(Option<std::ffi::OsString>);
        impl Drop for RestoreHerdrSocket {
            fn drop(&mut self) {
                unsafe {
                    match self.0.take() {
                        Some(v) => std::env::set_var("HERDR_SOCKET_PATH", v),
                        None => std::env::remove_var("HERDR_SOCKET_PATH"),
                    }
                }
            }
        }
        let _restore_herdr_socket = RestoreHerdrSocket(previous_herdr_socket);

        // 1. Bare list includes built-in `core` endpoint with metadata only (no body/preview, no raw socket path).
        let listed = terminal_namespace_call(Some(&admitted), TERMINAL_LIST_METHOD, &json!({}));
        assert_eq!(listed["ok"], json!(true), "{listed}");
        assert_eq!(listed["runtime"], json!("terminal"), "{listed}");
        assert_eq!(listed["fallback_allowed"], json!(false));
        assert!(
            !listed.to_string().contains(&socket_str),
            "list output must never leak raw socket path: {listed}"
        );
        let terminals = listed["terminals"].as_array().expect("terminals array");
        assert_eq!(terminals.len(), 1, "{listed}");
        let entry = &terminals[0];
        assert_eq!(entry["backend_kind"], json!("core"));
        assert_eq!(entry["backend_instance"], json!("core"));
        assert_eq!(entry["target"], json!("core:t1"));
        assert!(
            entry.get("text").is_none()
                && entry.get("body").is_none()
                && entry.get("preview").is_none()
        );
        let core_id = entry["endpoint_identity"]
            .as_str()
            .expect("core_id")
            .to_owned();
        let old_endpoint_gen = entry["endpoint_generation"]
            .as_str()
            .expect("endpoint_generation")
            .to_owned();
        let object_gen = entry["identity"]["object_generation"]
            .as_str()
            .expect("object_generation")
            .to_owned();
        let old_ref = entry["terminal_ref"]
            .as_str()
            .expect("terminal_ref")
            .to_owned();
        assert!(old_endpoint_gen.starts_with("unix:"), "{old_endpoint_gen}");
        assert!(
            old_endpoint_gen.ends_with(&format!(":{core_id}")),
            "{old_endpoint_gen}"
        );
        assert!(old_ref.starts_with("core_ref_v1|core|"), "{old_ref}");
        assert!(
            object_gen.starts_with(&format!("{core_id}:t1:")),
            "{object_gen}"
        );

        // 2. Wait briefly for the spawned shell to print the marker, then verify read & explicit search.
        let mut read_res = Value::Null;
        let wait_until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < wait_until {
            read_res = terminal_namespace_call(
                Some(&admitted),
                TERMINAL_READ_METHOD,
                &json!({"terminal_ref": old_ref, "lines": 50}),
            );
            if read_res["text"]
                .as_str()
                .is_some_and(|t| t.contains("B2_CORE_MARKER_ALPHA"))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(read_res["ok"], json!(true), "{read_res}");
        assert_eq!(read_res["runtime"], json!("core"));
        assert_eq!(read_res["endpoint_generation_changed"], json!(false));
        assert!(
            read_res["text"]
                .as_str()
                .unwrap_or_default()
                .contains("B2_CORE_MARKER_ALPHA"),
            "{read_res}"
        );
        assert!(
            read_res["snapshot_id"]
                .as_str()
                .unwrap_or_default()
                .starts_with("core_snap_"),
            "{read_res}"
        );

        let searched = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEARCH_METHOD,
            &json!({"backend_instance": "core", "query": "B2_CORE_MARKER_ALPHA"}),
        );
        assert_eq!(searched["ok"], json!(true), "{searched}");
        assert_eq!(searched["runtime"], json!("core"));
        assert_eq!(searched["searched_panes"], json!(1));
        assert_eq!(searched["match_count"], json!(1), "{searched}");

        // 3. Restart the isolated Core: listener fingerprint changes while core.id + object_generation stay stable.
        let restart_out = hc.cmd(&["server", "restart", "--json"]);
        assert!(
            restart_out.status.success(),
            "isolated hc server restart failed: {}",
            String::from_utf8_lossy(&restart_out.stderr)
        );

        // Old `core_ref_v1` re-resolves for read and visibly reports the changed endpoint_generation.
        let reread = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_READ_METHOD,
            &json!({"terminal_ref": old_ref, "lines": 50}),
        );
        assert_eq!(reread["ok"], json!(true), "{reread}");
        assert_eq!(reread["runtime"], json!("core"));
        assert_eq!(reread["endpoint_identity"], json!(core_id));
        assert_eq!(reread["identity"]["object_generation"], json!(object_gen));
        let new_endpoint_gen = reread["endpoint_generation"]
            .as_str()
            .expect("new endpoint_generation");
        assert_ne!(
            new_endpoint_gen, old_endpoint_gen,
            "Core restart must change listener fingerprint: {reread}"
        );
        assert_eq!(
            reread["endpoint_generation_changed"],
            json!(true),
            "{reread}"
        );
        assert_eq!(
            reread["previous_endpoint_generation"],
            json!(old_endpoint_gen),
            "{reread}"
        );
        let new_ref = reread["terminal_ref"].as_str().expect("new terminal_ref");
        assert_ne!(new_ref, old_ref);
        assert!(
            reread["text"]
                .as_str()
                .unwrap_or_default()
                .contains("B2_CORE_MARKER_ALPHA"),
            "{reread}"
        );

        // Explicit expected_generation pinned to old endpoint fingerprint fails closed,
        // while object_generation still matches across restart.
        let stale_pin = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_READ_METHOD,
            &json!({"target": "core:t1", "expected_generation": old_endpoint_gen}),
        );
        assert_eq!(stale_pin["ok"], json!(false), "{stale_pin}");
        assert_eq!(stale_pin["code"], json!("stale_generation"), "{stale_pin}");

        let obj_pin = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_READ_METHOD,
            &json!({"target": "core:t1", "expected_generation": object_gen}),
        );
        assert_eq!(obj_pin["ok"], json!(true), "{obj_pin}");

        // 4. Legacy/non-runtime write verbs are refused before touching Core with
        // `write_refused`, while `terminal.run` without `backend_instance` carrying
        // `terminal_ref` fails closed with `invalid_params` before touching Core.
        // `terminal.send` with a stale core_ref_v1 (and no creation receipt / missing `if`) is
        // refused with `delivery_state: "not_delivered"`.
        for verb in [
            "herdr_mcp.terminal.write",
            "herdr_mcp.terminal.send_text",
            "herdr_mcp.terminal.send_keys",
        ] {
            let refused = terminal_namespace_call(
                Some(&admitted),
                verb,
                &json!({"terminal_ref": old_ref, "text": "nope"}),
            );
            assert_eq!(refused["ok"], json!(false), "{verb}: {refused}");
            assert_eq!(refused["code"], json!("write_refused"), "{verb}: {refused}");
            assert_eq!(refused["delivery_state"], json!("not_delivered"));
        }
        let invalid_run = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({"terminal_ref": old_ref, "text": "nope"}),
        );
        assert_eq!(invalid_run["ok"], json!(false), "{invalid_run}");
        assert_eq!(
            invalid_run["code"],
            json!("invalid_params"),
            "{invalid_run}"
        );
        assert_eq!(invalid_run["delivery_state"], json!("not_delivered"));
        let stale_send = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({"terminal_ref": old_ref, "text": "nope", "if": "idle"}),
        );
        assert_eq!(stale_send["ok"], json!(false), "{stale_send}");
        assert_eq!(
            stale_send["code"],
            json!("stale_generation"),
            "{stale_send}"
        );
        assert_eq!(stale_send["delivery_state"], json!("not_delivered"));
    }

    /// Key-failure-path & G6 isolation test:
    /// - Bare `search` reads ZERO Core bodies (both with registered Rex and with
    ///   no registered endpoints, under both `runtime.backend=tui` and `herdr-core`).
    /// - Explicit `backend_instance: "core"` reads ONLY Core.
    /// - Mixed Core + Rex + absent tmux `list` degrades partial failures cleanly.
    /// - Cross-machine, cross-backend hint conflicts, stale `core.id`/`created_ms`,
    ///   and unreachable explicit Core fail closed without leaking socket paths.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn core_backend_g6_bare_search_zero_reads_and_mixed_failure_isolation() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let base = if std::path::Path::new("/private/tmp").is_dir() {
            std::path::PathBuf::from("/private/tmp")
        } else {
            std::env::temp_dir()
        };
        let root = base.join(format!("hm-core-g6-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let core_sock = root.join("mock-core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&core_sock);

        let list_calls = Arc::new(AtomicUsize::new(0));
        let get_calls = Arc::new(AtomicUsize::new(0));
        let read_calls = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let listener = UnixListener::bind(&core_sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let thread_stop = Arc::clone(&stop);
        let t_list = Arc::clone(&list_calls);
        let t_get = Arc::clone(&get_calls);
        let t_read = Arc::clone(&read_calls);
        let core_id = "0123456789abcdef0123456789abcdef";
        let server_thread = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        loop {
                            let mut line = String::new();
                            match reader.read_line(&mut line) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    let Ok(req) = serde_json::from_str::<Value>(&line) else {
                                        break;
                                    };
                                    let id = req["id"].clone();
                                    let method = req["method"].as_str().unwrap_or_default();
                                    let reply = match method {
                                        "hello" => json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": {
                                                "generation": 1,
                                                "version": "0.1.23-mock",
                                                "core": {"id": core_id, "name": "mock-core"},
                                                "framed": false,
                                                "methods": ["hello", "server.status", "terminal.list", "terminal.get", "terminal.read"],
                                                "features": []
                                            }
                                        }),
                                        "terminal.list" => {
                                            t_list.fetch_add(1, Ordering::SeqCst);
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "result": {
                                                    "hidden_finished": 0,
                                                    "machines": [],
                                                    "terminals": [{
                                                        "address": "t1",
                                                        "created_ms": 1700000000001_u64,
                                                        "cwd": "/tmp",
                                                        "pid": 4242,
                                                        "rows": 40,
                                                        "cols": 120,
                                                        "state": "live",
                                                        "title": "mock-shell",
                                                        "turn": 0,
                                                        "reported": false,
                                                        "keep": true
                                                    }]
                                                }
                                            })
                                        }
                                        "terminal.get" => {
                                            t_get.fetch_add(1, Ordering::SeqCst);
                                            let addr =
                                                req["params"]["terminal"].as_str().unwrap_or("");
                                            if addr == "t1" {
                                                json!({
                                                    "jsonrpc": "2.0",
                                                    "id": id,
                                                    "result": {
                                                        "address": "t1",
                                                        "created_ms": 1700000000001_u64,
                                                        "cwd": "/tmp",
                                                        "pid": 4242,
                                                        "rows": 40,
                                                        "cols": 120,
                                                        "state": "live",
                                                        "title": "mock-shell",
                                                        "turn": 0,
                                                        "reported": false,
                                                        "keep": true
                                                    }
                                                })
                                            } else {
                                                json!({
                                                    "jsonrpc": "2.0",
                                                    "id": id,
                                                    "error": {
                                                        "code": -32000,
                                                        "message": "terminal not found",
                                                        "data": {"kind": "not_found"}
                                                    }
                                                })
                                            }
                                        }
                                        "terminal.read" => {
                                            t_read.fetch_add(1, Ordering::SeqCst);
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "result": {
                                                    "complete": true,
                                                    "how": "history",
                                                    "text": "CORE_SECRET_NEEDLE\nline2"
                                                }
                                            })
                                        }
                                        _ => json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "error": {"code": -32601, "message": "unknown"}
                                        }),
                                    };
                                    let _ = writeln!(stream, "{reply}");
                                    let _ = stream.flush();
                                }
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::park_timeout(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let (rex_server, rex_socket) = start_mock_rex("REX_ONLY_NEEDLE\nother").await;
        let absent_tmux = root.join("absent-tmux.sock");
        let mut mixed_terminals = TerminalsConfig::default();
        mixed_terminals.rex.insert("work".to_owned(), rex_socket);
        mixed_terminals.tmux.insert(
            "dead".to_owned(),
            absent_tmux.to_string_lossy().into_owned(),
        );
        let core_cfg = CoreEndpointConfig::Configured(core_sock.clone());

        // 1. Mixed bare list: Core + Rex succeed while absent tmux degrades to partial failure; zero Core reads.
        let mixed_list = terminal_readonly_call_with_core(
            &mixed_terminals,
            &core_cfg,
            TERMINAL_LIST_METHOD,
            &json!({}),
        );
        assert_eq!(mixed_list["ok"], json!(true), "{mixed_list}");
        assert_eq!(mixed_list["runtime"], json!("terminal"));
        assert_eq!(mixed_list["partial_failures"], json!(1), "{mixed_list}");
        assert_eq!(read_calls.load(Ordering::SeqCst), 0);
        let listed_terminals = mixed_list["terminals"].as_array().expect("terminals");
        assert!(
            listed_terminals
                .iter()
                .any(|t| t["backend_kind"] == json!("core"))
        );
        assert!(
            listed_terminals
                .iter()
                .any(|t| t["backend_kind"] == json!("rex"))
        );
        let core_entry = listed_terminals
            .iter()
            .find(|t| t["backend_kind"] == json!("core"))
            .expect("core entry");
        let core_ref = core_entry["terminal_ref"]
            .as_str()
            .expect("core_ref")
            .to_owned();

        // 2. G6: Bare search with registered Rex + absent tmux MUST read zero Core bodies and never list Core.
        let list_before_search = list_calls.load(Ordering::SeqCst);
        let bare_mixed_search = terminal_readonly_call_with_core(
            &mixed_terminals,
            &core_cfg,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "NEEDLE"}),
        );
        assert_eq!(bare_mixed_search["ok"], json!(true), "{bare_mixed_search}");
        assert_eq!(
            read_calls.load(Ordering::SeqCst),
            0,
            "bare search must read 0 Core bodies"
        );
        assert_eq!(
            list_calls.load(Ordering::SeqCst),
            list_before_search,
            "bare search must not list Core"
        );
        let bare_matches = bare_mixed_search["matches"].as_array().expect("matches");
        assert_eq!(bare_matches.len(), 1, "{bare_mixed_search}");
        assert_eq!(bare_matches[0]["backend_instance"], json!("work"));

        // 3. G6: Bare search with no registered endpoints under BOTH runtime.backend=tui and herdr-core reads 0 Core bodies.
        for backend in [
            crate::config::RuntimeBackend::Tui,
            crate::config::RuntimeBackend::HerdrCore,
        ] {
            let cfg_path = root.join(format!("cfg-{}.json", backend.as_str()));
            let cfg = Config {
                runtime_backend: backend,
                runtime_herdr_core_socket: Some(core_sock.to_string_lossy().into_owned()),
                ..Default::default()
            };
            std::fs::write(&cfg_path, cfg.render()).unwrap();
            let admitted = AdmittedBackendConfig::from_parts(
                cfg_path,
                crate::instance::InstanceId::default_instance(),
                EnvOverrides::default(),
            );
            let bare_empty = terminal_namespace_call(
                Some(&admitted),
                TERMINAL_SEARCH_METHOD,
                &json!({"query": "CORE_SECRET_NEEDLE"}),
            );
            assert_eq!(bare_empty["ok"], json!(true), "{bare_empty}");
            assert_eq!(bare_empty["searched_panes"], json!(0), "{bare_empty}");
            assert_eq!(bare_empty["incomplete"], json!(false), "{bare_empty}");
            assert_eq!(bare_empty["errors"], json!([]), "{bare_empty}");
            assert!(
                bare_empty["search_scope_note"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("terminal.list"),
                "{bare_empty}"
            );
            assert_eq!(read_calls.load(Ordering::SeqCst), 0);
        }

        // 4. Explicit Core selector reads ONLY Core.
        let explicit_core_search = terminal_readonly_call_with_core(
            &mixed_terminals,
            &core_cfg,
            TERMINAL_SEARCH_METHOD,
            &json!({"backend_instance": "core", "query": "CORE_SECRET_NEEDLE"}),
        );
        assert_eq!(
            explicit_core_search["ok"],
            json!(true),
            "{explicit_core_search}"
        );
        assert_eq!(explicit_core_search["runtime"], json!("core"));
        assert_eq!(explicit_core_search["match_count"], json!(1));
        assert_eq!(read_calls.load(Ordering::SeqCst), 1);

        // 5. Fail-closed paths: cross-machine, conflicting backend hints, stale core.id/created_ms, missing target, unreachable socket.
        let cross_machine = terminal_readonly_call_with_core(
            &mixed_terminals,
            &core_cfg,
            TERMINAL_READ_METHOD,
            &json!({"machine": "remote", "target": "core:t1"}),
        );
        assert_eq!(cross_machine["code"], json!("cross_machine_unsupported"));

        let conflict = terminal_readonly_call_with_core(
            &mixed_terminals,
            &core_cfg,
            TERMINAL_READ_METHOD,
            &json!({"target": "core:t1", "backend_instance": "work"}),
        );
        assert_eq!(conflict["code"], json!("invalid_target"), "{conflict}");

        let gen_conflict = terminal_readonly_call_with_core(
            &mixed_terminals,
            &core_cfg,
            TERMINAL_READ_METHOD,
            &json!({"target": "core:t1", "expected_generation": "tmuxgen_1_2_3_4"}),
        );
        assert_eq!(
            gen_conflict["code"],
            json!("invalid_target"),
            "{gen_conflict}"
        );

        let stale_core_id_ref = "core_ref_v1|core|ffffffffffffffffffffffffffffffff|unix:99:1:2:ffffffffffffffffffffffffffffffff|t1|1700000000001";
        let stale_id_res = terminal_readonly_call_with_core(
            &mixed_terminals,
            &core_cfg,
            TERMINAL_READ_METHOD,
            &json!({"terminal_ref": stale_core_id_ref}),
        );
        assert_eq!(
            stale_id_res["code"],
            json!("stale_generation"),
            "{stale_id_res}"
        );

        let stale_created_ref = core_ref.replace("1700000000001", "1700000099999");
        let stale_obj_res = terminal_readonly_call_with_core(
            &mixed_terminals,
            &core_cfg,
            TERMINAL_READ_METHOD,
            &json!({"terminal_ref": stale_created_ref}),
        );
        assert_eq!(
            stale_obj_res["code"],
            json!("stale_target"),
            "{stale_obj_res}"
        );

        let missing_res = terminal_readonly_call_with_core(
            &mixed_terminals,
            &core_cfg,
            TERMINAL_READ_METHOD,
            &json!({"target": "core:t999"}),
        );
        assert_eq!(
            missing_res["code"],
            json!("target_not_found"),
            "{missing_res}"
        );

        let absent_core = root.join("absent-core-endpoint.sock");
        let absent_str = absent_core.to_string_lossy().into_owned();
        let unreachable_res = terminal_readonly_call_with_core(
            &mixed_terminals,
            &CoreEndpointConfig::Configured(absent_core),
            TERMINAL_LIST_METHOD,
            &json!({"backend_instance": "core"}),
        );
        assert_eq!(unreachable_res["ok"], json!(false), "{unreachable_res}");
        assert_eq!(unreachable_res["code"], json!("herdr_core_unreachable"));
        assert_eq!(unreachable_res["runtime"], json!("core"));
        assert!(
            !unreachable_res.to_string().contains(&absent_str),
            "error must not leak raw socket path: {unreachable_res}"
        );

        assert_eq!(
            read_calls.load(Ordering::SeqCst),
            1,
            "failed paths must not trigger extra Core reads"
        );
        stop.store(true, Ordering::SeqCst);
        server_thread.thread().unpark();
        let _ = server_thread.join();
        drop(rex_server);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    fn resolve_herdr_binary_for_test() -> Option<std::path::PathBuf> {
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                let candidate = dir.join("herdr");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            let candidate = std::path::PathBuf::from(home).join(".local/bin/herdr");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    #[cfg(unix)]
    struct IsolatedHerdrTuiServer {
        herdr_bin: std::path::PathBuf,
        root_dir: std::path::PathBuf,
        socket_path: std::path::PathBuf,
        workspace_dir: std::path::PathBuf,
        child: Option<std::process::Child>,
    }

    #[cfg(unix)]
    impl IsolatedHerdrTuiServer {
        fn new(herdr_bin: std::path::PathBuf, label: &str) -> Self {
            let base = std::env::var_os("TMPDIR")
                .map(std::path::PathBuf::from)
                .filter(|p| p.is_dir())
                .unwrap_or_else(|| {
                    if std::path::Path::new("/private/tmp").is_dir() {
                        std::path::PathBuf::from("/private/tmp")
                    } else {
                        std::env::temp_dir()
                    }
                });
            let root_dir = base.join(format!("hm-tui-{}-{label}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root_dir);
            let herdr_dir = root_dir.join("herdr");
            let workspace_dir = root_dir.join("ws");
            std::fs::create_dir_all(&herdr_dir).unwrap();
            std::fs::create_dir_all(&workspace_dir).unwrap();
            let socket_path = herdr_dir.join("herdr.sock");
            let mut server = Self {
                herdr_bin,
                root_dir,
                socket_path,
                workspace_dir,
                child: None,
            };
            server.start_daemon();
            server
        }

        fn start_daemon(&mut self) {
            let _ = std::fs::remove_file(&self.socket_path);
            let log_file = std::fs::File::create(self.root_dir.join("server.log")).unwrap();
            let log_err = log_file.try_clone().unwrap();
            let child = std::process::Command::new(&self.herdr_bin)
                .env("XDG_CONFIG_HOME", &self.root_dir)
                .env("HERDR_SOCKET_PATH", &self.socket_path)
                .arg("server")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::from(log_file))
                .stderr(std::process::Stdio::from(log_err))
                .spawn()
                .expect("spawn isolated herdr server");
            self.child = Some(child);

            let client = crate::herdr::HerdrClient::new(&self.socket_path);
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut ready = false;
            while Instant::now() < deadline {
                if self.socket_path.exists()
                    && client
                        .call_with_timeout("ping", json!({}), Duration::from_millis(500))
                        .is_ok()
                {
                    ready = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            assert!(
                ready,
                "isolated herdr server did not become ready at {}",
                self.socket_path.display()
            );

            let ws_out = std::process::Command::new(&self.herdr_bin)
                .env("XDG_CONFIG_HOME", &self.root_dir)
                .env("HERDR_SOCKET_PATH", &self.socket_path)
                .args([
                    "workspace",
                    "create",
                    "--cwd",
                    self.workspace_dir.to_str().unwrap(),
                    "--label",
                    "b3",
                    "--focus",
                ])
                .output()
                .expect("create isolated herdr workspace");
            assert!(
                ws_out.status.success(),
                "isolated herdr workspace create failed: {}",
                String::from_utf8_lossy(&ws_out.stderr)
            );
        }

        fn stop_daemon(&mut self) {
            if let Some(mut child) = self.child.take() {
                let pid = child.id() as libc::pid_t;
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
                let deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                if matches!(child.try_wait(), Ok(None)) {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
            let _ = std::fs::remove_file(&self.socket_path);
        }

        fn restart_daemon(&mut self) {
            self.stop_daemon();
            self.start_daemon();
        }

        fn send_marker(&self, pane_id: &str, marker: &str) {
            let client = crate::herdr::HerdrClient::new(&self.socket_path);
            client
                .call_with_timeout(
                    "pane.send_input",
                    json!({"pane_id": pane_id, "text": format!("echo {marker}\n")}),
                    Duration::from_secs(3),
                )
                .expect("send marker to isolated herdr pane");
        }
    }

    #[cfg(unix)]
    impl Drop for IsolatedHerdrTuiServer {
        fn drop(&mut self) {
            self.stop_daemon();
            let _ = std::fs::remove_dir_all(&self.root_dir);
        }
    }

    /// Main-path acceptance on a real isolated Herdr TUI (`herdr server`, never
    /// the user's live server): list/read/search through `herdr_mcp.terminal.*`,
    /// verify socket-hash `endpoint_identity` + peer-PID/dev/ino
    /// `endpoint_generation` + `tui_ref_v1`, verify `runtime.backend=herdr-core`
    /// still reads TUI, restart the server and prove old refs re-resolve for
    /// read with visible generation change while write verbs remain refused.
    #[cfg(unix)]
    #[test]
    fn tui_backend_list_read_search_and_restart_reresolve_on_isolated_herdr() {
        let Some(herdr_bin) = resolve_herdr_binary_for_test() else {
            eprintln!("SKIPPED: herdr binary not installed");
            return;
        };
        let _env_guard = crate::test_env::lock();
        let mut tui = IsolatedHerdrTuiServer::new(herdr_bin, "main");
        tui.send_marker("w1:p1", "B3_TUI_MARKER_ALPHA");

        let socket_str = tui.socket_path.to_string_lossy().into_owned();
        let expected_ep_id = tui_terminal::endpoint_identity_for_socket(&socket_str);
        let previous_herdr_socket = std::env::var_os("HERDR_SOCKET_PATH");
        unsafe {
            std::env::set_var("HERDR_SOCKET_PATH", &tui.socket_path);
        }
        struct RestoreHerdrSocket(Option<std::ffi::OsString>);
        impl Drop for RestoreHerdrSocket {
            fn drop(&mut self) {
                unsafe {
                    match self.0.take() {
                        Some(v) => std::env::set_var("HERDR_SOCKET_PATH", v),
                        None => std::env::remove_var("HERDR_SOCKET_PATH"),
                    }
                }
            }
        }
        let _restore_herdr_socket = RestoreHerdrSocket(previous_herdr_socket);

        let config_path = tui.root_dir.join("config.json");
        let cfg = Config {
            runtime_backend: crate::config::RuntimeBackend::HerdrCore,
            runtime_herdr_core_socket: Some(
                tui.root_dir
                    .join("absent-core.sock")
                    .to_string_lossy()
                    .into_owned(),
            ),
            ..Default::default()
        };
        std::fs::write(&config_path, cfg.render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );

        // 1. Bare list includes built-in `tui` endpoint with metadata only (no body/preview, no raw socket path),
        //    even when `runtime.backend = herdr-core`.
        let listed = terminal_namespace_call(Some(&admitted), TERMINAL_LIST_METHOD, &json!({}));
        assert_eq!(listed["ok"], json!(true), "{listed}");
        assert_eq!(listed["runtime"], json!("terminal"), "{listed}");
        assert_eq!(listed["fallback_allowed"], json!(false));
        assert!(
            !listed.to_string().contains(&socket_str),
            "list output must never leak raw socket path: {listed}"
        );
        let terminals = listed["terminals"].as_array().expect("terminals array");
        assert_eq!(terminals.len(), 1, "{listed}");
        let entry = &terminals[0];
        assert_eq!(entry["backend_kind"], json!("tui"));
        assert_eq!(entry["backend_instance"], json!("tui"));
        assert_eq!(entry["target"], json!("tui:w1:p1"));
        assert_eq!(entry["endpoint_identity"], json!(expected_ep_id));
        assert_eq!(entry["generation_established"], json!(true));
        assert!(
            entry.get("text").is_none()
                && entry.get("body").is_none()
                && entry.get("preview").is_none()
                && entry.get("content").is_none()
        );
        let old_endpoint_gen = entry["endpoint_generation"]
            .as_str()
            .expect("endpoint_generation")
            .to_owned();
        let object_gen = entry["identity"]["object_generation"]
            .as_str()
            .expect("object_generation")
            .to_owned();
        let old_ref = entry["terminal_ref"]
            .as_str()
            .expect("terminal_ref")
            .to_owned();
        assert!(
            old_endpoint_gen.starts_with("tuigen_"),
            "{old_endpoint_gen}"
        );
        assert!(
            old_ref.starts_with(&format!("tui_ref_v1|tui|{expected_ep_id}|")),
            "{old_ref}"
        );
        assert!(
            object_gen.starts_with(&format!("{old_endpoint_gen}:w1:p1")),
            "{object_gen}"
        );

        // 2. Wait briefly for shell to print marker, then verify read via tui_ref_v1 and explicit search.
        let mut read_res = Value::Null;
        let wait_until = Instant::now() + Duration::from_secs(4);
        while Instant::now() < wait_until {
            read_res = terminal_namespace_call(
                Some(&admitted),
                TERMINAL_READ_METHOD,
                &json!({"terminal_ref": old_ref, "source": "history", "lines": 50}),
            );
            if read_res["text"]
                .as_str()
                .is_some_and(|t| t.contains("B3_TUI_MARKER_ALPHA"))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(read_res["ok"], json!(true), "{read_res}");
        assert_eq!(read_res["runtime"], json!("tui"));
        assert_eq!(read_res["endpoint_generation_changed"], json!(false));
        assert_eq!(read_res["generation_established"], json!(true));
        assert_eq!(read_res["requested_source"], json!("history"));
        assert_eq!(read_res["captured_source"], json!("recent"));
        assert!(
            read_res["text"]
                .as_str()
                .unwrap_or_default()
                .contains("B3_TUI_MARKER_ALPHA"),
            "{read_res}"
        );
        assert!(
            read_res["snapshot_id"]
                .as_str()
                .unwrap_or_default()
                .starts_with("tui_snap_"),
            "{read_res}"
        );

        let searched = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEARCH_METHOD,
            &json!({"backend_instance": "tui", "source": "history", "query": "B3_TUI_MARKER_ALPHA"}),
        );
        assert_eq!(searched["ok"], json!(true), "{searched}");
        assert_eq!(searched["runtime"], json!("tui"));
        assert_eq!(searched["searched_panes"], json!(1));
        assert!(
            searched["match_count"].as_u64().unwrap_or(0) >= 1,
            "{searched}"
        );

        // 3. Restart the isolated Herdr TUI server: peer PID + socket inode change.
        tui.restart_daemon();
        tui.send_marker("w1:p1", "B3_TUI_MARKER_BETA");

        let mut reread = Value::Null;
        let wait_until = Instant::now() + Duration::from_secs(4);
        while Instant::now() < wait_until {
            reread = terminal_namespace_call(
                Some(&admitted),
                TERMINAL_READ_METHOD,
                &json!({"terminal_ref": old_ref, "source": "history", "lines": 50}),
            );
            if reread["text"]
                .as_str()
                .is_some_and(|t| t.contains("B3_TUI_MARKER_BETA"))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(reread["ok"], json!(true), "{reread}");
        assert_eq!(reread["runtime"], json!("tui"));
        assert_eq!(reread["endpoint_identity"], json!(expected_ep_id));
        let new_endpoint_gen = reread["endpoint_generation"]
            .as_str()
            .expect("new endpoint_generation");
        assert_ne!(
            new_endpoint_gen, old_endpoint_gen,
            "Herdr TUI restart must change endpoint_generation: {reread}"
        );
        assert_eq!(
            reread["endpoint_generation_changed"],
            json!(true),
            "{reread}"
        );
        assert_eq!(
            reread["previous_endpoint_generation"],
            json!(old_endpoint_gen),
            "{reread}"
        );
        let new_ref = reread["terminal_ref"].as_str().expect("new terminal_ref");
        assert_ne!(new_ref, old_ref);
        assert!(
            reread["text"]
                .as_str()
                .unwrap_or_default()
                .contains("B3_TUI_MARKER_BETA"),
            "{reread}"
        );

        // Explicit expected_generation pinned to old server generation fails closed.
        let stale_pin = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_READ_METHOD,
            &json!({"target": "tui:w1:p1", "expected_generation": old_endpoint_gen}),
        );
        assert_eq!(stale_pin["ok"], json!(false), "{stale_pin}");
        assert_eq!(stale_pin["code"], json!("stale_generation"), "{stale_pin}");

        // 4. Unknown and legacy aliases remain refused; unified TUI writes
        // are accepted only after a runtime creation receipt is present.
        for verb in ["herdr_mcp.terminal.write", "herdr_mcp.terminal.send_text"] {
            let refused = terminal_namespace_call(
                Some(&admitted),
                verb,
                &json!({"terminal_ref": old_ref, "text": "nope"}),
            );
            assert_eq!(refused["ok"], json!(false), "{verb}: {refused}");
            assert_eq!(refused["code"], json!("write_refused"), "{verb}: {refused}");
            assert_eq!(refused["delivery_state"], json!("not_delivered"));
        }
        let missing_receipt = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({"terminal_ref": old_ref, "text": "nope"}),
        );
        assert_eq!(missing_receipt["code"], json!("creation_receipt_missing"));
        assert_eq!(missing_receipt["delivery_state"], json!("not_delivered"));
    }

    #[cfg(unix)]
    #[test]
    fn tui_write_main_path_and_replaced_pane_fence_have_zero_replacement_writes() {
        use crate::hm::tests::fake_endpoints::{FakeTuiServer, FakeTuiState, sample_tui_pane};

        let _env_guard = crate::test_env::lock();
        let root = std::env::temp_dir().join(format!(
            "hm-tui-write-{}-{}",
            std::process::id(),
            now_epoch_ms_i64()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let socket_path = root.join("tui.sock");
        let staging_path = root.join("tui.sock.next");
        let _socket_guard = crate::test_env::TempUnixSocketGuard::file(&socket_path);
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        let _socket_env = RestoreEnvVar::set("HERDR_SOCKET_PATH", &socket_path);

        let fake = FakeTuiServer::start(
            &socket_path,
            FakeTuiState {
                panes: vec![sample_tui_pane("term_owned")],
                read_text_by_pane: Vec::new(),
            },
        );
        let config_path = root.join("config.json");
        let config = Config {
            runtime_backend: crate::config::RuntimeBackend::Tui,
            ..Default::default()
        };
        std::fs::write(&config_path, config.render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );

        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "tui",
                "workspace_id": "w1",
                "argv": ["/bin/echo", "owned"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(
            created["ok"],
            json!(false),
            "accepted writes settle ok=false: {created}"
        );
        assert_eq!(created["code"], json!("delivery_accepted"), "{created}");
        assert_eq!(created["delivery_state"], json!("accepted"), "{created}");
        let terminal_ref = created["creation_receipt_op_id"]
            .as_str()
            .expect("creation receipt op id");
        assert!(terminal_ref.starts_with("tui_run_"), "{created}");

        let receipt = crate::state_store::StateStore::open_in_dir(&state_dir, "state.db")
            .unwrap()
            .operation_ledgers_by_phase(TUI_CREATION_RECEIPT_KIND, "active")
            .unwrap()
            .into_iter()
            .next()
            .expect("TUI creation receipt");
        let receipt_json: Value =
            serde_json::from_str(receipt.result_json.as_deref().unwrap()).unwrap();
        let owned_ref = tui_terminal::resolve_single_pane(
            &socket_path,
            &serde_json::from_value(json!({"target": "tui:w1:p1"})).unwrap(),
            Instant::now() + TERMINAL_OVERALL_DEADLINE,
        )
        .unwrap()
        .record
        .terminal_ref(&tui_terminal::TuiEndpointInfo {
            endpoint_identity: tui_terminal::endpoint_identity_for_path(&socket_path),
            endpoint_generation: receipt_json["endpoint_generation"]
                .as_str()
                .map(str::to_owned),
            version: None,
            protocol: None,
        });
        assert_ne!(terminal_ref, owned_ref);

        for (method, params) in [
            (
                TERMINAL_SEND_METHOD,
                json!({"terminal_ref": owned_ref, "text": "owned"}),
            ),
            (
                TERMINAL_KEYS_METHOD,
                json!({"terminal_ref": owned_ref, "keys": ["enter"]}),
            ),
            (TERMINAL_KILL_METHOD, json!({"terminal_ref": owned_ref})),
        ] {
            let response = terminal_namespace_call(Some(&admitted), method, &params);
            assert_eq!(
                response["code"],
                json!("delivery_accepted"),
                "{method}: {response}"
            );
            assert_eq!(
                response["delivery_state"],
                json!("accepted"),
                "{method}: {response}"
            );
        }
        let writes_before_replacement = fake.write_rpc_count();
        assert_eq!(writes_before_replacement, 4, "run + send + keys + kill");

        drop(fake);
        let replacement = FakeTuiServer::start_replacing(
            &socket_path,
            &staging_path,
            FakeTuiState {
                panes: vec![sample_tui_pane("term_replaced")],
                read_text_by_pane: Vec::new(),
            },
        );
        for (method, params) in [
            (
                TERMINAL_SEND_METHOD,
                json!({"terminal_ref": owned_ref, "text": "must-not-land"}),
            ),
            (
                TERMINAL_KEYS_METHOD,
                json!({"terminal_ref": owned_ref, "keys": ["enter"]}),
            ),
            (TERMINAL_KILL_METHOD, json!({"terminal_ref": owned_ref})),
        ] {
            let response = terminal_namespace_call(Some(&admitted), method, &params);
            assert_eq!(response["ok"], json!(false), "{method}: {response}");
            assert_eq!(
                response["delivery_state"],
                json!("not_delivered"),
                "{method}: {response}"
            );
            assert_eq!(
                response["code"],
                json!("creation_receipt_missing"),
                "{method}: {response}"
            );
        }
        assert_eq!(
            replacement.write_rpc_count(),
            0,
            "replacement pane must receive zero write RPCs"
        );
        drop(replacement);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Key-failure-path & G6 isolation test for built-in Herdr TUI:
    /// - Bare `search` reads ZERO TUI bodies (both with registered Rex and with
    ///   no registered endpoints, under both `runtime.backend=tui` and `herdr-core`).
    /// - Explicit `backend_instance: "tui"` reads ONLY TUI.
    /// - Bare pane IDs (`w1:p1`), agent names (`tui:claude`), and `@role`
    ///   selectors (`tui:@planner`, `@planner`) are rejected as non-identity.
    /// - Cross-machine, cross-backend hint conflicts, mismatched socket identity,
    ///   same-generation `terminal_id` replacement, unestablished generation
    ///   (`tuigen_unknown` re-resolves for read, fails `expected_generation`,
    ///   refuses writes), missing pane, and unreachable explicit TUI fail closed
    ///   without leaking raw socket paths.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn tui_backend_g6_bare_search_zero_reads_and_failure_isolation() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let _env_guard = crate::test_env::lock();
        let base = std::env::var_os("TMPDIR")
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| {
                if std::path::Path::new("/private/tmp").is_dir() {
                    std::path::PathBuf::from("/private/tmp")
                } else {
                    std::env::temp_dir()
                }
            });
        let root = base.join(format!("hm-tui-g6-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let tui_sock = root.join("mock-tui.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&tui_sock);

        let list_calls = Arc::new(AtomicUsize::new(0));
        let get_calls = Arc::new(AtomicUsize::new(0));
        let read_calls = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let listener = UnixListener::bind(&tui_sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let thread_stop = Arc::clone(&stop);
        let t_list = Arc::clone(&list_calls);
        let t_get = Arc::clone(&get_calls);
        let t_read = Arc::clone(&read_calls);
        let server_thread = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        if reader.read_line(&mut line).is_ok()
                            && let Ok(req) = serde_json::from_str::<Value>(&line)
                        {
                            let id = req["id"].clone();
                            let method = req["method"].as_str().unwrap_or_default();
                            let reply = match method {
                                "ping" => json!({
                                    "id": id,
                                    "result": {
                                        "type": "pong",
                                        "version": "0.9.5-mock",
                                        "protocol": 22,
                                        "capabilities": {}
                                    }
                                }),
                                "pane.list" => {
                                    t_list.fetch_add(1, Ordering::SeqCst);
                                    json!({
                                        "id": id,
                                        "result": {
                                            "type": "pane_list",
                                            "panes": [{
                                                "pane_id": "w1:p1",
                                                "terminal_id": "term_mock_1",
                                                "workspace_id": "w1",
                                                "tab_id": "w1:t1",
                                                "focused": true,
                                                "cwd": "/tmp",
                                                "foreground_cwd": "/tmp",
                                                "agent_status": "idle",
                                                "scroll": {"viewport_rows": 40},
                                                "revision": 3
                                            }]
                                        }
                                    })
                                }
                                "pane.get" => {
                                    t_get.fetch_add(1, Ordering::SeqCst);
                                    let pane_id =
                                        req["params"]["pane_id"].as_str().unwrap_or_default();
                                    if pane_id == "w1:p1" {
                                        json!({
                                            "id": id,
                                            "result": {
                                                "type": "pane_info",
                                                "pane": {
                                                    "pane_id": "w1:p1",
                                                    "terminal_id": "term_mock_1",
                                                    "workspace_id": "w1",
                                                    "tab_id": "w1:t1",
                                                    "focused": true,
                                                    "cwd": "/tmp",
                                                    "foreground_cwd": "/tmp",
                                                    "agent_status": "idle",
                                                    "scroll": {"viewport_rows": 40},
                                                    "revision": 3
                                                }
                                            }
                                        })
                                    } else {
                                        json!({
                                            "id": id,
                                            "error": {
                                                "code": "pane_not_found",
                                                "message": format!("pane {pane_id} not found")
                                            }
                                        })
                                    }
                                }
                                "pane.read" => {
                                    t_read.fetch_add(1, Ordering::SeqCst);
                                    let pane_id =
                                        req["params"]["pane_id"].as_str().unwrap_or_default();
                                    let src = req["params"]["source"].as_str().unwrap_or("visible");
                                    if pane_id == "w1:p1" {
                                        json!({
                                            "id": id,
                                            "result": {
                                                "type": "pane_read",
                                                "read": {
                                                    "pane_id": "w1:p1",
                                                    "workspace_id": "w1",
                                                    "tab_id": "w1:t1",
                                                    "source": src,
                                                    "format": "text",
                                                    "text": "TUI_SECRET_NEEDLE\nline2",
                                                    "revision": 3,
                                                    "truncated": false
                                                }
                                            }
                                        })
                                    } else {
                                        json!({
                                            "id": id,
                                            "error": {
                                                "code": "pane_not_found",
                                                "message": format!("pane {pane_id} not found")
                                            }
                                        })
                                    }
                                }
                                _ => json!({
                                    "id": id,
                                    "error": {"code": "unknown_method", "message": "unknown"}
                                }),
                            };
                            let _ = writeln!(stream, "{reply}");
                            let _ = stream.flush();
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::park_timeout(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let (rex_server, rex_socket) = start_mock_rex("REX_ONLY_NEEDLE\nother").await;
        let absent_tmux = root.join("absent-tmux.sock");
        let absent_core = root.join("absent-core.sock");
        let mut mixed_terminals = TerminalsConfig::default();
        mixed_terminals.rex.insert("work".to_owned(), rex_socket);
        mixed_terminals.tmux.insert(
            "dead".to_owned(),
            absent_tmux.to_string_lossy().into_owned(),
        );
        let core_cfg = CoreEndpointConfig::Configured(absent_core.clone());
        let tui_cfg = TuiEndpointConfig::Configured(tui_sock.clone());

        // 1. Mixed bare list: TUI + Rex succeed while absent tmux + absent Core degrade; zero TUI reads.
        let mixed_list = terminal_readonly_call_with_builtins(
            &mixed_terminals,
            &core_cfg,
            &tui_cfg,
            TERMINAL_LIST_METHOD,
            &json!({}),
        );
        assert_eq!(mixed_list["ok"], json!(true), "{mixed_list}");
        assert_eq!(mixed_list["runtime"], json!("terminal"));
        assert_eq!(mixed_list["partial_failures"], json!(2), "{mixed_list}");
        assert_eq!(read_calls.load(Ordering::SeqCst), 0);
        let listed_terminals = mixed_list["terminals"].as_array().expect("terminals");
        let tui_entry = listed_terminals
            .iter()
            .find(|t| t["backend_kind"] == json!("tui"))
            .expect("tui entry");
        assert!(
            listed_terminals
                .iter()
                .any(|t| t["backend_kind"] == json!("rex"))
        );
        let tui_ref = tui_entry["terminal_ref"]
            .as_str()
            .expect("tui_ref")
            .to_owned();
        let tui_ep = tui_entry["endpoint_identity"]
            .as_str()
            .expect("tui_ep")
            .to_owned();

        // 2. G6: Bare search with registered Rex + absent tmux MUST read zero TUI bodies and never list TUI.
        let list_before_search = list_calls.load(Ordering::SeqCst);
        let bare_mixed_search = terminal_readonly_call_with_builtins(
            &mixed_terminals,
            &core_cfg,
            &tui_cfg,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "NEEDLE"}),
        );
        assert_eq!(bare_mixed_search["ok"], json!(true), "{bare_mixed_search}");
        assert_eq!(
            read_calls.load(Ordering::SeqCst),
            0,
            "bare search must read 0 TUI bodies"
        );
        assert_eq!(
            list_calls.load(Ordering::SeqCst),
            list_before_search,
            "bare search must not list TUI"
        );
        let bare_matches = bare_mixed_search["matches"].as_array().expect("matches");
        assert_eq!(bare_matches.len(), 1, "{bare_mixed_search}");
        assert_eq!(bare_matches[0]["backend_instance"], json!("work"));

        // 3. G6: Bare search with no registered endpoints under BOTH runtime.backend=tui and herdr-core reads 0 TUI bodies.
        let previous_herdr_socket = std::env::var_os("HERDR_SOCKET_PATH");
        unsafe {
            std::env::set_var("HERDR_SOCKET_PATH", &tui_sock);
        }
        struct RestoreHerdrSocket(Option<std::ffi::OsString>);
        impl Drop for RestoreHerdrSocket {
            fn drop(&mut self) {
                unsafe {
                    match self.0.take() {
                        Some(v) => std::env::set_var("HERDR_SOCKET_PATH", v),
                        None => std::env::remove_var("HERDR_SOCKET_PATH"),
                    }
                }
            }
        }
        let _restore_herdr_socket = RestoreHerdrSocket(previous_herdr_socket);

        for backend in [
            crate::config::RuntimeBackend::Tui,
            crate::config::RuntimeBackend::HerdrCore,
        ] {
            let cfg_path = root.join(format!("cfg-{}.json", backend.as_str()));
            let cfg = Config {
                runtime_backend: backend,
                runtime_herdr_core_socket: Some(absent_core.to_string_lossy().into_owned()),
                ..Default::default()
            };
            std::fs::write(&cfg_path, cfg.render()).unwrap();
            let admitted = AdmittedBackendConfig::from_parts(
                cfg_path,
                crate::instance::InstanceId::default_instance(),
                EnvOverrides::default(),
            );
            let bare_empty = terminal_namespace_call(
                Some(&admitted),
                TERMINAL_SEARCH_METHOD,
                &json!({"query": "TUI_SECRET_NEEDLE"}),
            );
            assert_eq!(bare_empty["ok"], json!(true), "{bare_empty}");
            assert_eq!(bare_empty["searched_panes"], json!(0), "{bare_empty}");
            assert_eq!(bare_empty["incomplete"], json!(false), "{bare_empty}");
            assert_eq!(bare_empty["errors"], json!([]), "{bare_empty}");
            assert!(
                bare_empty["search_scope_note"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("terminal.list"),
                "{bare_empty}"
            );
            assert_eq!(read_calls.load(Ordering::SeqCst), 0);
        }

        // 4. Explicit TUI selector reads ONLY TUI.
        let explicit_tui_search = terminal_readonly_call_with_builtins(
            &mixed_terminals,
            &core_cfg,
            &tui_cfg,
            TERMINAL_SEARCH_METHOD,
            &json!({"backend_instance": "tui", "query": "TUI_SECRET_NEEDLE"}),
        );
        assert_eq!(
            explicit_tui_search["ok"],
            json!(true),
            "{explicit_tui_search}"
        );
        assert_eq!(explicit_tui_search["runtime"], json!("tui"));
        assert_eq!(explicit_tui_search["match_count"], json!(1));
        assert_eq!(read_calls.load(Ordering::SeqCst), 1);

        // 5. Unestablished-generation ref (`tuigen_unknown`) re-resolves for read,
        //    fails strict expected_generation, and writes are refused.
        let unknown_gen_ref = format!("tui_ref_v1|tui|{tui_ep}|tuigen_unknown|w1:p1|none");
        let reresolved = terminal_readonly_call_with_builtins(
            &mixed_terminals,
            &core_cfg,
            &tui_cfg,
            TERMINAL_READ_METHOD,
            &json!({"terminal_ref": unknown_gen_ref}),
        );
        assert_eq!(reresolved["ok"], json!(true), "{reresolved}");
        assert_eq!(reresolved["endpoint_generation_changed"], json!(true));
        assert_eq!(read_calls.load(Ordering::SeqCst), 2);

        let pin_unknown = terminal_readonly_call_with_builtins(
            &mixed_terminals,
            &core_cfg,
            &tui_cfg,
            TERMINAL_READ_METHOD,
            &json!({"target": "tui:w1:p1", "expected_generation": "tuigen_unknown"}),
        );
        assert_eq!(
            pin_unknown["code"],
            json!("stale_generation"),
            "{pin_unknown}"
        );

        // 6. Fail-closed paths: bare IDs, agent names, @roles, cross-machine,
        //    hint conflicts, wrong socket identity, same-gen terminal_id swap,
        //    missing targets, and unreachable explicit TUI.
        for rejected_target in ["w1:p1", "tui:claude", "tui:@planner", "@planner", "claude"] {
            let res = terminal_readonly_call_with_builtins(
                &mixed_terminals,
                &core_cfg,
                &tui_cfg,
                TERMINAL_READ_METHOD,
                &json!({"target": rejected_target}),
            );
            assert_eq!(
                res["code"],
                json!("invalid_target"),
                "{rejected_target}: {res}"
            );
        }

        let cross_machine = terminal_readonly_call_with_builtins(
            &mixed_terminals,
            &core_cfg,
            &tui_cfg,
            TERMINAL_READ_METHOD,
            &json!({"machine": "remote", "target": "tui:w1:p1"}),
        );
        assert_eq!(cross_machine["code"], json!("cross_machine_unsupported"));

        let conflict = terminal_readonly_call_with_builtins(
            &mixed_terminals,
            &core_cfg,
            &tui_cfg,
            TERMINAL_READ_METHOD,
            &json!({"target": "tui:w1:p1", "backend_instance": "work"}),
        );
        assert_eq!(conflict["code"], json!("invalid_target"), "{conflict}");

        let gen_conflict = terminal_readonly_call_with_builtins(
            &mixed_terminals,
            &core_cfg,
            &tui_cfg,
            TERMINAL_READ_METHOD,
            &json!({"target": "tui:w1:p1", "expected_generation": "tmuxgen_1_2_3_4"}),
        );
        assert_eq!(
            gen_conflict["code"],
            json!("invalid_target"),
            "{gen_conflict}"
        );

        let wrong_ep_ref = "tui_ref_v1|tui|tui_ep_0000000000000000|tuigen_99_1_2|w1:p1|term_mock_1";
        let wrong_ep_res = terminal_readonly_call_with_builtins(
            &mixed_terminals,
            &core_cfg,
            &tui_cfg,
            TERMINAL_READ_METHOD,
            &json!({"terminal_ref": wrong_ep_ref}),
        );
        assert_eq!(
            wrong_ep_res["code"],
            json!("stale_generation"),
            "{wrong_ep_res}"
        );

        let swapped_tid_ref = tui_ref.replace("term_mock_1", "term_mock_replaced");
        let swapped_tid_res = terminal_readonly_call_with_builtins(
            &mixed_terminals,
            &core_cfg,
            &tui_cfg,
            TERMINAL_READ_METHOD,
            &json!({"terminal_ref": swapped_tid_ref}),
        );
        assert_eq!(
            swapped_tid_res["code"],
            json!("stale_target"),
            "{swapped_tid_res}"
        );

        let missing_target = terminal_readonly_call_with_builtins(
            &mixed_terminals,
            &core_cfg,
            &tui_cfg,
            TERMINAL_READ_METHOD,
            &json!({"target": "tui:w99:p99"}),
        );
        assert_eq!(
            missing_target["code"],
            json!("target_not_found"),
            "{missing_target}"
        );

        let missing_ref = tui_ref.replace("w1:p1", "w99:p99");
        let missing_ref_res = terminal_readonly_call_with_builtins(
            &mixed_terminals,
            &core_cfg,
            &tui_cfg,
            TERMINAL_READ_METHOD,
            &json!({"terminal_ref": missing_ref}),
        );
        // A pane positively absent within the verified same server generation
        // is confirmed removal, not a generation gap.
        assert_eq!(
            missing_ref_res["code"],
            json!("target_not_found"),
            "{missing_ref_res}"
        );

        let absent_tui = root.join("absent-tui-endpoint.sock");
        let absent_str = absent_tui.to_string_lossy().into_owned();
        let unreachable_res = terminal_readonly_call_with_builtins(
            &mixed_terminals,
            &core_cfg,
            &TuiEndpointConfig::Configured(absent_tui),
            TERMINAL_LIST_METHOD,
            &json!({"backend_instance": "tui"}),
        );
        assert_eq!(unreachable_res["ok"], json!(false), "{unreachable_res}");
        assert_eq!(unreachable_res["code"], json!("herdr_tui_unreachable"));
        assert_eq!(unreachable_res["runtime"], json!("tui"));
        assert!(
            !unreachable_res.to_string().contains(&absent_str),
            "error must not leak raw socket path: {unreachable_res}"
        );

        assert_eq!(
            read_calls.load(Ordering::SeqCst),
            2,
            "failed paths must not trigger extra TUI reads"
        );
        stop.store(true, Ordering::SeqCst);
        server_thread.thread().unpark();
        let _ = server_thread.join();
        drop(rex_server);
        let _ = std::fs::remove_dir_all(&root);
    }

    // -----------------------------------------------------------------------
    // 1.5 Slice B4: Core write acceptance tests (isolated hc only)
    // -----------------------------------------------------------------------

    #[cfg(unix)]
    struct RestoreEnvVar {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    #[cfg(unix)]
    impl RestoreEnvVar {
        fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            let previous = std::env::var_os(key);
            unsafe {
                std::env::set_var(key, value);
            }
            Self { key, previous }
        }
    }

    #[cfg(unix)]
    impl Drop for RestoreEnvVar {
        fn drop(&mut self) {
            unsafe {
                match self.previous.take() {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    #[cfg(unix)]
    fn b4_admitted_for_hc(hc: &IsolatedHcServer) -> (AdmittedBackendConfig, std::path::PathBuf) {
        let socket_str = hc.socket_path().to_string_lossy().into_owned();
        let config_path = hc.state_dir.join("config.json");
        let cfg = Config {
            runtime_herdr_core_socket: Some(socket_str),
            ..Default::default()
        };
        std::fs::write(&config_path, cfg.render()).unwrap();
        let state_dir = hc.state_dir.join("mcp-state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );
        (admitted, state_dir)
    }

    #[cfg(unix)]
    fn wait_core_terminal_status(
        admitted: &AdmittedBackendConfig,
        address: &str,
        expected_status: &str,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let listed = terminal_namespace_call(
                Some(admitted),
                TERMINAL_LIST_METHOD,
                &json!({"backend_instance": "core"}),
            );
            if let Some(items) = listed["terminals"].as_array()
                && items.iter().any(|item| {
                    item["address"].as_str() == Some(address)
                        && item["reported"].as_bool() == Some(true)
                        && item["status"].as_str() == Some(expected_status)
                })
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out waiting for core:{address} to report OSC 7501 status={expected_status}");
    }

    #[cfg(unix)]
    fn read_core_text(admitted: &AdmittedBackendConfig, target: &str) -> String {
        let resp = terminal_namespace_call(
            Some(admitted),
            TERMINAL_READ_METHOD,
            &json!({"target": target, "lines": 200}),
        );
        assert_eq!(resp["ok"], json!(true), "read failed: {resp}");
        resp["text"].as_str().unwrap_or_default().to_owned()
    }

    #[cfg(unix)]
    fn get_core_turn(admitted: &AdmittedBackendConfig, address: &str) -> Option<u64> {
        let listed = terminal_namespace_call(
            Some(admitted),
            TERMINAL_LIST_METHOD,
            &json!({"backend_instance": "core"}),
        );
        listed["terminals"].as_array().and_then(|items| {
            items
                .iter()
                .find(|item| item["address"].as_str() == Some(address))
                .and_then(|item| item["turn"].as_u64())
        })
    }

    /// Core ①: on real isolated `hc`, `terminal.send` with `if` under state flip
    /// and concurrency never types when status mismatches (verified by readback).
    #[cfg(unix)]
    #[test]
    fn b4_core_1_if_status_flip_concurrency_refuses_mismatch_without_typing() {
        let Some(hc_bin) = resolve_hc_binary_for_test() else {
            eprintln!("SKIPPED: hc binary not installed");
            return;
        };
        let _env_guard = crate::test_env::lock();
        let hc = IsolatedHcServer::start(hc_bin, "b4c1");
        let (admitted, state_dir) = b4_admitted_for_hc(&hc);
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let work_dir = hc.state_dir.join("work");
        std::fs::create_dir_all(&work_dir).unwrap();
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        let flip_flag = work_dir.join("flip-working");
        // Emits OSC 7501 idle; when flip-working file appears, flips to working and reads stdin.
        let script = format!(
            "printf '\\033]7501;state=idle\\007'; \
             while [ ! -f '{}' ]; do sleep 0.02; done; \
             printf '\\033]7501;state=working\\007'; \
             cat",
            flip_flag.display()
        );
        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "core",
                "argv": ["sh", "-c", script],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        assert_eq!(created["delivery_state"], json!("delivered"));
        assert_eq!(created["receipt_recorded"], json!(true));
        let addr = created["address"].as_str().unwrap().to_owned();
        let target = format!("core:{addr}");
        let fresh_ref = created["terminal_ref"].as_str().unwrap().to_owned();
        wait_core_terminal_status(&admitted, &addr, "idle");

        // Mismatch while idle (`if="working"`) -> status_mismatch, zero input typed.
        let mismatch = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "terminal_ref": fresh_ref,
                "text": "MUST_NOT_APPEAR_WHILE_IDLE",
                "if": "working",
            }),
        );
        assert_eq!(mismatch["ok"], json!(false), "{mismatch}");
        assert_eq!(mismatch["code"], json!("status_mismatch"), "{mismatch}");
        assert_eq!(mismatch["delivery_state"], json!("not_delivered"));
        assert!(!read_core_text(&admitted, &target).contains("MUST_NOT_APPEAR_WHILE_IDLE"));

        // Flip to working concurrently and verify `if="idle"` refuses without typing.
        std::fs::write(&flip_flag, "1").unwrap();
        wait_core_terminal_status(&admitted, &addr, "working");
        let after_flip = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "terminal_ref": fresh_ref,
                "text": "MUST_NOT_APPEAR_AFTER_FLIP",
                "if": "idle",
            }),
        );
        assert_eq!(after_flip["ok"], json!(false), "{after_flip}");
        assert_eq!(after_flip["code"], json!("status_mismatch"), "{after_flip}");
        assert_eq!(after_flip["delivery_state"], json!("not_delivered"));
        std::thread::sleep(Duration::from_millis(150));
        assert!(!read_core_text(&admitted, &target).contains("MUST_NOT_APPEAR_AFTER_FLIP"));

        // Matching `if="working"` succeeds and delivers text to `cat`.
        let matched = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "terminal_ref": fresh_ref,
                "text": "B4_MATCHED_WORKING_OK",
                "if": "working",
            }),
        );
        assert_eq!(matched["ok"], json!(true), "{matched}");
        assert_eq!(matched["delivery_state"], json!("delivered"));
        let wait_until = Instant::now() + Duration::from_secs(3);
        let mut saw_matched = false;
        while Instant::now() < wait_until {
            if read_core_text(&admitted, &target).contains("B4_MATCHED_WORKING_OK") {
                saw_matched = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(saw_matched, "matched conditional send must reach terminal");
        assert!(!read_core_text(&admitted, &target).contains("MUST_NOT_APPEAR"));
    }

    /// Core ②: non-OSC-7501 program refuses `terminal.send` (both without `if`
    /// and with `if`) with zero input, and real `hc` itself returns `status_mismatch`.
    #[cfg(unix)]
    #[test]
    fn b4_core_2_non_7501_terminal_refuses_send_and_proves_real_hc_if_behavior() {
        let Some(hc_bin) = resolve_hc_binary_for_test() else {
            eprintln!("SKIPPED: hc binary not installed");
            return;
        };
        let _env_guard = crate::test_env::lock();
        let hc = IsolatedHcServer::start(hc_bin, "b4c2");
        let (admitted, state_dir) = b4_admitted_for_hc(&hc);
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let work_dir = hc.state_dir.join("work");
        std::fs::create_dir_all(&work_dir).unwrap();
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "core",
                "argv": ["sh", "-c", "cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        let addr = created["address"].as_str().unwrap().to_owned();
        let target = format!("core:{addr}");
        let fresh_ref = created["terminal_ref"].as_str().unwrap().to_owned();
        let initial_turn = get_core_turn(&admitted, &addr);

        // 1. Omitting `if` is rejected before touching Core.
        let no_if = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({"terminal_ref": fresh_ref, "text": "SILENT_NO_IF"}),
        );
        assert_eq!(no_if["ok"], json!(false), "{no_if}");
        assert_eq!(no_if["code"], json!("invalid_params"), "{no_if}");
        assert_eq!(no_if["delivery_state"], json!("not_delivered"));

        // 2. Providing `if="idle"` on a non-7501 terminal is refused by `terminal.send`.
        let with_if = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({"terminal_ref": fresh_ref, "text": "SILENT_WITH_IF", "if": "idle"}),
        );
        assert_eq!(with_if["ok"], json!(false), "{with_if}");
        assert_eq!(with_if["code"], json!("status_mismatch"), "{with_if}");
        assert_eq!(with_if["delivery_state"], json!("not_delivered"));

        // 3. Prove directly against real `hc` via the shared send RPC that `hc` itself
        //    returns `status_mismatch` ("silent, not idle/working") and types nothing.
        let selection = crate::runtime_adapter::RuntimeBackendSelection {
            backend: crate::runtime_adapter::RuntimeBackend::HerdrCore,
            source: "b4_test",
            herdr_core_socket: Some(hc.socket_path()),
        };
        for cond in ["idle", "working"] {
            let raw = core_terminal::send_core_terminal_rpc(
                &selection,
                &addr,
                "DIRECT_HC_IF_PROBE",
                None,
                Some(cond),
            );
            assert_eq!(raw["ok"], json!(false), "hc if={cond}: {raw}");
            assert_eq!(raw["kind"], json!("status_mismatch"), "hc if={cond}: {raw}");
            assert_eq!(raw["delivery_state"], json!("not_delivered"));
        }

        std::thread::sleep(Duration::from_millis(150));
        let text = read_core_text(&admitted, &target);
        assert!(
            text.trim().is_empty(),
            "silent terminal must receive zero input, got: {text:?}"
        );
        assert_eq!(get_core_turn(&admitted, &addr), initial_turn);
    }

    /// Core ③ + same-label counterexample: an external terminal carrying identical
    /// labels (`herdr_mcp_managed=true`, etc.) to a runtime-created terminal but
    /// without a durable creation receipt is refused for both `send` and `keys`
    /// with zero input delivered (readback and `turn` unchanged).
    #[cfg(unix)]
    #[test]
    fn b4_core_3_same_labels_without_creation_receipt_refused_with_zero_input() {
        let Some(hc_bin) = resolve_hc_binary_for_test() else {
            eprintln!("SKIPPED: hc binary not installed");
            return;
        };
        let _env_guard = crate::test_env::lock();
        let hc = IsolatedHcServer::start(hc_bin, "b4c3");
        let (admitted, state_dir) = b4_admitted_for_hc(&hc);
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let work_dir = hc.state_dir.join("work");
        std::fs::create_dir_all(&work_dir).unwrap();
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        let idle_agent = "printf '\\033]7501;state=idle\\007'; while IFS= read -r line; do printf '\\033]7501;state=working\\007%s\\n' \"$line\"; done";

        // Runtime-created terminal A with labels.
        let owned = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "core",
                "argv": ["sh", "-c", idle_agent],
                "cwd": work_dir.to_string_lossy(),
                "labels": {
                    "herdr_mcp_managed": "true",
                    "role": "b4-worker",
                },
            }),
        );
        assert_eq!(owned["ok"], json!(true), "{owned}");
        let owned_addr = owned["address"].as_str().unwrap().to_owned();
        let owned_ref = owned["terminal_ref"].as_str().unwrap().to_owned();
        wait_core_terminal_status(&admitted, &owned_addr, "idle");

        // External terminal B started directly via `hc run` with the EXACT same labels,
        // NO runtime creation receipt.
        let ext_out = hc.cmd(&[
            "run",
            "--bg",
            "--json",
            "--label",
            "herdr_mcp_managed=true",
            "--label",
            "role=b4-worker",
            "--",
            "sh",
            "-c",
            idle_agent,
        ]);
        assert!(
            ext_out.status.success(),
            "external hc run failed: {}",
            String::from_utf8_lossy(&ext_out.stderr)
        );
        let ext_json: Value = serde_json::from_slice(&ext_out.stdout).unwrap();
        let ext_addr = ext_json["address"].as_str().unwrap().to_owned();
        let ext_target = format!("core:{ext_addr}");
        wait_core_terminal_status(&admitted, &ext_addr, "idle");
        let ext_turn_before = get_core_turn(&admitted, &ext_addr);
        let ext_text_before = read_core_text(&admitted, &ext_target);

        // Both `terminal.send` and `terminal.keys` on external terminal B MUST be refused.
        let refused_send = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "target": ext_target,
                "text": "UNOWNED_SEND_MUST_NOT_LAND",
                "if": "idle",
            }),
        );
        assert_eq!(refused_send["ok"], json!(false), "{refused_send}");
        assert_eq!(
            refused_send["code"],
            json!("creation_receipt_missing"),
            "{refused_send}"
        );
        assert_eq!(refused_send["delivery_state"], json!("not_delivered"));

        let refused_keys = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KEYS_METHOD,
            &json!({
                "target": ext_target,
                "keys": ["x", "y"],
            }),
        );
        assert_eq!(refused_keys["ok"], json!(false), "{refused_keys}");
        assert_eq!(
            refused_keys["code"],
            json!("creation_receipt_missing"),
            "{refused_keys}"
        );
        assert_eq!(refused_keys["delivery_state"], json!("not_delivered"));

        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(read_core_text(&admitted, &ext_target), ext_text_before);
        assert_eq!(get_core_turn(&admitted, &ext_addr), ext_turn_before);

        // Positive control: runtime-created terminal A with matching creation receipt succeeds.
        let ok_send = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "terminal_ref": owned_ref,
                "text": "OWNED_SEND_OK",
                "if": "idle",
            }),
        );
        assert_eq!(ok_send["ok"], json!(true), "{ok_send}");
        assert_eq!(ok_send["delivery_state"], json!("delivered"));
    }

    /// Core ④: `terminal.keys` only works on receipt-owned terminals, and
    /// `enter` / `ctrl+c` require separate explicit authorization.
    #[cfg(unix)]
    #[test]
    fn b4_core_4_keys_only_on_receipt_owned_and_separates_submit_interrupt_auth() {
        let Some(hc_bin) = resolve_hc_binary_for_test() else {
            eprintln!("SKIPPED: hc binary not installed");
            return;
        };
        let _env_guard = crate::test_env::lock();
        let hc = IsolatedHcServer::start(hc_bin, "b4c4");
        let (admitted, state_dir) = b4_admitted_for_hc(&hc);
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let work_dir = hc.state_dir.join("work");
        std::fs::create_dir_all(&work_dir).unwrap();
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "core",
                "argv": ["sh", "-c", "cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        let addr = created["address"].as_str().unwrap().to_owned();
        let target = format!("core:{addr}");
        let fresh_ref = created["terminal_ref"].as_str().unwrap().to_owned();

        // 1. Plain keys allowed without submit/interrupt flags.
        let plain = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KEYS_METHOD,
            &json!({"terminal_ref": fresh_ref, "keys": ["h", "i"]}),
        );
        assert_eq!(plain["ok"], json!(true), "{plain}");
        assert_eq!(plain["delivery_state"], json!("delivered"));

        // 2. `enter` refused without `allow_submit: true`.
        let no_submit = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KEYS_METHOD,
            &json!({"terminal_ref": fresh_ref, "keys": ["enter"]}),
        );
        assert_eq!(no_submit["ok"], json!(false), "{no_submit}");
        assert_eq!(
            no_submit["code"],
            json!("submit_key_authorization_required"),
            "{no_submit}"
        );
        assert_eq!(no_submit["delivery_state"], json!("not_delivered"));

        // 3. `enter` allowed WITH `allow_submit: true` -> `cat` echoes `hi`.
        let with_submit = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KEYS_METHOD,
            &json!({"terminal_ref": fresh_ref, "keys": ["enter"], "allow_submit": true}),
        );
        assert_eq!(with_submit["ok"], json!(true), "{with_submit}");
        let wait_until = Instant::now() + Duration::from_secs(3);
        let mut saw_echo = false;
        while Instant::now() < wait_until {
            if read_core_text(&admitted, &target).contains("hi") {
                saw_echo = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(saw_echo, "expected 'hi' echoed after enter");

        // 4. `ctrl+c` refused without `allow_interrupt: true`.
        let no_interrupt = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KEYS_METHOD,
            &json!({"terminal_ref": fresh_ref, "keys": ["ctrl+c"]}),
        );
        assert_eq!(no_interrupt["ok"], json!(false), "{no_interrupt}");
        assert_eq!(
            no_interrupt["code"],
            json!("interrupt_key_authorization_required"),
            "{no_interrupt}"
        );
        assert_eq!(no_interrupt["delivery_state"], json!("not_delivered"));

        // 5. `ctrl+c` allowed WITH `allow_interrupt: true`.
        let with_interrupt = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KEYS_METHOD,
            &json!({"terminal_ref": fresh_ref, "keys": ["ctrl+c"], "allow_interrupt": true}),
        );
        assert_eq!(with_interrupt["ok"], json!(true), "{with_interrupt}");
        assert_eq!(with_interrupt["delivery_state"], json!("delivered"));
    }

    /// Core ⑤: durable `client_request_id` replays settled success without a
    /// second Core RPC, and `delivery_state: "unknown"` (post-write EOF) NEVER
    /// resends on replay.
    #[cfg(unix)]
    #[test]
    fn b4_core_5_unknown_never_resends_and_durable_idempotency_key_replays() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, Mutex};

        let _env_guard = crate::test_env::lock();
        let base = if std::path::Path::new("/private/tmp").is_dir() {
            std::path::PathBuf::from("/private/tmp")
        } else {
            std::env::temp_dir()
        };
        let root = base.join(format!("hm-b4c5-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let state_dir = root.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let sock_path = root.join("mock-core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &root);

        // Pre-record a durable creation receipt in `state.db` for `(core_b4c5, t1, 1796500000000)`.
        let state_store = Arc::new(Mutex::new(
            crate::state_store::StateStore::open_in_dir(&state_dir, "state").unwrap(),
        ));
        {
            let mut store = state_store.lock().unwrap();
            core_terminal::record_creation_receipt(
                &mut store,
                &core_terminal::CoreCreationReceipt {
                    schema_version: 1,
                    op_id: "op_b4c5_seed".to_owned(),
                    source: "terminal_run".to_owned(),
                    task_id: None,
                    core_id: "core_b4c5".to_owned(),
                    address: "t1".to_owned(),
                    created_ms: 1_796_500_000_000,
                    cwd: root.to_string_lossy().into_owned(),
                    recorded_at_ms: 1_796_500_000_010,
                },
            )
            .unwrap();
        }

        let send_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let send_calls_bg = Arc::clone(&send_calls);
        let srv = std::thread::spawn(move || {
            // 4 connections total:
            //   conn 1: terminal.get (for first ok send)
            //   conn 2: terminal.send (returns ok)
            //   conn 3: terminal.get (for second unknown send)
            //   conn 4: terminal.send (drops connection after reading -> unknown)
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 {
                        break;
                    }
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    let id = req["id"].clone();
                    let method = req["method"].as_str().unwrap_or("");
                    match method {
                        "hello" => {
                            let reply = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "generation": 1,
                                    "protocol": 1,
                                    "version": "0.1.23",
                                    "core": {"id": "core_b4c5"},
                                    "methods": ["terminal.get", "terminal.send", "terminal.keys"]
                                }
                            });
                            writeln!(stream, "{reply}").unwrap();
                            stream.flush().unwrap();
                        }
                        "terminal.get" => {
                            let reply = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "address": "t1",
                                    "state": "live",
                                    "created_ms": 1_796_500_000_000u64,
                                    "reported": true,
                                    "status": {"state": "idle"},
                                    "turn": 1
                                }
                            });
                            writeln!(stream, "{reply}").unwrap();
                            stream.flush().unwrap();
                        }
                        "terminal.send" => {
                            let n = send_calls_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            if n == 0 {
                                let reply = json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {"turn": 2, "started": true, "status": "working"}
                                });
                                writeln!(stream, "{reply}").unwrap();
                                stream.flush().unwrap();
                            } else {
                                // Drop without replying -> post-send transport EOF -> unknown!
                                break;
                            }
                        }
                        _ => break,
                    }
                }
            }
        });

        let config_path = root.join("config.json");
        let cfg = Config {
            runtime_herdr_core_socket: Some(sock_path.to_string_lossy().into_owned()),
            ..Default::default()
        };
        std::fs::write(&config_path, cfg.render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );
        let client = crate::herdr::HerdrClient::detached();
        let cache = crate::state_cache::EventCache::detached();
        let exec = crate::exec_sessions::ExecRegistry::new(root.join("exec")).unwrap();
        let prompt = crate::prompt::PromptRegistry::with_store_only(Arc::clone(&state_store));
        let skill = crate::skill::SkillService::default();
        let backend = crate::runtime_adapter::RuntimeBackendSelection {
            backend: crate::runtime_adapter::RuntimeBackend::Tui,
            source: "test",
            herdr_core_socket: Some(sock_path.clone()),
        };
        let ctx = crate::mcp::RuntimeContext {
            client: &client,
            cache: &cache,
            exec: &exec,
            prompt: &prompt,
            skill: &skill,
            state_store: &state_store,
            caller_webchat_control_grants: &[],
            caller_webchat_authorization: None,
            caller_browser_session: None,
            caller_page_assist_grants: &[],
            caller_browser_on_other_device: false,
            caller_relayed_source_turn: None,
            caller_lease_holder_id: None,
            caller_lease_epoch: None,
            caller_lease_token: None,
            local_device_id: Some("ws-b4c5"),
            caller_tailnet_device_id: None,
            browser_actuator: None,
            browser_mutation_gate: None,
            browser_mutation_admission: None,
            runtime_backend: &backend,
            admitted_config: Some(&admitted),
            trusted_local_ipc: true,
            caller_transport_is_relay: false,
            wire_request_id: None,
            request_cancellation: None,
        };
        let call_body = |req: Value| -> Value {
            let resp = crate::mcp::handle(&req, &ctx).unwrap();
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
        };

        // 1. Succeeded send with client_request_id replays without hitting Core a second time.
        let ok_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "herdr_call",
                "arguments": {
                    "method": TERMINAL_SEND_METHOD,
                    "client_request_id": "b4c5-idem-ok-0001",
                    "params": {"target": "core:t1", "text": "hello", "if": "idle"}
                }
            }
        });
        let first = call_body(ok_req.clone());
        assert_eq!(first["ok"], json!(true), "{first}");
        assert_eq!(send_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let replay_ok = call_body(ok_req);
        assert_eq!(replay_ok["ok"], json!(true), "{replay_ok}");
        assert_eq!(replay_ok["deduplicated"], json!(true), "{replay_ok}");
        assert_eq!(
            send_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "replayed idempotency key must not re-send to Core"
        );

        // 2. Post-write EOF produces `unknown`, and replaying the same key NEVER resends!
        let unk_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "herdr_call",
                "arguments": {
                    "method": TERMINAL_SEND_METHOD,
                    "client_request_id": "b4c5-idem-unk-0002",
                    "params": {"target": "core:t1", "text": "uncertain", "if": "idle"}
                }
            }
        });
        let unk_first = call_body(unk_req.clone());
        assert_eq!(unk_first["ok"], json!(false), "{unk_first}");
        assert_eq!(unk_first["delivery_state"], json!("unknown"), "{unk_first}");
        assert_eq!(unk_first["retryable"], json!(false), "{unk_first}");
        assert_eq!(send_calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        let unk_replay = call_body(unk_req);
        assert_eq!(unk_replay["ok"], json!(false), "{unk_replay}");
        assert_eq!(
            send_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "unknown outcome must NEVER be resent on replay"
        );

        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Core ⑥: `HERDR_MCP_READONLY=1` refuses all Core write verbs before touching Core.
    #[cfg(unix)]
    #[test]
    fn b4_core_6_readonly_mode_refuses_all_core_write_verbs() {
        let Some(hc_bin) = resolve_hc_binary_for_test() else {
            eprintln!("SKIPPED: hc binary not installed");
            return;
        };
        let _env_guard = crate::test_env::lock();
        let hc = IsolatedHcServer::start(hc_bin, "b4c6");
        let (admitted, state_dir) = b4_admitted_for_hc(&hc);
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let work_dir = hc.state_dir.join("work");
        std::fs::create_dir_all(&work_dir).unwrap();
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        // Create one owned terminal BEFORE enabling readonly mode.
        let created = {
            terminal_namespace_call(
                Some(&admitted),
                TERMINAL_RUN_METHOD,
                &json!({
                    "backend_instance": "core",
                    "argv": ["sh", "-c", "printf '\\033]7501;state=idle\\007'; cat"],
                    "cwd": work_dir.to_string_lossy(),
                }),
            )
        };
        assert_eq!(created["ok"], json!(true), "{created}");
        let addr = created["address"].as_str().unwrap().to_owned();
        let fresh_ref = created["terminal_ref"].as_str().unwrap().to_owned();
        wait_core_terminal_status(&admitted, &addr, "idle");

        // Now enable HERDR_MCP_READONLY=1 and verify run/send/keys are ALL refused.
        let _ro_on = crate::test_env::readonly(true);

        let ro_run = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "core",
                "argv": ["sh", "-c", "cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(ro_run["ok"], json!(false), "{ro_run}");
        assert_eq!(ro_run["code"], json!("readonly_mode"), "{ro_run}");
        assert_eq!(ro_run["delivery_state"], json!("not_delivered"));

        let ro_send = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({"terminal_ref": fresh_ref, "text": "BLOCKED_BY_RO", "if": "idle"}),
        );
        assert_eq!(ro_send["ok"], json!(false), "{ro_send}");
        assert_eq!(ro_send["code"], json!("readonly_mode"), "{ro_send}");
        assert_eq!(ro_send["delivery_state"], json!("not_delivered"));

        let ro_keys = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KEYS_METHOD,
            &json!({"terminal_ref": fresh_ref, "keys": ["a"]}),
        );
        assert_eq!(ro_keys["ok"], json!(false), "{ro_keys}");
        assert_eq!(ro_keys["code"], json!("readonly_mode"), "{ro_keys}");
        assert_eq!(ro_keys["delivery_state"], json!("not_delivered"));

        // Confirm no extra terminal was created and zero input landed.
        let listed = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_LIST_METHOD,
            &json!({"backend_instance": "core"}),
        );
        assert_eq!(listed["terminals"].as_array().unwrap().len(), 1, "{listed}");
        assert!(
            read_core_text(&admitted, &format!("core:{addr}"))
                .trim()
                .is_empty()
        );
    }

    /// Core ⑦: when a reserved `terminal.run` loses its creation receipt (`unknown`),
    /// unidentified new terminals in that scope are NEVER claimed for writes and
    /// excluded from C1 `core_topology` root derivation, while independently proven
    /// existing terminals and other directories remain unaffected.
    #[cfg(unix)]
    #[test]
    fn b4_core_7_lost_run_receipt_leaves_spawn_gap_unclaimed_and_excluded_from_c1() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, Mutex};

        let _env_guard = crate::test_env::lock();
        let base = if std::path::Path::new("/private/tmp").is_dir() {
            std::path::PathBuf::from("/private/tmp")
        } else {
            std::env::temp_dir()
        };
        let root = base.join(format!("hm-b4c7-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let affected_dir = root.join("affected");
        let other_dir = root.join("other");
        let state_dir = root.join("state");
        std::fs::create_dir_all(&affected_dir).unwrap();
        std::fs::create_dir_all(&other_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        let sock_path = root.join("drop-run.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &affected_dir);

        let lost_created_ms = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
            + 60_000;
        let older_created_ms = lost_created_ms.saturating_sub(120_000);

        let srv = std::thread::spawn(move || {
            // conn 1: terminal.run -> accept, read request, drop before reply (lost receipt!)
            // conn 2: terminal.get for t9 -> live terminal that started despite lost reply
            for conn_idx in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 {
                        break;
                    }
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    let id = req["id"].clone();
                    let method = req["method"].as_str().unwrap_or("");
                    match method {
                        "hello" => {
                            let reply = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "generation": 1,
                                    "protocol": 1,
                                    "version": "0.1.23",
                                    "core": {"id": "core_b4c7"},
                                    "methods": ["terminal.run", "terminal.get", "terminal.send"]
                                }
                            });
                            writeln!(stream, "{reply}").unwrap();
                            stream.flush().unwrap();
                        }
                        "terminal.run" if conn_idx == 0 => {
                            // Drop connection after receiving terminal.run without sending receipt!
                            break;
                        }
                        "terminal.get" => {
                            let reply = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "address": "t9",
                                    "state": "live",
                                    "created_ms": lost_created_ms,
                                    "reported": true,
                                    "status": {"state": "idle"},
                                    "turn": 0
                                }
                            });
                            writeln!(stream, "{reply}").unwrap();
                            stream.flush().unwrap();
                        }
                        _ => break,
                    }
                }
            }
        });

        let config_path = root.join("config.json");
        let cfg = Config {
            runtime_herdr_core_socket: Some(sock_path.to_string_lossy().into_owned()),
            ..Default::default()
        };
        std::fs::write(&config_path, cfg.render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );

        let lost = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "core",
                "argv": ["sh", "-c", "cat"],
                "cwd": affected_dir.to_string_lossy(),
            }),
        );
        assert_eq!(lost["ok"], json!(false), "{lost}");
        assert_eq!(lost["delivery_state"], json!("unknown"), "{lost}");
        assert_eq!(lost["receipt_recorded"], json!(false), "{lost}");
        assert_eq!(lost["retryable"], json!(false), "{lost}");

        // The unidentified terminal t9 MUST NOT be claimed for write.
        let send_unclaimed = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({"target": "core:t9", "text": "NOPE", "if": "idle"}),
        );
        assert_eq!(send_unclaimed["ok"], json!(false), "{send_unclaimed}");
        assert_eq!(
            send_unclaimed["code"],
            json!("creation_receipt_missing"),
            "{send_unclaimed}"
        );
        assert_eq!(send_unclaimed["delivery_state"], json!("not_delivered"));

        srv.join().unwrap();

        // Shared ownership projection with C1 (`core_topology::proven_local_cwds`):
        // - new terminal t9 in affected_dir (created_ms >= since_ms) is EXCLUDED
        // - older existing terminal t1 in affected_dir (created_ms < since_ms) REMAINS eligible
        // - new terminal t10 in other_dir REMAINS eligible
        let store = Arc::new(Mutex::new(
            crate::state_store::StateStore::open_in_dir(&state_dir, "state").unwrap(),
        ));
        let prompt = crate::prompt::PromptRegistry::with_store_only(store);
        let (excluded, gaps) = prompt.runtime_core_terminal_ownership().unwrap();
        assert!(!excluded.contains("t9"));
        assert_eq!(gaps.len(), 1, "expected 1 pending spawn gap: {gaps:?}");

        let pid = std::process::id();
        let affected_canon = std::fs::canonicalize(&affected_dir).unwrap();
        let other_canon = std::fs::canonicalize(&other_dir).unwrap();
        let list_payload = json!({
            "terminals": [
                {
                    "address": "t9",
                    "state": "live",
                    "created_ms": lost_created_ms,
                    "cwd": affected_canon.to_string_lossy(),
                    "foreground": {"pid": pid, "cwd": affected_canon.to_string_lossy()},
                },
                {
                    "address": "t1",
                    "state": "live",
                    "created_ms": older_created_ms,
                    "cwd": affected_canon.to_string_lossy(),
                    "foreground": {"pid": pid, "cwd": affected_canon.to_string_lossy()},
                },
                {
                    "address": "t10",
                    "state": "live",
                    "created_ms": lost_created_ms,
                    "cwd": other_canon.to_string_lossy(),
                    "foreground": {"pid": pid, "cwd": other_canon.to_string_lossy()},
                },
            ]
        });
        let eligible = crate::core_topology::proven_local_cwds(&list_payload, &excluded, &gaps);
        let eligible_ids: Vec<&str> = eligible.iter().map(|(id, _)| id.as_str()).collect();
        assert!(
            !eligible_ids.contains(&"core:t9"),
            "lost-receipt new terminal must not contribute roots: {eligible_ids:?}"
        );
        assert!(
            eligible_ids.contains(&"core:t1"),
            "independently proven older terminal must remain eligible: {eligible_ids:?}"
        );
        assert!(
            eligible_ids.contains(&"core:t10"),
            "terminal in unaffected directory must remain eligible: {eligible_ids:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Core restart: old `core_ref_v1` is refused for write (`stale_generation`)
    /// while `terminal.read` re-resolves cleanly and the fresh `core_ref_v1`
    /// succeeds for write against the same receipt-owned terminal.
    #[cfg(unix)]
    #[test]
    fn b4_core_restart_refuses_stale_ref_for_write_while_read_reresolves() {
        let Some(hc_bin) = resolve_hc_binary_for_test() else {
            eprintln!("SKIPPED: hc binary not installed");
            return;
        };
        let _env_guard = crate::test_env::lock();
        let hc = IsolatedHcServer::start(hc_bin, "b4rst");
        let (admitted, state_dir) = b4_admitted_for_hc(&hc);
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let work_dir = hc.state_dir.join("work");
        std::fs::create_dir_all(&work_dir).unwrap();
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "core",
                "argv": ["sh", "-c", "printf '\\033]7501;state=idle\\007'; cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        let addr = created["address"].as_str().unwrap().to_owned();
        let target = format!("core:{addr}");
        let old_ref = created["terminal_ref"].as_str().unwrap().to_owned();
        let old_gen = created["endpoint_generation"].as_str().unwrap().to_owned();
        wait_core_terminal_status(&admitted, &addr, "idle");

        // Restart the isolated Core server -> listener fingerprint changes.
        let restart = hc.cmd(&["server", "restart", "--json"]);
        assert!(
            restart.status.success(),
            "isolated hc server restart failed: {}",
            String::from_utf8_lossy(&restart.stderr)
        );

        // Old ref re-resolves for READ with `endpoint_generation_changed: true`.
        let reread = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_READ_METHOD,
            &json!({"terminal_ref": old_ref, "lines": 50}),
        );
        assert_eq!(reread["ok"], json!(true), "{reread}");
        assert_eq!(reread["endpoint_generation_changed"], json!(true));
        let new_ref = reread["terminal_ref"].as_str().unwrap().to_owned();
        let new_gen = reread["endpoint_generation"].as_str().unwrap().to_owned();
        assert_ne!(new_gen, old_gen);
        assert_ne!(new_ref, old_ref);

        // Old ref is REFUSED for BOTH `terminal.send` and `terminal.keys`.
        let stale_send = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({"terminal_ref": old_ref, "text": "STALE_REF_NOPE", "if": "idle"}),
        );
        assert_eq!(stale_send["ok"], json!(false), "{stale_send}");
        assert_eq!(
            stale_send["code"],
            json!("stale_generation"),
            "{stale_send}"
        );
        assert_eq!(stale_send["delivery_state"], json!("not_delivered"));

        let stale_keys = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KEYS_METHOD,
            &json!({"terminal_ref": old_ref, "keys": ["z"]}),
        );
        assert_eq!(stale_keys["ok"], json!(false), "{stale_keys}");
        assert_eq!(
            stale_keys["code"],
            json!("stale_generation"),
            "{stale_keys}"
        );
        assert_eq!(stale_keys["delivery_state"], json!("not_delivered"));

        assert!(!read_core_text(&admitted, &target).contains("STALE_REF_NOPE"));

        // Fresh re-resolved ref still matches the durable creation receipt -> write succeeds!
        let fresh_keys = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KEYS_METHOD,
            &json!({
                "terminal_ref": new_ref,
                "keys": ["o", "k", "enter"],
                "allow_submit": true,
            }),
        );
        assert_eq!(fresh_keys["ok"], json!(true), "{fresh_keys}");
        assert_eq!(fresh_keys["delivery_state"], json!("delivered"));
        let wait_until = Instant::now() + Duration::from_secs(3);
        let mut saw_ok = false;
        while Instant::now() < wait_until {
            if read_core_text(&admitted, &target).contains("ok") {
                saw_ok = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            saw_ok,
            "fresh re-resolved ref write must reach terminal after Core restart"
        );
    }

    // -----------------------------------------------------------------------
    // Slice B5: Rex write path via `terminal.*` (self-created blocks only)
    // -----------------------------------------------------------------------

    #[cfg(unix)]
    struct B5MockRexState {
        instance_id: String,
        started_at: String,
        host_id: String,
        session_id: String,
        user_block_id: String,
        owned_block_id: String,
        owned_placement: String,
        owned_created: bool,
        owned_closed: bool,
        omit_shell_creator: bool,
        drop_on_create: bool,
        drop_on_write: bool,
        bad_request_on_write: bool,
        drop_on_key_frame: Option<usize>,
        not_found_on_key_frame: Option<usize>,
        drop_on_close: bool,
        close_calls: usize,
        write_calls: usize,
        paste_calls: usize,
        key_calls: usize,
        last_written_text: Option<String>,
        last_pasted_text: Option<String>,
        recorded_key_events: Vec<Value>,
        last_create_payload: Option<Value>,
    }

    #[cfg(unix)]
    impl B5MockRexState {
        fn new() -> Self {
            Self {
                instance_id: crate::rex_terminal::mock::MOCK_INSTANCE.to_owned(),
                started_at: "2026-12-04T01:21:24Z".to_owned(),
                host_id: "99999999-8888-4777-8666-555555555555".to_owned(),
                session_id: crate::rex_terminal::mock::SESSION_ID.to_owned(),
                user_block_id: crate::rex_terminal::mock::BLOCK_ID.to_owned(),
                owned_block_id: "block:01b50000-0000-7000-8000-000000000002".to_owned(),
                owned_placement: "placed".to_owned(),
                owned_created: false,
                owned_closed: false,
                omit_shell_creator: false,
                drop_on_create: false,
                drop_on_write: false,
                bad_request_on_write: false,
                drop_on_key_frame: None,
                not_found_on_key_frame: None,
                drop_on_close: false,
                close_calls: 0,
                write_calls: 0,
                paste_calls: 0,
                key_calls: 0,
                last_written_text: None,
                last_pasted_text: None,
                recorded_key_events: Vec::new(),
                last_create_payload: None,
            }
        }
    }

    #[cfg(unix)]
    fn b5_block_creator_list_payload(omit_shell: bool) -> Value {
        if omit_shell {
            return json!({
                "creators": [{
                    "name": "com.superlogical.terminal",
                    "flavors": []
                }]
            });
        }
        json!({
            "creators": [{
                "name": "com.superlogical.terminal",
                "flavors": [{
                    "name": "shell",
                    "flavor": "com.superlogical.terminal.shell",
                    "options_schema": {
                        "type": "object",
                        "properties": {
                            "shell": { "type": "string" },
                            "command": { "type": ["null", "array"], "items": { "type": "string" } },
                            "cwd": { "type": "string" },
                            "exit": {
                                "type": ["null", "object"],
                                "properties": {
                                    "on_completion": { "type": ["null", "boolean"] }
                                }
                            }
                        }
                    }
                }]
            }]
        })
    }

    #[cfg(unix)]
    async fn b5_start_stateful_mock_rex(
        state: std::sync::Arc<std::sync::Mutex<B5MockRexState>>,
    ) -> crate::rex_terminal::mock::MockServer {
        use crate::rex_terminal::mock::{MockBehavior, MockServer, Responder};

        MockServer::start(move |socket_path| {
            let socket_str = socket_path.display().to_string();
            let state_bg = std::sync::Arc::clone(&state);
            MockBehavior {
                server_oldest_revision: 12,
                server_newest_revision: 31,
                drop_after_welcome: false,
                received: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                handler: std::sync::Arc::new(move |method: &str, payload: &Value| -> Responder {
                    let mut st = state_bg.lock().unwrap();
                    match method {
                        "server.status" => Responder::payload(json!({
                            "pid": 4242,
                            "instance_id": st.instance_id,
                            "host_id": st.host_id,
                            "started_at": st.started_at,
                            "exit_empty": false,
                            "session_count": 1,
                            "api_revision": 31,
                            "listeners": [{
                                "endpoint": format!("unix://{socket_str}"),
                                "addresses": [socket_str],
                                "transport": "unix",
                                "admission": "peer_credentials",
                                "primary": true,
                            }],
                        })),
                        "session.attach_all" | "session.list" => Responder::payload(json!({
                            "sessions": [{"session_id": st.session_id, "label": "amber-vale"}],
                        })),
                        "block_creator.list" => {
                            Responder::payload(b5_block_creator_list_payload(st.omit_shell_creator))
                        }
                        "session.create" => {
                            st.last_create_payload = Some(payload.clone());
                            if st.drop_on_create {
                                return Responder::DropConnection;
                            }
                            st.owned_created = true;
                            Responder::payload(json!({
                                "session_id": st.session_id,
                                "initial_windows": [{
                                    "window_id": "window:01b50000-0000-7000-8000-000000000099",
                                    "block_ids": [st.owned_block_id],
                                    "revision": 1,
                                }],
                            }))
                        }
                        "session.new_window" => {
                            st.last_create_payload = Some(payload.clone());
                            if st.drop_on_create {
                                return Responder::DropConnection;
                            }
                            st.owned_created = true;
                            Responder::payload(json!({
                                "window_id": "window:01b50000-0000-7000-8000-000000000098",
                                "block_ids": [st.owned_block_id],
                                "revision": 2,
                            }))
                        }
                        "session.view" => Responder::payload(json!({
                            "revision": 3,
                            "session_id": st.session_id,
                            "label": "amber-vale",
                            "active_window_id": "window:01b50000-0000-7000-8000-000000000099",
                            "windows": [],
                        })),
                        "session.list_blocks" => {
                            let mut blocks = vec![json!({
                                "block_id": st.user_block_id,
                                "label": "owned-label",
                                "creator_name": "com.superlogical.terminal",
                                "flavor": "com.superlogical.terminal.shell",
                                "host_id": st.host_id,
                                "placement": "placed",
                                "window_id": "window:01b50000-0000-7000-8000-000000000001",
                            })];
                            if st.owned_created && !st.owned_closed {
                                blocks.push(json!({
                                    "block_id": st.owned_block_id,
                                    "label": "owned-label",
                                    "creator_name": "com.superlogical.terminal",
                                    "flavor": "com.superlogical.terminal.shell",
                                    "host_id": st.host_id,
                                    "placement": st.owned_placement,
                                    "window_id": if st.owned_placement == "placed" {
                                        json!("window:01b50000-0000-7000-8000-000000000099")
                                    } else {
                                        Value::Null
                                    },
                                }));
                            }
                            Responder::payload(json!({ "blocks": blocks }))
                        }
                        "block.close" => {
                            st.close_calls += 1;
                            let target_block = payload.get("block_id").and_then(Value::as_str);
                            if !st.owned_created
                                || st.owned_closed
                                || target_block != Some(st.owned_block_id.as_str())
                            {
                                return Responder::error(
                                    "not_found",
                                    404,
                                    format!("block not found: {}", target_block.unwrap_or("<missing>")),
                                );
                            }
                            if payload.get("undoable") != Some(&json!(false))
                                || payload.get("keep_last") != Some(&json!(true))
                            {
                                return Responder::error(
                                    "bad_request",
                                    400,
                                    "block.close must use undoable:false and keep_last:true",
                                );
                            }
                            st.owned_closed = true;
                            if st.drop_on_close {
                                return Responder::DropConnection;
                            }
                            Responder::payload(json!({
                                "block_id": st.owned_block_id,
                                "revision": 7,
                            }))
                        }
                        "block.method" => {
                            let block_method =
                                payload.get("method").and_then(Value::as_str).unwrap_or("");
                            match block_method {
                                "write" => {
                                    st.write_calls += 1;
                                    if st.drop_on_write {
                                        return Responder::DropConnection;
                                    }
                                    if st.bad_request_on_write {
                                        return Responder::error(
                                            "bad_request",
                                            400,
                                            "simulated write rejection",
                                        );
                                    }
                                    let data = payload
                                        .pointer("/args/data")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default();
                                    st.last_written_text = Some(data.to_owned());
                                    Responder::payload(json!({
                                        "bytes_written": data.len() as u64,
                                    }))
                                }
                                "format" => Responder::payload(json!({
                                    "content": st.last_written_text.clone().unwrap_or_default(),
                                    "total": st.last_written_text.as_deref().map_or(0, str::len) as u64,
                                    "eof": true,
                                })),
                                other => Responder::error(
                                    "method_not_found",
                                    404,
                                    format!("method not found: \"{other}\""),
                                ),
                            }
                        }
                        "block.event" => {
                            let event_type = payload
                                .pointer("/event/type")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if event_type == "paste" {
                                st.paste_calls += 1;
                                if st.drop_on_write {
                                    return Responder::DropConnection;
                                }
                                let text = payload
                                    .pointer("/event/payload/text")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                st.last_pasted_text = Some(text.to_owned());
                                Responder::payload(json!({}))
                            } else if event_type == "key" {
                                let idx = st.key_calls;
                                st.key_calls += 1;
                                st.recorded_key_events.push(payload.clone());
                                if st.drop_on_key_frame == Some(idx) {
                                    return Responder::DropConnection;
                                }
                                if st.not_found_on_key_frame == Some(idx) {
                                    return Responder::error(
                                        "not_found",
                                        404,
                                        "simulated key target gone",
                                    );
                                }
                                Responder::payload(json!({}))
                            } else {
                                Responder::error("bad_request", 400, "unexpected event type")
                            }
                        }
                        other => Responder::error(
                            "method_not_found",
                            404,
                            format!("netapi: no handler for method \"{other}\""),
                        ),
                    }
                }),
            }
        })
        .await
    }

    #[cfg(unix)]
    fn b5_setup_env(
        tag: &str,
        alias: &str,
        socket_path: &std::path::Path,
        backend: crate::config::RuntimeBackend,
    ) -> (
        std::path::PathBuf,
        AdmittedBackendConfig,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let base = if std::path::Path::new("/private/tmp").is_dir() {
            std::path::PathBuf::from("/private/tmp")
        } else {
            std::env::temp_dir()
        };
        let root = base.join(format!(
            "hm-b5-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let config_path = root.join("config.json");
        let mut cfg = Config {
            runtime_backend: backend,
            ..Config::default()
        };
        cfg.terminals
            .rex
            .insert(alias.to_owned(), socket_path.to_string_lossy().into_owned());
        std::fs::write(&config_path, cfg.render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );
        (root, admitted, state_dir, work_dir)
    }

    #[cfg(unix)]
    fn b5_frame_kinds(frames: &[String]) -> Vec<String> {
        frames
            .iter()
            .filter_map(|raw| serde_json::from_str::<Value>(raw).ok())
            .map(|v| {
                if v["type"] == "hello" {
                    "hello".to_owned()
                } else if v["method"] == "block.method" {
                    format!(
                        "block.method:{}",
                        v.pointer("/payload/method")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                    )
                } else {
                    v["method"].as_str().unwrap_or("other").to_owned()
                }
            })
            .collect()
    }

    /// `runtime.backend=none` + one explicitly registered Rex endpoint, driven
    /// through the public `herdr_call` tools/call entrypoint: bare list/search
    /// fan out over that endpoint only (no built-in Core/TUI entries),
    /// `run`/`send` keep their receipt and request-ledger path, and legacy pane
    /// tools plus `core:` targets stay refused.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn none_backend_serves_registered_rex_endpoint_through_mcp_tools_call() {
        let _env_guard = crate::test_env::lock();
        let state = std::sync::Arc::new(std::sync::Mutex::new(B5MockRexState::new()));
        let server = b5_start_stateful_mock_rex(std::sync::Arc::clone(&state)).await;
        let (root, admitted, state_dir, work_dir) = b5_setup_env(
            "nonemcp",
            "rex-work",
            &server.socket_path,
            crate::config::RuntimeBackend::None,
        );
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        let _tui_sock = RestoreEnvVar::set("HERDR_SOCKET_PATH", root.join("absent-tui.sock"));
        let _core_sock = RestoreEnvVar::set("HC_SOCKET", root.join("absent-core.sock"));

        let state_store = std::sync::Arc::new(std::sync::Mutex::new(
            crate::state_store::StateStore::open_in_dir(&state_dir, "state").unwrap(),
        ));
        let client = crate::herdr::HerdrClient::detached();
        let cache = crate::state_cache::EventCache::detached();
        let exec = crate::exec_sessions::ExecRegistry::new(root.join("exec")).unwrap();
        let prompt =
            crate::prompt::PromptRegistry::with_store_only(std::sync::Arc::clone(&state_store));
        let skill = crate::skill::SkillService::default();
        let backend = crate::runtime_adapter::RuntimeBackendSelection {
            backend: crate::config::RuntimeBackend::None,
            source: "test",
            herdr_core_socket: None,
        };
        let ctx = crate::mcp::RuntimeContext {
            client: &client,
            cache: &cache,
            exec: &exec,
            prompt: &prompt,
            skill: &skill,
            state_store: &state_store,
            caller_webchat_control_grants: &[],
            caller_webchat_authorization: None,
            caller_browser_session: None,
            caller_page_assist_grants: &[],
            caller_browser_on_other_device: false,
            caller_relayed_source_turn: None,
            caller_lease_holder_id: None,
            caller_lease_epoch: None,
            caller_lease_token: None,
            local_device_id: Some("ws-none"),
            caller_tailnet_device_id: None,
            browser_actuator: None,
            browser_mutation_gate: None,
            browser_mutation_admission: None,
            runtime_backend: &backend,
            admitted_config: Some(&admitted),
            trusted_local_ipc: true,
            caller_transport_is_relay: false,
            wire_request_id: None,
            request_cancellation: None,
        };
        let call = |id: u64, tool: &str, arguments: Value| -> Value {
            let request = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {"name": tool, "arguments": arguments},
            });
            let response = crate::mcp::handle(&request, &ctx).unwrap();
            serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap()
        };
        let call_terminal = |id: u64, method: &str, key: &str, params: Value| -> Value {
            call(
                id,
                "herdr_call",
                json!({"method": method, "client_request_id": key, "params": params}),
            )
        };

        // 1. Bare list/search reach the registered rex endpoint alongside probed built-in endpoints.
        let listed = call_terminal(1, TERMINAL_LIST_METHOD, "rnn-list-0001", json!({}));
        assert_eq!(listed["ok"], json!(true), "{listed}");
        assert_eq!(listed["runtime"], json!("terminal"), "{listed}");
        assert_eq!(listed["partial_failures"], json!(2), "{listed}");
        let entries = listed["terminals"].as_array().expect("terminals array");
        assert!(
            entries
                .iter()
                .any(|entry| entry["backend_kind"] == json!("rex")),
            "registered rex entries must list: {listed}"
        );
        assert!(
            entries
                .iter()
                .all(|entry| matches!(entry["backend_kind"].as_str(), Some("rex") | Some("pty"))),
            "only rex and pty terminal entries when core/tui sockets are absent: {listed}"
        );
        let endpoints = listed["endpoints"].as_array().expect("endpoints array");
        let endpoint_of = |instance: &str| -> Value {
            endpoints
                .iter()
                .find(|endpoint| endpoint["backend_instance"] == json!(instance))
                .unwrap_or_else(|| panic!("missing {instance} endpoint: {listed}"))
                .clone()
        };
        assert_eq!(endpoint_of("rex-work")["ok"], json!(true), "{listed}");
        assert_eq!(endpoint_of("core")["ok"], json!(false), "{listed}");
        assert_eq!(
            endpoint_of("core")["code"],
            json!("herdr_core_unreachable"),
            "{listed}"
        );
        assert_eq!(endpoint_of("tui")["ok"], json!(false), "{listed}");
        assert_eq!(
            endpoint_of("tui")["code"],
            json!("herdr_tui_unreachable"),
            "{listed}"
        );
        // The built-in PTY provider is local-only and joins a bare local list on
        // supported platforms; it never replaces the registered endpoints.
        assert_eq!(
            endpoints
                .iter()
                .any(|endpoint| endpoint["backend_kind"] == json!("pty")),
            crate::pty_terminal::SUPPORTED,
            "{listed}"
        );

        let searched = call_terminal(
            2,
            TERMINAL_SEARCH_METHOD,
            "rnn-search-0001",
            json!({"query": "canned"}),
        );
        assert_eq!(searched["ok"], json!(true), "{searched}");
        assert_eq!(searched["runtime"], json!("rex"), "{searched}");
        assert_eq!(searched["searched_panes"], json!(1), "{searched}");
        assert_eq!(searched["errors"], json!([]), "{searched}");

        // 2. `run` then `send` to the runtime-owned block keep receipts + ledger.
        let created = call_terminal(
            3,
            TERMINAL_RUN_METHOD,
            "rnn-run-0001",
            json!({
                "backend_instance": "rex-work",
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
                "label": "none-owned",
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        assert_eq!(created["delivery_state"], json!("delivered"), "{created}");
        assert_eq!(created["receipt_state"], json!("sent"), "{created}");
        assert_eq!(created["receipt_recorded"], json!(true), "{created}");
        let terminal_ref = created["terminal_ref"].as_str().unwrap().to_owned();

        let sent = call_terminal(
            4,
            TERMINAL_SEND_METHOD,
            "rnn-send-0001",
            json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
                "text": "none-backend-send\n",
            }),
        );
        assert_eq!(sent["ok"], json!(true), "{sent}");
        assert_eq!(sent["delivery_state"], json!("delivered"), "{sent}");
        assert_eq!(sent["receipt_state"], json!("sent"), "{sent}");
        assert_eq!(sent["write_receipt"]["state"], json!("sent"), "{sent}");

        // 3. The capability catalog reports exactly what routing serves: the same
        //    admission decision with the same registered inventory. `servable` is
        //    true when either provider can serve the verb: the registered Rex
        //    endpoint covers list/read/search/run/send, the built-in PTY provider
        //    additionally covers keys/kill on supported platforms.
        let methods_catalog = call(5, "herdr_methods", json!({"query": "terminal."}));
        assert_eq!(methods_catalog["ok"], json!(true), "{methods_catalog}");
        let method_row = |method: &str| -> Value {
            methods_catalog["methods"]
                .as_array()
                .expect("methods array")
                .iter()
                .find(|row| row["method"] == json!(method))
                .unwrap_or_else(|| panic!("missing {method} in catalog: {methods_catalog}"))
                .clone()
        };
        for servable_method in [
            TERMINAL_LIST_METHOD,
            TERMINAL_READ_METHOD,
            TERMINAL_SEARCH_METHOD,
            TERMINAL_RUN_METHOD,
            TERMINAL_SEND_METHOD,
            TERMINAL_KEYS_METHOD,
        ] {
            let row = method_row(servable_method);
            assert_eq!(row["servable"], json!(true), "{servable_method}: {row}");
            assert_eq!(
                row["blocked_on_backend"],
                json!(false),
                "{servable_method}: {row}"
            );
        }
        // `keys` settles at `accepted` on the registered Rex endpoint (PAR2).
        assert_eq!(
            method_row(TERMINAL_KEYS_METHOD)["delivery_state_max"]["rex"],
            json!("accepted")
        );
        // Rex alone never serves `kill`; only the built-in PTY provider does.
        let kill_row = method_row(TERMINAL_KILL_METHOD);
        assert_eq!(
            kill_row["servable"],
            json!(crate::pty_terminal::SUPPORTED),
            "{kill_row}"
        );
        assert_eq!(
            kill_row["blocked_on_backend"],
            json!(!crate::pty_terminal::SUPPORTED),
            "{kill_row}"
        );

        // 4. Legacy pane tools stay on the `none` refusal through the public tool.
        let legacy = call(6, "herdr_prompt", json!({"target": "pi", "text": "hi"}));
        assert_eq!(legacy["ok"], json!(false), "{legacy}");
        assert_eq!(
            legacy["code"],
            json!(crate::runtime_adapter::TERMINAL_RUNTIME_NOT_CONFIGURED_CODE),
            "{legacy}"
        );

        // 5. Ordering: an unselected write fails closed before any config read, so
        //    an unreadable config still yields the pre-existing refusal — plain
        //    `write_refused`, or the backend refusal when `none` is named.
        let unreadable_config = root.join("unreadable-config.json");
        std::fs::write(&unreadable_config, "not json {{{").unwrap();
        let unreadable = AdmittedBackendConfig::from_parts(
            unreadable_config,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );
        for (label, mode, expected) in [
            ("plain", None, "write_refused"),
            (
                "none",
                Some(crate::config::RuntimeBackend::None),
                crate::runtime_adapter::TERMINAL_RUNTIME_NOT_CONFIGURED_CODE,
            ),
        ] {
            let refusal = terminal_namespace_call_for_caller_with_backend(
                Some(&unreadable),
                mode,
                TERMINAL_SEND_METHOD,
                &json!({}),
                false,
            );
            assert_eq!(refusal["code"], json!(expected), "{label}: {refusal}");
        }

        // 6. Catalog capability is per endpoint: tmux and Rex both advertise
        //    keys/kill, and a reserved alias cannot make a verb look servable.
        let mut rex_only = admitted.read_only_config().unwrap().terminals;
        assert!(crate::runtime_adapter::none_terminal_method_servable(
            TERMINAL_SEND_METHOD,
            Some(&rex_only)
        ));
        assert!(crate::runtime_adapter::none_terminal_method_servable(
            TERMINAL_KEYS_METHOD,
            Some(&rex_only)
        ));
        assert!(crate::runtime_adapter::none_terminal_method_servable(
            TERMINAL_KILL_METHOD,
            Some(&rex_only)
        ));
        rex_only
            .tmux
            .insert("tmux-work".to_owned(), "/absent-tmux.sock".to_owned());
        for method in [TERMINAL_KEYS_METHOD, TERMINAL_KILL_METHOD] {
            assert!(
                crate::runtime_adapter::none_terminal_method_servable(method, Some(&rex_only)),
                "mixed inventory must advertise {method}"
            );
        }
        // Colliding aliases (same name in tmux and rex) are ambiguous for routed
        // calls, yet the catalog must keep bare list/search servable.
        let mut colliding = crate::config::TerminalsConfig::default();
        colliding
            .tmux
            .insert("dup".to_owned(), "/absent-tmux.sock".to_owned());
        colliding
            .rex
            .insert("dup".to_owned(), "/absent-rex.sock".to_owned());
        let colliding_catalog = crate::runtime_adapter::none_backend_methods("", Some(&colliding));
        let colliding_row = |method: &str| -> Value {
            colliding_catalog["methods"]
                .as_array()
                .expect("methods array")
                .iter()
                .find(|row| row["method"] == json!(method))
                .unwrap_or_else(|| panic!("missing {method}: {colliding_catalog}"))
                .clone()
        };
        for bare_method in [TERMINAL_LIST_METHOD, TERMINAL_SEARCH_METHOD] {
            assert_eq!(
                colliding_row(bare_method)["servable"],
                json!(true),
                "{bare_method}: {colliding_catalog}"
            );
        }
        assert_eq!(
            colliding_row(TERMINAL_LIST_METHOD)["servable"],
            json!(true),
            "{colliding_catalog}"
        );
        // A colliding alias stays unroutable for the registered endpoints, so the
        // Rex/Tmux admission helper keeps reporting `run` as unservable there.
        assert!(!crate::runtime_adapter::none_terminal_method_servable(
            TERMINAL_RUN_METHOD,
            Some(&colliding)
        ));

        let mut reserved_only = crate::config::TerminalsConfig::default();
        reserved_only
            .rex
            .insert("core".to_owned(), "/absent-rex.sock".to_owned());
        assert!(!crate::runtime_adapter::none_terminal_method_servable(
            TERMINAL_RUN_METHOD,
            Some(&reserved_only)
        ));

        // 7. Built-in `core:`/`tui:` selections under `none` are probed against
        //    real endpoints (no longer hard-banned with `terminal_runtime_not_configured`).
        for (id, target, expected_code) in [
            (7_u64, "core:t1", "herdr_core_unreachable"),
            (8, "tui:w1:p1", "herdr_tui_unreachable"),
        ] {
            let read = call_terminal(
                id,
                TERMINAL_READ_METHOD,
                &format!("rnn-read-{id}"),
                json!({"target": target}),
            );
            assert_eq!(read["ok"], json!(false), "{target}: {read}");
            assert_eq!(read["code"], json!(expected_code), "{target}: {read}");
        }

        drop(server);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `runtime.backend=none` + a rex target that is not registered: refused
    /// through the same admission point, with zero backend frames.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn none_backend_refuses_unregistered_rex_target_with_zero_calls() {
        let _env_guard = crate::test_env::lock();
        let state = std::sync::Arc::new(std::sync::Mutex::new(B5MockRexState::new()));
        let server = b5_start_stateful_mock_rex(std::sync::Arc::clone(&state)).await;
        let (root, admitted, state_dir, work_dir) = b5_setup_env(
            "noneref",
            "rex-work",
            &server.socket_path,
            crate::config::RuntimeBackend::None,
        );
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        let frames_before = server.received.lock().unwrap().len();

        // Unknown alias: refused by the shared admission check.
        let ghost_run = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "ghost",
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(ghost_run["ok"], json!(false), "{ghost_run}");
        assert_eq!(
            ghost_run["code"],
            json!(crate::runtime_adapter::TERMINAL_RUNTIME_NOT_CONFIGURED_CODE),
            "{ghost_run}"
        );

        // Registered endpoint socket, but the request names an alias that is
        // not registered: still refused before any backend work.
        let ghost_send = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "backend_instance": "ghost",
                "target": format!(
                    "rex:{}/{}",
                    crate::rex_terminal::mock::SESSION_ID,
                    "block:11111111-1111-7111-8111-111111111111"
                ),
                "text": "never-delivered\n",
            }),
        );
        assert_eq!(ghost_send["ok"], json!(false), "{ghost_send}");
        assert_eq!(
            ghost_send["code"],
            json!(crate::runtime_adapter::TERMINAL_RUNTIME_NOT_CONFIGURED_CODE),
            "{ghost_send}"
        );
        assert_eq!(
            ghost_send["delivery_state"],
            json!("not_delivered"),
            "{ghost_send}"
        );

        assert_eq!(
            server.received.lock().unwrap().len(),
            frames_before,
            "refused requests must touch zero backend frames"
        );

        drop(server);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Rex ①: Same attach connection verifies endpoint generation + block identity
    /// before writing; three-state receipt (`sent` / `not_sent` / `unknown`);
    /// unconditional Rex `send` requires explicit `backend_instance` and refuses `if`.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn b5_rex_1_same_attach_connection_verifies_identity_and_reports_three_state_receipt() {
        let _env_guard = crate::test_env::lock();
        let state = std::sync::Arc::new(std::sync::Mutex::new(B5MockRexState::new()));
        let server = b5_start_stateful_mock_rex(std::sync::Arc::clone(&state)).await;
        let (root, admitted, state_dir, work_dir) = b5_setup_env(
            "r1",
            "rex-work",
            &server.socket_path,
            crate::config::RuntimeBackend::Tui,
        );
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);

        // 1. Create a runtime-owned Rex block via `terminal.run` (block_creator verified).
        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
                "label": "owned-label",
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        assert_eq!(created["runtime"], json!("rex"));
        assert_eq!(created["delivery_state"], json!("delivered"));
        assert_eq!(created["receipt_state"], json!("sent"));
        assert_eq!(created["receipt_recorded"], json!(true));
        let terminal_ref = created["terminal_ref"].as_str().unwrap().to_owned();
        let target = created["target"].as_str().unwrap().to_owned();
        assert!(terminal_ref.starts_with("rex_ref_v1|rex-work|"));
        // Verify shell='none' and argv passed via `command` (never raw shell line).
        {
            let st = state.lock().unwrap();
            let create_req = st.last_create_payload.as_ref().expect("create payload");
            let opts = &create_req["initial_windows"][0]["layout"]["block"]["options"];
            assert_eq!(opts["shell"], json!("none"), "{create_req}");
            assert_eq!(opts["command"], json!(["/bin/cat"]), "{create_req}");
        }

        // 2. Text `send` (`write` mode) verifies generation + block identity AND writes
        //    on ONE single attach connection -> `sent`.
        let before_write = server.received.lock().unwrap().len();
        let sent = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
                "text": "hello rex\n",
            }),
        );
        assert_eq!(sent["ok"], json!(true), "{sent}");
        assert_eq!(sent["delivery_state"], json!("delivered"));
        assert_eq!(sent["receipt_state"], json!("sent"));
        assert_eq!(sent["write_receipt"]["state"], json!("sent"));
        assert_eq!(sent["conditional"], json!(false));
        assert_eq!(sent["mode"], json!("write"));
        assert_eq!(sent["bytes_written"], json!(10));
        let write_frames = b5_frame_kinds(&server.received.lock().unwrap()[before_write..]);
        assert_eq!(
            write_frames,
            vec![
                "hello",
                "server.status",
                "session.attach_all",
                "session.list_blocks",
                "block.method:write",
            ],
            "verification and write must happen on ONE single attach connection"
        );

        // 3. Paste mode (`block.event` paste) on the same attach connection -> `accepted`.
        let before_paste = server.received.lock().unwrap().len();
        let pasted = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "target": target,
                "text": "pasted-text\n",
                "mode": "paste",
            }),
        );
        assert_eq!(pasted["ok"], json!(false), "{pasted}");
        assert_eq!(pasted["code"], json!("delivery_accepted"), "{pasted}");
        assert_eq!(pasted["retryable"], json!(false), "{pasted}");
        assert_eq!(pasted["delivery_state"], json!("accepted"));
        assert_eq!(pasted["receipt_state"], json!("accepted"));
        assert_eq!(pasted["bytes_written"], json!(null));
        assert_eq!(pasted["mode"], json!("paste"));
        let paste_frames = b5_frame_kinds(&server.received.lock().unwrap()[before_paste..]);
        assert_eq!(
            paste_frames,
            vec![
                "hello",
                "server.status",
                "session.attach_all",
                "session.list_blocks",
                "block.event",
            ],
            "verification and paste must happen on ONE single attach connection"
        );

        // 4. `not_sent` refusals before any network traffic:
        //    - missing explicit `backend_instance` on Rex unconditional send
        //    - supplying `if` on Rex (no `if` equivalent exists)
        //    - escape sequence / control char in text
        //    - `terminal.keys` on Rex -> write_refused
        //    - HERDR_MCP_READONLY=1
        let frames_before_refusals = server.received.lock().unwrap().len();

        let no_instance = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({"terminal_ref": terminal_ref, "text": "nope"}),
        );
        assert_eq!(no_instance["ok"], json!(false), "{no_instance}");
        assert_eq!(no_instance["code"], json!("invalid_params"));
        assert_eq!(no_instance["delivery_state"], json!("not_delivered"));
        assert_eq!(no_instance["receipt_state"], json!("not_sent"));

        let with_if = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
                "text": "nope",
                "if": "idle",
            }),
        );
        assert_eq!(with_if["ok"], json!(false), "{with_if}");
        assert_eq!(with_if["code"], json!("unsupported"));
        assert_eq!(with_if["delivery_state"], json!("not_delivered"));
        assert_eq!(with_if["receipt_state"], json!("not_sent"));

        let esc_text = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
                "text": "\u{001b}[2J",
            }),
        );
        assert_eq!(esc_text["ok"], json!(false), "{esc_text}");
        assert_eq!(esc_text["code"], json!("invalid_params"));
        assert_eq!(esc_text["receipt_state"], json!("not_sent"));

        let rex_kill_no_instance = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KILL_METHOD,
            &json!({
                "terminal_ref": terminal_ref,
            }),
        );
        assert_eq!(
            rex_kill_no_instance["ok"],
            json!(false),
            "{rex_kill_no_instance}"
        );
        assert_eq!(rex_kill_no_instance["code"], json!("invalid_params"));
        assert_eq!(
            rex_kill_no_instance["delivery_state"],
            json!("not_delivered")
        );

        {
            let _ro_on = crate::test_env::readonly(true);
            let ro_send = terminal_namespace_call(
                Some(&admitted),
                TERMINAL_SEND_METHOD,
                &json!({
                    "backend_instance": "rex-work",
                    "terminal_ref": terminal_ref,
                    "text": "blocked",
                }),
            );
            assert_eq!(ro_send["ok"], json!(false), "{ro_send}");
            assert_eq!(ro_send["code"], json!("readonly_mode"));
            assert_eq!(ro_send["receipt_state"], json!("not_sent"));
        }

        assert_eq!(
            server.received.lock().unwrap().len(),
            frames_before_refusals,
            "all pre-write refusals must touch zero network frames"
        );

        // 5. Server explicit `bad_request` on write -> definite `not_sent`.
        state.lock().unwrap().bad_request_on_write = true;
        let bad_req = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
                "text": "rejected",
            }),
        );
        assert_eq!(bad_req["ok"], json!(false), "{bad_req}");
        assert_eq!(bad_req["code"], json!("bad_request"));
        assert_eq!(bad_req["delivery_state"], json!("not_delivered"));
        assert_eq!(bad_req["receipt_state"], json!("not_sent"));

        drop(server);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Rex ②: Disconnect mid-write, server restart, and detached block ALL return
    /// `unknown` (`retryable: false`) and NEVER resend (including under durable
    /// `client_request_id` replay). Lost `terminal.run` receipt leaves the block unclaimed.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn b5_rex_2_disconnect_restart_and_detached_return_unknown_and_never_resend() {
        let _env_guard = crate::test_env::lock();
        let state = std::sync::Arc::new(std::sync::Mutex::new(B5MockRexState::new()));
        let server = b5_start_stateful_mock_rex(std::sync::Arc::clone(&state)).await;
        let (root, admitted, state_dir, work_dir) = b5_setup_env(
            "r2",
            "rex-work",
            &server.socket_path,
            crate::config::RuntimeBackend::Tui,
        );
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);

        // 1. Lost `terminal.run` receipt on disconnect -> `unknown`, unclaimed.
        state.lock().unwrap().drop_on_create = true;
        let lost_run = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(lost_run["ok"], json!(false), "{lost_run}");
        assert_eq!(lost_run["delivery_state"], json!("unknown"));
        assert_eq!(lost_run["receipt_state"], json!("unknown"));
        assert_eq!(lost_run["receipt_recorded"], json!(false));
        assert_eq!(lost_run["retryable"], json!(false));
        state.lock().unwrap().drop_on_create = false;

        // 2. Normal `terminal.run` creates owned block + durable receipt.
        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        let terminal_ref = created["terminal_ref"].as_str().unwrap().to_owned();
        let target = created["target"].as_str().unwrap().to_owned();

        // Build full MCP context to test durable `client_request_id` never resends `unknown`.
        let state_store = std::sync::Arc::new(std::sync::Mutex::new(
            crate::state_store::StateStore::open_in_dir(&state_dir, "state").unwrap(),
        ));
        let client = crate::herdr::HerdrClient::detached();
        let cache = crate::state_cache::EventCache::detached();
        let exec = crate::exec_sessions::ExecRegistry::new(root.join("exec")).unwrap();
        let prompt =
            crate::prompt::PromptRegistry::with_store_only(std::sync::Arc::clone(&state_store));
        let skill = crate::skill::SkillService::default();
        let backend = crate::runtime_adapter::RuntimeBackendSelection {
            backend: crate::runtime_adapter::RuntimeBackend::Tui,
            source: "test",
            herdr_core_socket: None,
        };
        let ctx = crate::mcp::RuntimeContext {
            client: &client,
            cache: &cache,
            exec: &exec,
            prompt: &prompt,
            skill: &skill,
            state_store: &state_store,
            caller_webchat_control_grants: &[],
            caller_webchat_authorization: None,
            caller_browser_session: None,
            caller_page_assist_grants: &[],
            caller_browser_on_other_device: false,
            caller_relayed_source_turn: None,
            caller_lease_holder_id: None,
            caller_lease_epoch: None,
            caller_lease_token: None,
            local_device_id: Some("ws-b5r2"),
            caller_tailnet_device_id: None,
            browser_actuator: None,
            browser_mutation_gate: None,
            browser_mutation_admission: None,
            runtime_backend: &backend,
            admitted_config: Some(&admitted),
            trusted_local_ipc: true,
            caller_transport_is_relay: false,
            wire_request_id: None,
            request_cancellation: None,
        };
        let call_body = |req: Value| -> Value {
            let resp = crate::mcp::handle(&req, &ctx).unwrap();
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
        };

        // 3. Disconnect mid-write -> `unknown`, and replaying the same key NEVER resends.
        state.lock().unwrap().drop_on_write = true;
        let disc_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "herdr_call",
                "arguments": {
                    "method": TERMINAL_SEND_METHOD,
                    "client_request_id": "b5r2-disconnect-0001",
                    "params": {
                        "backend_instance": "rex-work",
                        "terminal_ref": terminal_ref,
                        "text": "uncertain-write\n",
                    }
                }
            }
        });
        let disc_first = call_body(disc_req.clone());
        assert_eq!(disc_first["ok"], json!(false), "{disc_first}");
        assert_eq!(disc_first["delivery_state"], json!("unknown"));
        assert_eq!(disc_first["receipt_state"], json!("unknown"));
        assert_eq!(disc_first["retryable"], json!(false));
        assert_eq!(state.lock().unwrap().write_calls, 1);

        let disc_replay = call_body(disc_req);
        assert_eq!(disc_replay["ok"], json!(false), "{disc_replay}");
        assert_eq!(
            state.lock().unwrap().write_calls,
            1,
            "disconnect unknown outcome must NEVER be resent on replay"
        );
        state.lock().unwrap().drop_on_write = false;

        // 4. Block detached -> `unknown`, zero write frames sent.
        state.lock().unwrap().owned_placement = "detached".to_owned();
        let detached = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "target": target,
                "text": "must-not-write-detached\n",
            }),
        );
        assert_eq!(detached["ok"], json!(false), "{detached}");
        assert_eq!(detached["code"], json!("block_detached"));
        assert_eq!(detached["delivery_state"], json!("unknown"));
        assert_eq!(detached["receipt_state"], json!("unknown"));
        assert_eq!(detached["retryable"], json!(false));
        assert_eq!(
            state.lock().unwrap().write_calls,
            1,
            "detached block must receive ZERO write frames"
        );
        state.lock().unwrap().owned_placement = "placed".to_owned();

        // 5. Server restart (new instance_id + started_at) -> `unknown`, zero write frames sent.
        {
            let mut st = state.lock().unwrap();
            st.instance_id = "22222222-3333-4444-8555-666666666666".to_owned();
            st.started_at = "2026-12-04T09:00:00Z".to_owned();
        }
        let restarted = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "target": target,
                "text": "must-not-write-restarted\n",
            }),
        );
        assert_eq!(restarted["ok"], json!(false), "{restarted}");
        assert_eq!(restarted["code"], json!("server_restarted"));
        assert_eq!(restarted["delivery_state"], json!("unknown"));
        assert_eq!(restarted["receipt_state"], json!("unknown"));
        assert_eq!(restarted["retryable"], json!(false));
        assert_eq!(
            state.lock().unwrap().write_calls,
            1,
            "restarted server must receive ZERO write frames"
        );

        drop(server);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Rex ③: Only blocks self-created via `block_creator` with a matching durable
    /// creation receipt may be written; user blocks (even with identical labels) and
    /// label-based selectors are refused (G3); missing `block_creator` flavor fails closed.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn b5_rex_3_only_block_creator_self_created_blocks_authorized_labels_and_user_blocks_refused()
     {
        let _env_guard = crate::test_env::lock();
        let state = std::sync::Arc::new(std::sync::Mutex::new(B5MockRexState::new()));
        let server = b5_start_stateful_mock_rex(std::sync::Arc::clone(&state)).await;
        let (root, admitted, state_dir, work_dir) = b5_setup_env(
            "r3",
            "rex-work",
            &server.socket_path,
            crate::config::RuntimeBackend::Tui,
        );
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);

        // 1. Missing `com.superlogical.terminal.shell` in `block_creator.list` -> refused.
        state.lock().unwrap().omit_shell_creator = true;
        let no_flavor = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(no_flavor["ok"], json!(false), "{no_flavor}");
        assert_eq!(no_flavor["code"], json!("unsupported"));
        assert_eq!(no_flavor["receipt_state"], json!("not_sent"));
        assert!(
            state.lock().unwrap().last_create_payload.is_none(),
            "session.create must not be called when block_creator lacks shell flavor"
        );
        state.lock().unwrap().omit_shell_creator = false;

        // 2. Self-create owned block with label "owned-label" (identical to user block's label).
        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
                "label": "owned-label",
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        let owned_target = created["target"].as_str().unwrap().to_owned();

        // 3. User block with IDENTICAL label "owned-label" but NO creation receipt -> refused offline!
        let frames_before = server.received.lock().unwrap().len();
        let user_target = crate::rex_terminal::canonical_address(
            crate::rex_terminal::mock::SESSION_ID,
            crate::rex_terminal::mock::BLOCK_ID,
        );
        let user_refused = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "target": user_target,
                "text": "must-not-touch-user-block\n",
            }),
        );
        assert_eq!(user_refused["ok"], json!(false), "{user_refused}");
        assert_eq!(user_refused["code"], json!("creation_receipt_missing"));
        assert_eq!(user_refused["delivery_state"], json!("not_delivered"));
        assert_eq!(user_refused["receipt_state"], json!("not_sent"));

        // 4. Human label selector -> refused offline (labels never authorize writes).
        let label_refused = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "target": "rex:rex-work/amber-vale/owned-label",
                "text": "must-not-use-label\n",
            }),
        );
        assert_eq!(label_refused["ok"], json!(false), "{label_refused}");
        assert_eq!(label_refused["code"], json!("invalid_target"));
        assert_eq!(label_refused["delivery_state"], json!("not_delivered"));
        assert_eq!(label_refused["receipt_state"], json!("not_sent"));
        assert_eq!(
            server.received.lock().unwrap().len(),
            frames_before,
            "user-block and label-selector refusals must touch ZERO network frames"
        );
        assert_eq!(state.lock().unwrap().write_calls, 0);

        // 5. Owned self-created block succeeds.
        let ok_send = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "target": owned_target,
                "text": "authorized-only\n",
            }),
        );
        assert_eq!(ok_send["ok"], json!(true), "{ok_send}");
        assert_eq!(ok_send["receipt_state"], json!("sent"));
        assert_eq!(state.lock().unwrap().write_calls, 1);

        drop(server);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Rex ④: Live acceptance test against this Mac's Rex 2256 server in a
    /// self-created isolated Rex session. Destroys every session/block it creates
    /// via a RAII guard and never touches any pre-existing user session or block.
    #[cfg(unix)]
    #[test]
    #[ignore = "requires REX_LIVE_SOCKET and REX_LIVE_CLI; runs on real Rex 2256 in an isolated session and cleans up"]
    fn b5_rex_4_live_rex_2256_isolated_session_roundtrip() {
        let Ok(socket_raw) = std::env::var("REX_LIVE_SOCKET") else {
            eprintln!("SKIPPED: REX_LIVE_SOCKET unset");
            return;
        };
        let Ok(rex_cli) = std::env::var("REX_LIVE_CLI") else {
            eprintln!("SKIPPED: REX_LIVE_CLI unset");
            return;
        };
        let socket_path = std::path::PathBuf::from(&socket_raw);
        assert!(
            socket_path.exists(),
            "REX_LIVE_SOCKET does not exist: {}",
            socket_path.display()
        );

        struct LiveSessionCleanup {
            rex_cli: String,
            session_ids: Vec<String>,
            root: std::path::PathBuf,
        }
        impl LiveSessionCleanup {
            fn destroy_sessions(&mut self) {
                for sid in self.session_ids.drain(..) {
                    let _ = std::process::Command::new(&self.rex_cli)
                        .args([
                            "--autostart=false",
                            "api",
                            "call",
                            "-s",
                            &sid,
                            "session.destroy",
                            &json!({"session_id": sid}).to_string(),
                        ])
                        .output();
                }
            }
        }
        impl Drop for LiveSessionCleanup {
            fn drop(&mut self) {
                self.destroy_sessions();
                let _ = std::fs::remove_dir_all(&self.root);
            }
        }

        let _env_guard = crate::test_env::lock();
        let (root, admitted, state_dir, work_dir) = b5_setup_env(
            "r4live",
            "local-rex",
            &socket_path,
            crate::config::RuntimeBackend::Tui,
        );
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);

        let mut cleanup = LiveSessionCleanup {
            rex_cli: rex_cli.clone(),
            session_ids: Vec::new(),
            root: root.clone(),
        };

        // 1. Create an isolated Rex session + placed block via `terminal.run`.
        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "local-rex",
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
                "session_label": "herdr-b5-live-iso",
                "label": "b5-owned-1",
            }),
        );
        assert_eq!(
            created["ok"],
            json!(true),
            "live terminal.run failed: {created}"
        );
        assert_eq!(created["delivery_state"], json!("delivered"));
        assert_eq!(created["receipt_state"], json!("sent"));
        assert_eq!(created["receipt_recorded"], json!(true));
        let session_id = created["session_id"].as_str().unwrap().to_owned();
        cleanup.session_ids.push(session_id.clone());
        let owned_ref_1 = created["terminal_ref"].as_str().unwrap().to_owned();
        let owned_target_1 = created["target"].as_str().unwrap().to_owned();

        // 2. Open a second runtime-owned block in the SAME isolated session (`session.new_window`, focus=false).
        let created_2 = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "local-rex",
                "session_id": session_id,
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
                "label": "b5-owned-2",
            }),
        );
        assert_eq!(
            created_2["ok"],
            json!(true),
            "second live terminal.run failed: {created_2}"
        );
        let owned_block_2 = created_2["block_id"].as_str().unwrap().to_owned();
        let owned_ref_2 = created_2["terminal_ref"].as_str().unwrap().to_owned();

        // 3. Send via `write` AND `paste` to block 1, then read back via `terminal.read`.
        let write_marker = "B5_LIVE_WRITE_OK_2256";
        let paste_marker = "B5_LIVE_PASTE_OK_2256";
        let sent_write = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "backend_instance": "local-rex",
                "terminal_ref": owned_ref_1,
                "text": format!("{write_marker}\n"),
                "mode": "write",
            }),
        );
        assert_eq!(
            sent_write["ok"],
            json!(true),
            "live write failed: {sent_write}"
        );
        assert_eq!(sent_write["receipt_state"], json!("sent"));

        let sent_paste = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "backend_instance": "local-rex",
                "target": owned_target_1,
                "text": format!("{paste_marker}\n"),
                "mode": "paste",
            }),
        );
        assert_eq!(
            sent_paste["ok"],
            json!(true),
            "live paste failed: {sent_paste}"
        );
        assert_eq!(sent_paste["receipt_state"], json!("sent"));

        let wait_until = Instant::now() + Duration::from_secs(5);
        let mut saw_both = false;
        let mut last_content = String::new();
        while Instant::now() < wait_until {
            let read = terminal_namespace_call(
                Some(&admitted),
                TERMINAL_READ_METHOD,
                &json!({ "terminal_ref": owned_ref_1 }),
            );
            assert_eq!(read["ok"], json!(true), "live read failed: {read}");
            last_content = read["content"].as_str().unwrap_or_default().to_owned();
            if last_content.contains(write_marker) && last_content.contains(paste_marker) {
                saw_both = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            saw_both,
            "expected both write and paste markers in live Rex 2256 read output; got: {last_content:?}"
        );

        // 4. Create an unowned block INSIDE OUR OWN isolated session via rex CLI (no creation receipt)
        //    and verify `terminal.send` refuses it with `creation_receipt_missing`.
        let unowned_out = std::process::Command::new(&rex_cli)
            .args([
                "--autostart=false",
                "api",
                "call",
                "-s",
                &session_id,
                "session.new_window",
                &json!({
                    "session_id": session_id,
                    "focus": false,
                    "layout": {
                        "block": {
                            "flavor": "com.superlogical.terminal.shell",
                            "label": "b5-owned-1",
                            "options": {
                                "shell": "none",
                                "command": ["/bin/cat"],
                                "cwd": work_dir.to_string_lossy(),
                            }
                        }
                    }
                })
                .to_string(),
            ])
            .output()
            .expect("create unowned test block in isolated session");
        assert!(
            unowned_out.status.success(),
            "failed to create unowned test block: {}",
            String::from_utf8_lossy(&unowned_out.stderr)
        );
        let unowned_json: Value = serde_json::from_slice(&unowned_out.stdout).unwrap();
        let unowned_block = unowned_json["block_ids"][0].as_str().unwrap();
        let unowned_target = crate::rex_terminal::canonical_address(&session_id, unowned_block);
        let refused_user = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "backend_instance": "local-rex",
                "target": unowned_target,
                "text": "NEVER_IN_UNOWNED_BLOCK\n",
            }),
        );
        assert_eq!(refused_user["ok"], json!(false), "{refused_user}");
        assert_eq!(refused_user["code"], json!("creation_receipt_missing"));
        assert_eq!(refused_user["receipt_state"], json!("not_sent"));
        let unowned_read = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_READ_METHOD,
            &json!({ "backend_instance": "local-rex", "target": unowned_target }),
        );
        assert_eq!(unowned_read["ok"], json!(true), "{unowned_read}");
        assert!(
            !unowned_read["content"]
                .as_str()
                .unwrap_or_default()
                .contains("NEVER_IN_UNOWNED_BLOCK"),
            "unowned block must receive zero input: {unowned_read}"
        );

        // 5. Detach owned block 2 on the live Rex 2256 server -> `terminal.send` returns `unknown`!
        let detach_out = std::process::Command::new(&rex_cli)
            .args([
                "--autostart=false",
                "api",
                "call",
                "-s",
                &session_id,
                "session.detach_block",
                &json!({ "session_id": session_id, "block_id": owned_block_2 }).to_string(),
            ])
            .output()
            .expect("detach owned block 2");
        assert!(
            detach_out.status.success(),
            "detach_block failed: {}",
            String::from_utf8_lossy(&detach_out.stderr)
        );
        let detached_send = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "backend_instance": "local-rex",
                "terminal_ref": owned_ref_2,
                "text": "NEVER_IN_DETACHED_BLOCK\n",
            }),
        );
        assert_eq!(detached_send["ok"], json!(false), "{detached_send}");
        assert_eq!(detached_send["code"], json!("block_detached"));
        assert_eq!(detached_send["delivery_state"], json!("unknown"));
        assert_eq!(detached_send["receipt_state"], json!("unknown"));
        assert_eq!(detached_send["retryable"], json!(false));

        // 6. Explicitly destroy our isolated session and confirm zero test sessions remain.
        cleanup.destroy_sessions();
        let listed_after = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_LIST_METHOD,
            &json!({ "backend_instance": "local-rex" }),
        );
        assert_eq!(listed_after["ok"], json!(true), "{listed_after}");
        let remaining_ours = listed_after["terminals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| {
                t["target"]
                    .as_str()
                    .is_some_and(|s| s.contains(&session_id))
            });
        assert!(
            !remaining_ours,
            "isolated test session {session_id} must be completely cleaned up: {listed_after}"
        );
        drop(cleanup);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn remote_allowlist_filters_rex_bare_search_and_endpoint_budget() {
        use crate::rex_terminal::mock::{
            BLOCK_ID, MockBehavior, MockServer, Responder, SESSION_ID,
        };
        use std::sync::{Arc, Mutex};

        const BLOCK_B_ID: &str = "block:01a23511-92d6-7eff-9bfd-42dd4bb4a999";
        const SECRET_SESSION_ID: &str = "session:01a23511-92d6-7a87-880e-8d4fe7c77999";
        const SECRET_BLOCK_ID: &str = "block:01a23511-92d6-7eff-9bfd-42dd4bb4a888";

        let format_blocks = Arc::new(Mutex::new(Vec::<String>::new()));
        let format_blocks_cb = Arc::clone(&format_blocks);
        let work_server = MockServer::start(move |socket_path| {
            let status = json!({
                "pid": 4242,
                "instance_id": crate::rex_terminal::mock::MOCK_INSTANCE,
                "host_id": "99999999-8888-4777-8666-555555555555",
                "started_at": "2026-12-02T04:00:00Z",
                "exit_empty": true,
                "session_count": 2,
                "tailscale": {"state": "disabled", "allow_tailnet_members": false},
                "api_revision": 24,
                "listeners": [{
                    "endpoint": format!("unix://{}", socket_path.display()),
                    "addresses": [socket_path.display().to_string()],
                    "transport": "unix",
                    "admission": "peer_credentials",
                    "primary": true,
                }],
            });
            MockBehavior {
                server_oldest_revision: 0,
                server_newest_revision: 24,
                drop_after_welcome: false,
                received: Arc::new(Mutex::new(Vec::new())),
                handler: Arc::new(move |method: &str, payload: &Value| match method {
                    "server.status" => Responder::payload(status.clone()),
                    "session.attach_all" | "session.list" => Responder::payload(json!({
                        "sessions": [
                            {"session_id": SECRET_SESSION_ID, "label": "hidden-session"},
                            {"session_id": SESSION_ID, "label": "work-session"},
                        ],
                    })),
                    "session.view" => {
                        let sid = payload
                            .get("session_id")
                            .and_then(Value::as_str)
                            .unwrap_or(SESSION_ID);
                        Responder::payload(json!({
                            "revision": 3,
                            "session_id": sid,
                            "label": "work-session",
                            "active_window_id": "window:01a23511-92d6-7090-9d65-6ea2dc728588",
                            "windows": [],
                        }))
                    }
                    "session.list_blocks" => {
                        let sid = payload
                            .get("session_id")
                            .and_then(Value::as_str)
                            .unwrap_or(SESSION_ID);
                        let blocks = if sid == SECRET_SESSION_ID {
                            vec![json!({
                                "block_id": SECRET_BLOCK_ID,
                                "label": "secret",
                                "creator_name": "com.superlogical.terminal",
                                "flavor": "com.superlogical.terminal.shell",
                                "host_id": "99999999-8888-4777-8666-555555555555",
                                "placement": "placed",
                                "window_id": "window:01a23511-92d6-7090-9d65-6ea2dc728588",
                            })]
                        } else {
                            // Unlisted B intentionally precedes allowed A.
                            vec![
                                json!({
                                    "block_id": BLOCK_B_ID,
                                    "label": "shell-b",
                                    "creator_name": "com.superlogical.terminal",
                                    "flavor": "com.superlogical.terminal.shell",
                                    "host_id": "99999999-8888-4777-8666-555555555555",
                                    "placement": "placed",
                                    "window_id": "window:01a23511-92d6-7090-9d65-6ea2dc728588",
                                }),
                                json!({
                                    "block_id": BLOCK_ID,
                                    "label": "shell-a",
                                    "creator_name": "com.superlogical.terminal",
                                    "flavor": "com.superlogical.terminal.shell",
                                    "host_id": "99999999-8888-4777-8666-555555555555",
                                    "placement": "placed",
                                    "window_id": "window:01a23511-92d6-7090-9d65-6ea2dc728588",
                                }),
                            ]
                        };
                        Responder::payload(json!({ "blocks": blocks }))
                    }
                    "block.method" => {
                        let block_method =
                            payload.get("method").and_then(Value::as_str).unwrap_or("");
                        let bid = payload
                            .get("block_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        match block_method {
                            "format" => {
                                format_blocks_cb.lock().unwrap().push(bid.to_owned());
                                let content = if bid == BLOCK_ID {
                                    "REX_NEEDLE REX_ALLOWED_A"
                                } else {
                                    "REX_NEEDLE REX_SECRET_B"
                                };
                                Responder::payload(json!({
                                    "content": content,
                                    "total": content.len() as u64,
                                    "eof": true,
                                }))
                            }
                            _ => Responder::payload(json!({})),
                        }
                    }
                    other => Responder::error("method_not_found", 404, other),
                }),
            }
        })
        .await;
        let (secret_server, secret_socket) =
            start_mock_rex("REX_NEEDLE REX_UNLISTED_ENDPOINT").await;

        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert(
            "work".to_owned(),
            work_server.socket_path.to_string_lossy().into_owned(),
        );
        terminals.rex.insert("secret_rex".to_owned(), secret_socket);
        terminals.remote_read_allowlist.insert(
            "work".to_owned(),
            crate::config::TerminalRemoteReadGrant {
                objects: vec![format!("{SESSION_ID}/{BLOCK_ID}")],
            },
        );
        let allowlist = RemoteTerminalAllowlist::from_config(&terminals).unwrap();
        let access = TerminalReadAccess::RemoteAllowlist(&allowlist);
        let deadline = Instant::now() + TERMINAL_OVERALL_DEADLINE;

        // Remote read & get of B are refused before any WebSocket frame is sent.
        let frames_before_b = work_server.received.lock().unwrap().len();
        for method in [TERMINAL_READ_METHOD, TERMINAL_GET_METHOD] {
            let refused_b = terminal_readonly_call_with_access_and_deadline(
                &terminals,
                &CoreEndpointConfig::Disabled,
                &TuiEndpointConfig::Disabled,
                access,
                method,
                &json!({"target": format!("rex:{SESSION_ID}/{BLOCK_B_ID}")}),
                deadline,
            );
            assert_eq!(refused_b["ok"], json!(false), "{method}: {refused_b}");
            assert_eq!(
                refused_b["code"],
                json!("remote_object_not_allowed"),
                "{method}: {refused_b}"
            );
        }
        assert_eq!(work_server.received.lock().unwrap().len(), frames_before_b);

        // Remote get of A resolves metadata without formatting any block body.
        let get_a = terminal_readonly_call_with_access_and_deadline(
            &terminals,
            &CoreEndpointConfig::Disabled,
            &TuiEndpointConfig::Disabled,
            access,
            TERMINAL_GET_METHOD,
            &json!({"target": format!("rex:{SESSION_ID}/{BLOCK_ID}")}),
            deadline,
        );
        assert_eq!(get_a["ok"], json!(true), "{get_a}");
        assert_eq!(
            get_a["canonical"],
            json!(format!("rex:{SESSION_ID}/{BLOCK_ID}"))
        );
        assert!(get_a.get("content").is_none() && get_a.get("text").is_none());
        assert!(format_blocks.lock().unwrap().is_empty());
        assert_eq!(secret_server.received.lock().unwrap().len(), 0);

        // Remote bare list & bare search (max_panes=1) include only A on `work`,
        // never read B, and never touch `secret_rex`.
        let list_res = terminal_readonly_call_with_access_and_deadline(
            &terminals,
            &CoreEndpointConfig::Disabled,
            &TuiEndpointConfig::Disabled,
            access,
            TERMINAL_LIST_METHOD,
            &json!({"limit": 1}),
            deadline,
        );
        assert_eq!(list_res["ok"], json!(true), "{list_res}");
        assert_eq!(list_res["endpoints"].as_array().unwrap().len(), 1);
        assert_eq!(list_res["endpoints"][0]["backend_instance"], json!("work"));
        assert_eq!(list_res["endpoints"][0]["block_count"], json!(1));
        assert_eq!(list_res["returned_count"], json!(1));
        assert_eq!(list_res["total_count"], json!(1));
        assert_eq!(
            list_res["terminals"][0]["canonical"],
            json!(format!("rex:{SESSION_ID}/{BLOCK_ID}"))
        );

        let search_res = terminal_readonly_call_with_access_and_deadline(
            &terminals,
            &CoreEndpointConfig::Disabled,
            &TuiEndpointConfig::Disabled,
            access,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "REX_NEEDLE", "max_panes": 1}),
            deadline,
        );
        assert_eq!(search_res["ok"], json!(true), "{search_res}");
        assert_eq!(search_res["searched_panes"], json!(1));
        assert_eq!(search_res["panes_truncated"], json!(false));
        assert_eq!(search_res["match_count"], json!(1));
        assert!(
            search_res["matches"][0]["line"]
                .as_str()
                .unwrap_or_default()
                .contains("REX_ALLOWED_A")
        );
        assert_eq!(
            *format_blocks.lock().unwrap(),
            vec![BLOCK_ID.to_owned()],
            "unlisted Rex blocks must never be read"
        );
        assert_eq!(
            secret_server.received.lock().unwrap().len(),
            0,
            "unlisted Rex endpoint must never be contacted"
        );

        // Explicit read of A without `backend_instance` disambiguates cleanly
        // because `secret_rex` is invisible to the remote caller.
        let read_a = terminal_readonly_call_with_access_and_deadline(
            &terminals,
            &CoreEndpointConfig::Disabled,
            &TuiEndpointConfig::Disabled,
            access,
            TERMINAL_READ_METHOD,
            &json!({"target": format!("rex:{SESSION_ID}/{BLOCK_ID}")}),
            deadline,
        );
        assert_eq!(read_a["ok"], json!(true), "{read_a}");
        assert!(
            read_a["content"]
                .as_str()
                .unwrap_or_default()
                .contains("REX_ALLOWED_A"),
            "{read_a}"
        );

        drop(work_server);
        drop(secret_server);
    }

    // -----------------------------------------------------------------------
    // 1.5 Slice B7: tmux managed-pane write acceptance tests (two temp sockets)
    // -----------------------------------------------------------------------

    #[cfg(unix)]
    struct B7TmuxSocketFixture {
        tmux_bin: std::path::PathBuf,
        socket: std::path::PathBuf,
        // Guard is declared after `socket` and dropped after `Drop::drop` runs
        // `kill-server`, ensuring the temp Unix socket is always cleaned up.
        _sock_guard: crate::test_env::TempUnixSocketGuard,
    }

    #[cfg(unix)]
    impl B7TmuxSocketFixture {
        fn new(tmux_bin: &std::path::Path, socket: std::path::PathBuf) -> Self {
            let sock_guard = crate::test_env::TempUnixSocketGuard::file(&socket);
            Self {
                tmux_bin: tmux_bin.to_path_buf(),
                socket,
                _sock_guard: sock_guard,
            }
        }

        fn run_setup(&self, args: &[&str]) {
            let mut cmd = std::process::Command::new(&self.tmux_bin);
            cmd.env_remove("TMUX").env_remove("TMUX_PANE");
            cmd.arg("-f")
                .arg("/dev/null")
                .arg("-S")
                .arg(&self.socket)
                .args(args);
            let out = cmd.output().expect("tmux setup command");
            assert!(
                out.status.success(),
                "tmux setup {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            if matches!(args.first().copied(), Some("new-session")) {
                crate::test_env::ensure_tmux_server_watchdog(&self.tmux_bin, &self.socket)
                    .expect("arm tmux server watchdog");
            }
        }

        fn run_no_start(&self, args: &[&str]) -> std::process::Output {
            let mut cmd = std::process::Command::new(&self.tmux_bin);
            cmd.env_remove("TMUX").env_remove("TMUX_PANE");
            cmd.arg("-N").arg("-S").arg(&self.socket).args(args);
            cmd.output().expect("tmux -N command")
        }

        fn start_user_pane(&self, session: &str) {
            self.run_setup(&[
                "new-session",
                "-d",
                "-x",
                "200",
                "-y",
                "50",
                "-s",
                session,
                "--",
                "/bin/sh",
                "-c",
                "exec cat",
            ]);
        }

        fn kill_server(&self) {
            let _ = self.run_no_start(&["kill-server"]);
        }
    }

    #[cfg(unix)]
    impl Drop for B7TmuxSocketFixture {
        fn drop(&mut self) {
            self.kill_server();
        }
    }

    #[cfg(unix)]
    fn b7_tmux_binary_or_skip() -> Option<std::path::PathBuf> {
        let Ok(tmux_bin) = resolve_tmux_binary() else {
            eprintln!("skip: tmux not installed; skipping live tmux managed-write test");
            return None;
        };
        let out = std::process::Command::new(&tmux_bin)
            .arg("-V")
            .output()
            .ok()?;
        let version_text = String::from_utf8_lossy(&out.stdout);
        let raw_ver = version_text
            .trim()
            .strip_prefix("tmux ")
            .unwrap_or(version_text.trim());
        match crate::tmux_terminal::parse_tmux_version(raw_ver) {
            Some(ver) if ver >= crate::tmux_terminal::TMUX_MIN_VERSION => Some(tmux_bin),
            _ => {
                eprintln!(
                    "skip: tmux version '{raw_ver}' is below minimum {}.{}",
                    crate::tmux_terminal::TMUX_MIN_VERSION.0,
                    crate::tmux_terminal::TMUX_MIN_VERSION.1
                );
                None
            }
        }
    }

    #[cfg(unix)]
    fn b7_setup_dir(tag: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let base = if std::path::Path::new("/private/tmp").is_dir() {
            std::path::PathBuf::from("/private/tmp")
        } else {
            std::env::temp_dir()
        };
        let root = base.join(format!(
            "hm-b7-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        (root, state_dir, work_dir)
    }

    #[cfg(unix)]
    fn b7_write_config(
        root: &std::path::Path,
        sockets: &[(&str, &std::path::Path)],
    ) -> AdmittedBackendConfig {
        let config_path = root.join("config.json");
        let mut cfg = Config::default();
        for (alias, sock) in sockets {
            cfg.terminals
                .tmux
                .insert((*alias).to_owned(), sock.to_string_lossy().into_owned());
            cfg.terminals.tmux_write_opt_in.insert((*alias).to_owned());
        }
        std::fs::write(&config_path, cfg.render()).unwrap();
        AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        )
    }

    #[cfg(unix)]
    fn b7_poll_pane_contains(
        admitted: &AdmittedBackendConfig,
        terminal_ref: &str,
        needle: &str,
    ) -> String {
        // Same ceiling rationale as the other observation loops: pane text
        // appears asynchronously through the tmux server, and spawn/command
        // latency under parallel-suite load measurably exceeds 5s in bursts.
        // A match returns immediately; the window only bounds the miss case.
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut interval = Duration::from_millis(10);
        let mut last = String::new();
        while Instant::now() < deadline {
            let read = terminal_namespace_call(
                Some(admitted),
                TERMINAL_READ_METHOD,
                &json!({"terminal_ref": terminal_ref, "source": "visible"}),
            );
            if read["ok"] == json!(true) {
                last = read["text"].as_str().unwrap_or_default().to_owned();
                if last.contains(needle) {
                    return last;
                }
            }
            // Bounded backoff instead of a busy yield loop: every iteration
            // spawns at least one tmux CLI process per endpoint, and parallel
            // test binaries polling at full rate multiply into a fork/exec
            // storm that degrades the tmux servers under test past their own
            // command deadlines.
            thread::sleep(interval);
            interval = (interval * 2).min(Duration::from_millis(100));
        }
        last
    }

    /// B7 main path across two isolated temp tmux sockets:
    /// `run` (durable receipt + idempotent replay) -> `send` literal text (no implicit Enter,
    /// special chars intact, idempotent replay) -> `read` back shows text -> `keys` with
    /// explicit submit gate -> cross-socket `%N` refused -> `kill` own pane leaves user panes
    /// on both sockets intact.
    #[cfg(unix)]
    #[test]
    fn b7_tmux_managed_main_path_run_send_keys_read_and_kill_across_two_sockets() {
        let Some(tmux_bin) = b7_tmux_binary_or_skip() else {
            return;
        };
        let _env_guard = crate::test_env::lock();
        let (root, state_dir, work_dir) = b7_setup_dir("main");
        let sock_a_path = root.join("a.sock");
        let sock_b_path = root.join("b.sock");
        let sock_a = B7TmuxSocketFixture::new(&tmux_bin, sock_a_path.clone());
        let sock_b = B7TmuxSocketFixture::new(&tmux_bin, sock_b_path.clone());
        sock_a.start_user_pane("usera");
        sock_b.start_user_pane("userb");
        // Also create a second user pane on sock_b so `%1` collides with sock_a's managed `%1`.
        sock_b.run_setup(&[
            "new-window",
            "-d",
            "-t",
            "userb",
            "--",
            "/bin/sh",
            "-c",
            "exec cat",
        ]);

        let admitted =
            b7_write_config(&root, &[("sock-a", &sock_a_path), ("sock-b", &sock_b_path)]);
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);

        let state_store = std::sync::Arc::new(std::sync::Mutex::new(
            crate::state_store::StateStore::open_in_dir(&state_dir, "state").unwrap(),
        ));
        let client = crate::herdr::HerdrClient::detached();
        let cache = crate::state_cache::EventCache::detached();
        let exec = crate::exec_sessions::ExecRegistry::new(root.join("exec")).unwrap();
        let prompt =
            crate::prompt::PromptRegistry::with_store_only(std::sync::Arc::clone(&state_store));
        let skill = crate::skill::SkillService::default();
        let backend = crate::runtime_adapter::RuntimeBackendSelection {
            backend: crate::runtime_adapter::RuntimeBackend::Tui,
            source: "test",
            herdr_core_socket: None,
        };
        let ctx = crate::mcp::RuntimeContext {
            client: &client,
            cache: &cache,
            exec: &exec,
            prompt: &prompt,
            skill: &skill,
            state_store: &state_store,
            caller_webchat_control_grants: &[],
            caller_webchat_authorization: None,
            caller_browser_session: None,
            caller_page_assist_grants: &[],
            caller_browser_on_other_device: false,
            caller_relayed_source_turn: None,
            caller_lease_holder_id: None,
            caller_lease_epoch: None,
            caller_lease_token: None,
            local_device_id: Some("ws-b7-main"),
            caller_tailnet_device_id: None,
            browser_actuator: None,
            browser_mutation_gate: None,
            browser_mutation_admission: None,
            runtime_backend: &backend,
            admitted_config: Some(&admitted),
            trusted_local_ipc: true,
            caller_transport_is_relay: false,
            wire_request_id: None,
            request_cancellation: None,
        };
        let call_mcp = |id: u64, method: &str, key: &str, params: Value| -> Value {
            let req = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {
                    "name": "herdr_call",
                    "arguments": {
                        "method": method,
                        "client_request_id": key,
                        "params": params,
                    }
                }
            });
            let resp = crate::mcp::handle(&req, &ctx).unwrap();
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
        };

        // 1. Create a managed pane on sock-a with durable creation receipt; replay is idempotent.
        let run_params = json!({
            "backend_instance": "sock-a",
            "argv": ["/bin/sh", "-c", "exec cat"],
            "cwd": work_dir.to_string_lossy(),
        });
        let created = call_mcp(1, TERMINAL_RUN_METHOD, "b7-run-0001", run_params.clone());
        assert_eq!(created["ok"], json!(true), "{created}");
        assert_eq!(created["runtime"], json!("tmux"));
        assert_eq!(created["delivery_state"], json!("delivered"));
        assert_eq!(created["receipt_recorded"], json!(true));
        let pane_id = created["pane_id"].as_str().unwrap().to_owned();
        let terminal_ref = created["terminal_ref"].as_str().unwrap().to_owned();
        assert_eq!(created["creation_receipt"]["pane_id"], json!(pane_id));
        assert!(terminal_ref.starts_with("tmux_ref_v1|sock-a|"));
        // Socket path must never leak into the response.
        assert!(
            !serde_json::to_string(&created)
                .unwrap()
                .contains(sock_a_path.to_string_lossy().as_ref())
        );

        let created_replay = call_mcp(2, TERMINAL_RUN_METHOD, "b7-run-0001", run_params);
        assert_eq!(created_replay["ok"], json!(true), "{created_replay}");
        assert_eq!(
            created_replay["deduplicated"],
            json!(true),
            "{created_replay}"
        );
        let list_a = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_LIST_METHOD,
            &json!({"backend_instance": "sock-a"}),
        );
        assert_eq!(
            list_a["terminals"].as_array().unwrap().len(),
            2,
            "idempotent run replay must not spawn a second pane: {list_a}"
        );

        // 2. Send literal text (special chars, no implicit Enter) + verify replay does not duplicate.
        let literal_payload = "B7_LITERAL 'q' ; #(id) \\ok";
        let send_params = json!({
            "terminal_ref": terminal_ref,
            "text": literal_payload,
        });
        let sent = call_mcp(3, TERMINAL_SEND_METHOD, "b7-send-0001", send_params.clone());
        assert_eq!(sent["ok"], json!(true), "{sent}");
        assert_eq!(sent["delivery_state"], json!("delivered"));
        assert_eq!(sent["literal"], json!(true));
        let sent_replay = call_mcp(4, TERMINAL_SEND_METHOD, "b7-send-0001", send_params);
        assert_eq!(sent_replay["ok"], json!(true), "{sent_replay}");
        assert_eq!(sent_replay["deduplicated"], json!(true), "{sent_replay}");

        let content = b7_poll_pane_contains(&admitted, &terminal_ref, literal_payload);
        assert!(
            content.contains(literal_payload),
            "read-back must show sent literal text: {content:?}"
        );
        assert_eq!(
            content.matches(literal_payload).count(),
            1,
            "replayed client_request_id must not send twice, and no implicit Enter should echo a second line: {content:?}"
        );

        // 3. Keys are separate from text; submit requires explicit allow_submit=true.
        let submit_refused = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KEYS_METHOD,
            &json!({"terminal_ref": terminal_ref, "keys": ["enter"]}),
        );
        assert_eq!(submit_refused["ok"], json!(false), "{submit_refused}");
        assert_eq!(
            submit_refused["code"],
            json!("submit_key_authorization_required")
        );
        assert_eq!(submit_refused["delivery_state"], json!("not_delivered"));

        let submit_ok = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KEYS_METHOD,
            &json!({"terminal_ref": terminal_ref, "keys": ["enter"], "allow_submit": true}),
        );
        assert_eq!(submit_ok["ok"], json!(true), "{submit_ok}");
        assert_eq!(submit_ok["delivery_state"], json!("delivered"));
        // After Enter, `cat` echoes a second copy of the line. Same bounded
        // backoff as `b7_poll_pane_contains`: every read spawns tmux CLI
        // processes, and a yield-level poll loop multiplies into a fork/exec
        // storm that degrades the tmux servers under test.
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut interval = Duration::from_millis(10);
        let mut echoed_count = 0usize;
        let mut last_text = String::new();
        while Instant::now() < deadline {
            let read = terminal_namespace_call(
                Some(&admitted),
                TERMINAL_READ_METHOD,
                &json!({"terminal_ref": terminal_ref, "source": "visible"}),
            );
            last_text = read["text"].as_str().unwrap_or_default().to_owned();
            echoed_count = last_text.matches(literal_payload).count();
            if echoed_count >= 2 {
                break;
            }
            thread::sleep(interval);
            interval = (interval * 2).min(Duration::from_millis(100));
        }
        assert!(
            echoed_count >= 2,
            "explicit Enter key should flush cat echo (saw {echoed_count} copies); last pane text: {last_text:?}"
        );

        // 4. Cross-socket isolation: same `%N` on sock-b has no creation receipt -> refused.
        let cross_sock = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "backend_instance": "sock-b",
                "target": format!("tmux:{pane_id}"),
                "text": "WRONG_SOCKET",
            }),
        );
        assert_eq!(cross_sock["ok"], json!(false), "{cross_sock}");
        assert_eq!(cross_sock["code"], json!("creation_receipt_missing"));
        assert_eq!(cross_sock["delivery_state"], json!("not_delivered"));

        // 5. Kill own managed pane on sock-a; user panes on sock-a and sock-b stay alive.
        let killed = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KILL_METHOD,
            &json!({"terminal_ref": terminal_ref}),
        );
        assert_eq!(killed["ok"], json!(true), "{killed}");
        assert_eq!(killed["delivery_state"], json!("delivered"));
        assert_eq!(killed["killed"], json!(true));
        assert_eq!(killed["receipt_reclaimed"], json!(true));

        let list_a_after = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_LIST_METHOD,
            &json!({"backend_instance": "sock-a"}),
        );
        let panes_a = list_a_after["terminals"].as_array().unwrap();
        assert_eq!(
            panes_a.len(),
            1,
            "only user pane should remain on sock-a: {list_a_after}"
        );
        assert_eq!(panes_a[0]["pane_id"], json!("%0"));

        let list_b_after = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_LIST_METHOD,
            &json!({"backend_instance": "sock-b"}),
        );
        assert_eq!(
            list_b_after["terminals"].as_array().unwrap().len(),
            2,
            "sock-b user panes must remain untouched: {list_b_after}"
        );

        drop(sock_a);
        drop(sock_b);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// B7 key failure paths across two isolated temp tmux sockets:
    /// - absent socket never auto-starts a tmux server (`-N`);
    /// - existing user pane refused (`creation_receipt_missing`) for send/keys/kill;
    /// - cross-machine, human selector, `if`, newline, and `HERDR_MCP_READONLY` refused;
    /// - replaced pane id (server restart reusing `%1` AND in-place `respawn-pane -k`
    ///   replacing `pane_pid`) -> `not_delivered`, zero input delivered;
    /// - unknown delivery on ambiguous tmux failure -> `delivery_state: "unknown"`,
    ///   `retryable: false`, and replaying the same `client_request_id` never resends.
    #[cfg(unix)]
    #[test]
    fn b7_tmux_managed_failure_path_user_pane_replaced_pane_and_no_resend_on_unknown() {
        use std::os::unix::fs::PermissionsExt;

        let Some(tmux_bin) = b7_tmux_binary_or_skip() else {
            return;
        };
        let _env_guard = crate::test_env::lock();
        let (root, state_dir, work_dir) = b7_setup_dir("fail");
        let sock_a_path = root.join("a.sock");
        let sock_b_path = root.join("b.sock");
        let sock_absent_path = root.join("absent.sock");
        let sock_a = B7TmuxSocketFixture::new(&tmux_bin, sock_a_path.clone());
        let sock_b = B7TmuxSocketFixture::new(&tmux_bin, sock_b_path.clone());
        let _absent_guard = crate::test_env::TempUnixSocketGuard::file(&sock_absent_path);
        sock_a.start_user_pane("usera");
        sock_b.start_user_pane("userb");

        let admitted = b7_write_config(
            &root,
            &[
                ("sock-a", &sock_a_path),
                ("sock-b", &sock_b_path),
                ("sock-absent", &sock_absent_path),
            ],
        );
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);

        // 1. Absent socket: `run` fails closed without ever starting a tmux server.
        let absent_run = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "sock-absent",
                "argv": ["/bin/sh", "-c", "exec cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(absent_run["ok"], json!(false), "{absent_run}");
        assert_eq!(absent_run["code"], json!("socket_not_found"));
        assert_eq!(absent_run["delivery_state"], json!("not_delivered"));
        assert!(
            !sock_absent_path.exists(),
            "tmux -N must never create or start an absent socket server"
        );

        // 2. Existing user pane `%0` on sock-a is refused for send, keys, and kill.
        for (method, params) in [
            (
                TERMINAL_SEND_METHOD,
                json!({"backend_instance": "sock-a", "target": "tmux:%0", "text": "NOPE"}),
            ),
            (
                TERMINAL_KEYS_METHOD,
                json!({"backend_instance": "sock-a", "target": "tmux:%0", "keys": ["a"]}),
            ),
            (
                TERMINAL_KILL_METHOD,
                json!({"backend_instance": "sock-a", "target": "tmux:%0"}),
            ),
        ] {
            let refused = terminal_namespace_call(Some(&admitted), method, &params);
            assert_eq!(refused["ok"], json!(false), "{method}: {refused}");
            assert_eq!(
                refused["code"],
                json!("creation_receipt_missing"),
                "{method}: {refused}"
            );
            assert_eq!(refused["delivery_state"], json!("not_delivered"));
        }

        // 3. Cross-machine, human selector, `if`, newline, and HERDR_MCP_READONLY are refused.
        let cross_machine = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "machine": "remote-box",
                "backend_instance": "sock-a",
                "argv": ["/bin/sh", "-c", "exec cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(cross_machine["code"], json!("cross_machine_unsupported"));
        assert_eq!(cross_machine["delivery_state"], json!("not_delivered"));

        let human_sel = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({"backend_instance": "sock-a", "target": "tmux:usera:0.0", "text": "hi"}),
        );
        assert_eq!(human_sel["code"], json!("invalid_target"));
        assert_eq!(human_sel["delivery_state"], json!("not_delivered"));

        let with_if = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({"backend_instance": "sock-a", "target": "tmux:%0", "text": "hi", "if": "idle"}),
        );
        assert_eq!(with_if["code"], json!("unsupported"));
        assert_eq!(with_if["delivery_state"], json!("not_delivered"));

        let with_newline = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({"backend_instance": "sock-a", "target": "tmux:%0", "text": "hi\n"}),
        );
        assert_eq!(with_newline["code"], json!("invalid_params"));
        assert_eq!(with_newline["delivery_state"], json!("not_delivered"));

        {
            let _ro_on = crate::test_env::readonly(true);
            let ro_run = terminal_namespace_call(
                Some(&admitted),
                TERMINAL_RUN_METHOD,
                &json!({
                    "backend_instance": "sock-a",
                    "argv": ["/bin/sh", "-c", "exec cat"],
                    "cwd": work_dir.to_string_lossy(),
                }),
            );
            assert_eq!(ro_run["code"], json!("readonly_mode"));
            assert_eq!(ro_run["delivery_state"], json!("not_delivered"));
        }

        // 4. Replaced pane id via server restart on sock-a reusing `%1`.
        let created_a = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "sock-a",
                "argv": ["/bin/sh", "-c", "exec cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created_a["ok"], json!(true), "{created_a}");
        let old_ref_a = created_a["terminal_ref"].as_str().unwrap().to_owned();
        let old_pane_a = created_a["pane_id"].as_str().unwrap().to_owned();
        assert_eq!(old_pane_a, "%1");

        // Kill sock-a's server and start a fresh server on the same socket path with `%0` and `%1`.
        sock_a.kill_server();
        let _ = std::fs::remove_file(&sock_a_path);
        sock_a.start_user_pane("restarted");
        sock_a.run_setup(&[
            "new-window",
            "-d",
            "-t",
            "restarted",
            "--",
            "/bin/sh",
            "-c",
            "exec cat",
        ]);

        for params in [
            json!({"terminal_ref": old_ref_a, "text": "MUST_NOT_LAND"}),
            json!({"backend_instance": "sock-a", "target": "tmux:%1", "text": "MUST_NOT_LAND"}),
        ] {
            let stale = terminal_namespace_call(Some(&admitted), TERMINAL_SEND_METHOD, &params);
            assert_eq!(stale["ok"], json!(false), "{stale}");
            assert_eq!(stale["code"], json!("stale_target"), "{stale}");
            assert_eq!(stale["delivery_state"], json!("not_delivered"));
            assert_eq!(stale["retryable"], json!(false));
        }
        let stale_kill = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KILL_METHOD,
            &json!({"backend_instance": "sock-a", "target": "tmux:%1"}),
        );
        assert_eq!(stale_kill["ok"], json!(false), "{stale_kill}");
        assert_eq!(stale_kill["code"], json!("stale_target"));
        assert_eq!(stale_kill["delivery_state"], json!("not_delivered"));

        let restarted_read = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_READ_METHOD,
            &json!({"backend_instance": "sock-a", "target": "tmux:%1", "source": "visible"}),
        );
        assert_eq!(restarted_read["ok"], json!(true), "{restarted_read}");
        assert!(
            !restarted_read["text"]
                .as_str()
                .unwrap_or_default()
                .contains("MUST_NOT_LAND"),
            "replaced pane after restart must receive zero input: {restarted_read}"
        );

        // 5. Replaced pane id in-place on sock-b (same generation, same `%1`, new `pane_pid`).
        let created_b = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "sock-b",
                "argv": ["/bin/sh", "-c", "exec cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created_b["ok"], json!(true), "{created_b}");
        let pane_b = created_b["pane_id"].as_str().unwrap().to_owned();
        let respawn_out = sock_b.run_no_start(&[
            "respawn-pane",
            "-k",
            "-t",
            &pane_b,
            "--",
            "/bin/sh",
            "-c",
            "exec cat",
        ]);
        assert!(
            respawn_out.status.success(),
            "respawn-pane failed: {}",
            String::from_utf8_lossy(&respawn_out.stderr)
        );
        let replaced_pid = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({
                "backend_instance": "sock-b",
                "target": format!("tmux:{pane_b}"),
                "text": "MUST_NOT_LAND_RESPAWN",
            }),
        );
        assert_eq!(replaced_pid["ok"], json!(false), "{replaced_pid}");
        assert_eq!(
            replaced_pid["code"],
            json!("stale_target"),
            "{replaced_pid}"
        );
        assert_eq!(replaced_pid["delivery_state"], json!("not_delivered"));

        // 6. Unknown delivery on ambiguous write failure + idempotent replay never resends.
        let created_b2 = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "sock-b",
                "argv": ["/bin/sh", "-c", "exec cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created_b2["ok"], json!(true), "{created_b2}");
        let ref_b2 = created_b2["terminal_ref"].as_str().unwrap().to_owned();

        let fake_bin_dir = root.join("fake-bin");
        std::fs::create_dir_all(&fake_bin_dir).unwrap();
        let counter_file = root.join("if-shell-count.log");
        let wrapper_path = fake_bin_dir.join("tmux");
        let wrapper_script = format!(
            "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"if-shell\" ]; then\n    echo x >> '{}'\n    echo 'simulated ambiguous transport drop' >&2\n    exit 1\n  fi\ndone\nexec '{}' \"$@\"\n",
            counter_file.display(),
            tmux_bin.display()
        );
        std::fs::write(&wrapper_path, wrapper_script).unwrap();
        std::fs::set_permissions(&wrapper_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        struct TmuxWriteBinOverrideGuard {
            previous: Option<std::path::PathBuf>,
        }
        impl Drop for TmuxWriteBinOverrideGuard {
            fn drop(&mut self) {
                TMUX_WRITE_BIN_OVERRIDE.with(|slot| *slot.borrow_mut() = self.previous.take());
            }
        }
        let prev_bin =
            TMUX_WRITE_BIN_OVERRIDE.with(|slot| slot.borrow_mut().replace(wrapper_path.clone()));
        let _bin_guard = TmuxWriteBinOverrideGuard { previous: prev_bin };

        let state_store = std::sync::Arc::new(std::sync::Mutex::new(
            crate::state_store::StateStore::open_in_dir(&state_dir, "state").unwrap(),
        ));
        let client = crate::herdr::HerdrClient::detached();
        let cache = crate::state_cache::EventCache::detached();
        let exec = crate::exec_sessions::ExecRegistry::new(root.join("exec")).unwrap();
        let prompt =
            crate::prompt::PromptRegistry::with_store_only(std::sync::Arc::clone(&state_store));
        let skill = crate::skill::SkillService::default();
        let backend = crate::runtime_adapter::RuntimeBackendSelection {
            backend: crate::runtime_adapter::RuntimeBackend::Tui,
            source: "test",
            herdr_core_socket: None,
        };
        let ctx = crate::mcp::RuntimeContext {
            client: &client,
            cache: &cache,
            exec: &exec,
            prompt: &prompt,
            skill: &skill,
            state_store: &state_store,
            caller_webchat_control_grants: &[],
            caller_webchat_authorization: None,
            caller_browser_session: None,
            caller_page_assist_grants: &[],
            caller_browser_on_other_device: false,
            caller_relayed_source_turn: None,
            caller_lease_holder_id: None,
            caller_lease_epoch: None,
            caller_lease_token: None,
            local_device_id: Some("ws-b7-fail"),
            caller_tailnet_device_id: None,
            browser_actuator: None,
            browser_mutation_gate: None,
            browser_mutation_admission: None,
            runtime_backend: &backend,
            admitted_config: Some(&admitted),
            trusted_local_ipc: true,
            caller_transport_is_relay: false,
            wire_request_id: None,
            request_cancellation: None,
        };
        let req = json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": {
                "name": "herdr_call",
                "arguments": {
                    "method": TERMINAL_SEND_METHOD,
                    "client_request_id": "b7-unknown-0001",
                    "params": {
                        "terminal_ref": ref_b2,
                        "text": "UNCERTAIN_WRITE",
                    }
                }
            }
        });
        let first_resp = crate::mcp::handle(&req, &ctx).unwrap();
        let first_body: Value =
            serde_json::from_str(first_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(first_body["ok"], json!(false), "{first_body}");
        assert_eq!(
            first_body["delivery_state"],
            json!("unknown"),
            "{first_body}"
        );
        assert_eq!(first_body["retryable"], json!(false), "{first_body}");

        let second_resp = crate::mcp::handle(&req, &ctx).unwrap();
        let second_body: Value = serde_json::from_str(
            second_resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(second_body["ok"], json!(false), "{second_body}");
        assert_eq!(
            second_body["delivery_state"],
            json!("delivery_unknown"),
            "{second_body}"
        );
        assert_eq!(second_body["retryable"], json!(false), "{second_body}");
        let calls = std::fs::read_to_string(&counter_file)
            .unwrap_or_default()
            .lines()
            .count();
        assert_eq!(
            calls, 1,
            "unknown delivery must NEVER resend on client_request_id replay (got {calls} calls)"
        );

        drop(_bin_guard);
        drop(sock_a);
        drop(sock_b);
        let _ = std::fs::remove_dir_all(&root);
    }

    // -----------------------------------------------------------------------
    // MultiProv B-MP1: provider capability projection & aggregation contract
    // -----------------------------------------------------------------------

    #[cfg(unix)]
    struct Mp1Providers {
        root: std::path::PathBuf,
        core_cfg: CoreEndpointConfig,
        tui_cfg: TuiEndpointConfig,
        core: crate::hm::tests::fake_core::FakeCoreServer,
        tui: crate::hm::tests::fake_endpoints::FakeTuiServer,
        tmux_sock: std::path::PathBuf,
        tmux_wrapper: std::path::PathBuf,
        tmux_counter_file: std::path::PathBuf,
        rex_socket: String,
        rex: MockRexFixture,
        _tmux_listener: std::os::unix::net::UnixListener,
        _guards: [crate::test_env::TempUnixSocketGuard; 3],
        // Last field: reads through these providers open the default state
        // store from process env; hold the env lock until teardown.
        _env_guard: Option<crate::test_env::TestEnvGuard>,
    }

    #[cfg(unix)]
    impl Mp1Providers {
        /// `tag` must be unique per test: the fake socket directory is removed
        /// and recreated on launch, so two concurrent fixtures sharing a tag
        /// can delete each other's sockets.
        async fn launch_mp1(tag: &str) -> Self {
            use crate::hm::tests::fake_core::temp_socket_dir;

            Self::launch_mp1_in(temp_socket_dir(tag)).await
        }

        /// Same fixture with the socket directory chosen by the caller: an
        /// isolated child process can then be started with
        /// `HERDR_SOCKET_PATH=<root>/tui.sock` already set, instead of mutating
        /// the process environment after Tokio worker threads exist.
        async fn launch_mp1_in(root: std::path::PathBuf) -> Self {
            use crate::hm::tests::fake_core::{
                FakeCoreServer, FakeCoreState, full_readonly_methods, sample_t7_terminal,
            };
            use crate::hm::tests::fake_endpoints::{
                FakeTuiServer, FakeTuiState, sample_tui_pane, write_fake_tmux_script,
            };
            use std::os::unix::fs::PermissionsExt;

            let env_guard = crate::test_env::lock_unless_owned();
            std::fs::create_dir_all(&root).expect("create fixture socket dir");
            let core_sock = root.join("core.sock");
            let tui_sock = root.join("tui.sock");
            let tmux_sock = root.join("tmux.sock");
            let guards = [
                crate::test_env::TempUnixSocketGuard::file(&core_sock),
                crate::test_env::TempUnixSocketGuard::file(&tui_sock),
                crate::test_env::TempUnixSocketGuard::file(&tmux_sock),
            ];
            let core = FakeCoreServer::start(
                &core_sock,
                FakeCoreState {
                    core_id: "0123456789abcdef0123456789abcdef".to_owned(),
                    methods: full_readonly_methods(),
                    terminals: vec![sample_t7_terminal(1_796_354_951_470)],
                    hidden_finished: 0,
                    screen_by_addr: vec![("t7".to_owned(), "CORE_MP1_NEEDLE\nline2".to_owned())],
                },
            );
            let tui = FakeTuiServer::start(
                &tui_sock,
                FakeTuiState {
                    panes: vec![sample_tui_pane("term_tui_1")],
                    read_text_by_pane: vec![(
                        "w1:p1".to_owned(),
                        "TUI_MP1_NEEDLE\nline2".to_owned(),
                    )],
                },
            );
            let tmux_listener =
                std::os::unix::net::UnixListener::bind(&tmux_sock).expect("bind fake tmux");
            let fake_tmux = write_fake_tmux_script(&root, "TMUX_MP1_NEEDLE\nline2\n");
            let tmux_counter_file = root.join("tmux-calls.log");
            let tmux_wrapper = root.join("tmux-count.sh");
            std::fs::write(
                &tmux_wrapper,
                format!(
                    "#!/bin/sh\necho 1 >> '{}'\nexec '{}' \"$@\"\n",
                    tmux_counter_file.display(),
                    fake_tmux.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&tmux_wrapper, std::fs::Permissions::from_mode(0o755))
                .unwrap();
            let (rex, rex_socket) = start_mock_rex("REX_MP1_NEEDLE\nline2").await;
            Self {
                root,
                core_cfg: CoreEndpointConfig::Configured(core_sock),
                tui_cfg: TuiEndpointConfig::Configured(tui_sock),
                core,
                tui,
                tmux_sock,
                tmux_wrapper,
                tmux_counter_file,
                rex_socket,
                rex,
                _tmux_listener: tmux_listener,
                _guards: guards,
                _env_guard: env_guard,
            }
        }

        fn terminals(&self) -> TerminalsConfig {
            let mut t = TerminalsConfig::default();
            t.tmux.insert(
                "tm1".to_owned(),
                self.tmux_sock.to_string_lossy().into_owned(),
            );
            t.tmux_write_opt_in.insert("tm1".to_owned());
            t.rex.insert("rx1".to_owned(), self.rex_socket.clone());
            t
        }

        fn inspect_env(&self) -> [RestoreEnvVar; 3] {
            std::fs::copy(&self.tmux_wrapper, self.root.join("tmux")).unwrap();
            let path = std::env::var_os("PATH").unwrap_or_default();
            let entries = std::iter::once(self.root.clone()).chain(std::env::split_paths(&path));
            [
                RestoreEnvVar::set("PATH", std::env::join_paths(entries).unwrap()),
                RestoreEnvVar::set("HERDR_SOCKET_PATH", self.root.join("tui.sock")),
                RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &self.root),
            ]
        }

        fn counts(&self) -> (usize, usize, usize, usize) {
            let tmux = std::fs::read_to_string(&self.tmux_counter_file)
                .unwrap_or_default()
                .lines()
                .count();
            let rex = self.rex.received.lock().expect("rex lock").len();
            (
                self.core.business_rpc_count(),
                self.tui.rpc_count(),
                tmux,
                rex,
            )
        }
    }

    #[cfg(unix)]
    impl Drop for Mp1Providers {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// Provider inventory and four-provider routing, including the managed
    /// `label` projection that every `terminal.list`/`terminal.get` row passes
    /// through.
    ///
    /// That projection opens the canonical runtime state store, which is
    /// resolved from `HERDR_MCP_STATE_DIR`. In one process the variable belongs
    /// to whichever test currently holds the crate-wide env guard, so a reader
    /// that does not own it inherits a sibling's temp root: `--test-threads`
    /// runs this test beside `b7_tmux_managed_*` and `cross_provider_canonical_*`
    /// whose `RestoreEnvVar` windows point at roots they delete on drop, and an
    /// open that lands inside that deletion fails with `cannot enable WAL: disk
    /// I/O error`. The scenario therefore runs in a child process that starts
    /// with its own state directory already exported, so no concurrent env
    /// window can redirect it. Same shape as
    /// `mp2_legacy_tools_follow_only_runtime_backend_while_explicit_terminal_read_crosses`.
    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mp1_provider_inventory_projection_and_isolated_four_provider_routing() {
        const CHILD_ROOT: &str = "HERDR_MP1_CHILD_ROOT";
        const TEST_NAME: &str = "terminal_router::tests::mp1_provider_inventory_projection_and_isolated_four_provider_routing";

        let Some(root) = std::env::var_os(CHILD_ROOT).map(std::path::PathBuf::from) else {
            // This root becomes the child's `TMPDIR`, so it must stay short
            // enough for everything the child binds inside it.
            let root = crate::test_env::short_socket_base()
                .join(format!("mp1-child-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", TEST_NAME, "--nocapture"])
                // A cleared environment is the point: nothing the parent (or a
                // test that ran before it) left behind can reach this scenario.
                .env_clear()
                .env(CHILD_ROOT, &root)
                .env("HOME", &root)
                .env("TMPDIR", &root)
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                // The fixture binds exactly these paths, and the router reads
                // the TUI endpoint and the state store from the environment.
                .env("HERDR_SOCKET_PATH", root.join("sockets").join("tui.sock"))
                .env("HERDR_MCP_STATE_DIR", root.join("state"))
                .env("HERDR_MCP_DEV_STATE_DIR", root.join("dev-state"))
                .env("XDG_CONFIG_HOME", root.join("xdg-config"))
                .env("XDG_STATE_HOME", root.join("xdg-state"));
            let output = command.output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let _ = std::fs::remove_dir_all(&root);
            assert!(output.status.success(), "child failed:\n{stdout}\n{stderr}");
            assert!(
                stdout.contains("mp1 child ok"),
                "child test did not run: {stdout}"
            );
            return;
        };

        // The fixture owns the state store this scenario opens; a sibling's env
        // window must never be able to redirect the label projection.
        assert_eq!(
            std::env::var_os("HERDR_MCP_STATE_DIR").map(std::path::PathBuf::from),
            Some(root.join("state")),
            "fixture state dir and exported HERDR_MCP_STATE_DIR must agree"
        );
        let fx = Mp1Providers::launch_mp1_in(root.join("sockets")).await;
        // `mp1` validates four-provider inventory and routing with all Core RPC
        // methods advertised (just as tmux enables `tmux_write_opt_in`).
        fx.core.state.lock().expect("core state").methods.extend(
            [
                "terminal.run",
                "terminal.send",
                "terminal.keys",
                "terminal.kill",
                "terminal.rm",
                "terminal.put",
            ]
            .into_iter()
            .map(str::to_owned),
        );
        let terminals = fx.terminals();

        // 1. Bare terminal.list aggregates all four providers and projects provider inventory.
        let listed = terminal_readonly_list_for_cli(
            &terminals,
            &fx.core_cfg,
            &fx.tui_cfg,
            &json!({}),
            None,
            Instant::now() + TERMINAL_OVERALL_DEADLINE,
            Some(&fx.tmux_wrapper),
        );
        assert_eq!(listed["ok"], json!(true), "{listed}");
        assert_eq!(listed["runtime"], json!("terminal"));
        assert_eq!(listed["fallback_allowed"], json!(false));
        assert_eq!(listed["partial_failures"], json!(0), "{listed}");
        assert_eq!(fx.core.business_rpc_count(), 1);
        assert_eq!(fx.tui.read_rpc_count(), 0);

        let serialized = serde_json::to_string(&listed).expect("serialize");
        assert!(
            !serialized.contains(&fx.rex_socket)
                && !serialized.contains(fx.tmux_sock.to_string_lossy().as_ref()),
            "raw socket path must never leak: {serialized}"
        );

        let providers = listed["providers"].as_array().expect("providers array");
        assert_eq!(providers.len(), 4, "{listed}");
        let kind_instance: Vec<(&str, &str)> = providers
            .iter()
            .map(|p| {
                (
                    p["kind"].as_str().unwrap_or_default(),
                    p["instance"].as_str().unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(
            kind_instance,
            vec![
                ("herdr-core", "core"),
                ("rex", "rx1"),
                ("tmux", "tm1"),
                ("tui", "tui"),
            ]
        );
        for p in providers {
            assert_eq!(p["enabled"], json!(true), "{p}");
            assert_eq!(p["detected"], json!(true), "{p}");
            assert_eq!(p["available"], json!(true), "{p}");
            assert!(p["reason"].is_null(), "{p}");
            assert!(
                !p["endpoint_identity"]
                    .as_str()
                    .unwrap_or_default()
                    .is_empty(),
                "{p}"
            );
            assert!(
                !p["generation"].as_str().unwrap_or_default().is_empty(),
                "{p}"
            );
        }
        assert_eq!(
            providers[0]["capabilities"],
            json!({"list": "supported", "get": "supported", "read": "supported", "search": "supported", "run": "supported", "send": "supported", "keys": "supported", "kill": "supported", "wait": "supported", "events": "supported", "label": "supported", "rm": "supported", "put": "supported", "exec": "supported", "dispatch_agent": "unsupported"})
        );
        assert_eq!(
            providers[1]["capabilities"],
            json!({"list": "supported", "get": "supported", "read": "supported", "search": "supported", "run": "supported", "send": "supported", "keys": "supported", "kill": "supported", "wait": "supported", "events": "supported", "label": "supported", "rm": "unsupported", "put": "supported", "exec": "supported", "dispatch_agent": "unsupported"})
        );
        assert_eq!(
            providers[2]["capabilities"],
            json!({"list": "supported", "get": "supported", "read": "supported", "search": "supported", "run": "supported", "send": "supported", "keys": "supported", "kill": "supported", "wait": "supported", "events": "supported", "label": "supported", "rm": "unsupported", "put": "supported", "exec": "supported", "dispatch_agent": "unsupported"})
        );
        assert_eq!(
            providers[3]["capabilities"],
            json!({"list": "supported", "get": "supported", "read": "supported", "search": "supported", "run": "supported", "send": "supported", "keys": "supported", "kill": "supported", "wait": "supported", "events": "supported", "label": "unsupported", "rm": "unsupported", "put": "supported", "exec": "supported", "dispatch_agent": "supported"})
        );

        let listed_terminals = listed["terminals"].as_array().expect("terminals");
        let rex_target = listed_terminals
            .iter()
            .find(|t| t["backend_kind"] == json!("rex") && t["is_terminal"] == json!(true))
            .and_then(|t| t["target"].as_str())
            .expect("rex canonical target")
            .to_owned();
        let tmux_target = listed_terminals
            .iter()
            .find(|t| t["backend_kind"] == json!("tmux"))
            .and_then(|t| t["target"].as_str())
            .expect("tmux canonical target")
            .to_owned();

        // 2. Canonical target read touches ONLY the addressed provider.
        let cases = [
            ("core:t7", "CORE_MP1_NEEDLE", "text", 0usize),
            ("tui:w1:p1", "TUI_MP1_NEEDLE", "text", 1usize),
            (tmux_target.as_str(), "TMUX_MP1_NEEDLE", "text", 2usize),
            (rex_target.as_str(), "REX_MP1_NEEDLE", "content", 3usize),
        ];
        for (target, needle, body_field, expected_idx) in cases {
            let before = fx.counts();
            let read = terminal_readonly_read_for_cli(
                &terminals,
                &fx.core_cfg,
                &fx.tui_cfg,
                &json!({"target": target, "source": "visible"}),
                Instant::now() + TERMINAL_OVERALL_DEADLINE,
                Some(&fx.tmux_wrapper),
            );
            assert_eq!(read["ok"], json!(true), "{target}: {read}");
            assert_eq!(read["fallback_allowed"], json!(false));
            assert!(
                read[body_field]
                    .as_str()
                    .unwrap_or_default()
                    .contains(needle),
                "{target} missing {needle}: {read}"
            );
            let after = fx.counts();
            let deltas = [
                after.0 - before.0,
                after.1 - before.1,
                after.2 - before.2,
                after.3 - before.3,
            ];
            for (idx, delta) in deltas.iter().enumerate() {
                if idx == expected_idx {
                    assert!(*delta > 0, "{target}: expected provider {idx} counter > 0");
                } else {
                    assert_eq!(
                        *delta, 0,
                        "{target}: untouched provider {idx} mutated ({deltas:?})"
                    );
                }
            }
        }

        // 3. Bare search searches only registered tmux/rex and never touches Core/TUI.
        let before_search = fx.counts();
        let searched = terminal_readonly_search_for_cli(
            &terminals,
            &fx.core_cfg,
            &fx.tui_cfg,
            &json!({"query": "MP1_NEEDLE"}),
            Instant::now() + TERMINAL_OVERALL_DEADLINE,
            Some(&fx.tmux_wrapper),
        );
        assert_eq!(searched["ok"], json!(true), "{searched}");
        assert_eq!(searched["fallback_allowed"], json!(false));
        let matches = searched["matches"].as_array().expect("matches");
        assert!(matches.iter().any(|m| {
            m["line"]
                .as_str()
                .unwrap_or_default()
                .contains("TMUX_MP1_NEEDLE")
        }));
        assert!(matches.iter().any(|m| {
            m["line"]
                .as_str()
                .unwrap_or_default()
                .contains("REX_MP1_NEEDLE")
        }));
        assert!(
            !matches.iter().any(|m| {
                let line = m["line"].as_str().unwrap_or_default();
                line.contains("CORE_MP1_NEEDLE") || line.contains("TUI_MP1_NEEDLE")
            }),
            "bare search must never search built-in Core or TUI: {searched}"
        );
        let after_search = fx.counts();
        assert_eq!(
            after_search.0 - before_search.0,
            0,
            "core touched on bare search"
        );
        assert_eq!(
            after_search.1 - before_search.1,
            0,
            "tui touched on bare search"
        );
        assert!(after_search.2 - before_search.2 > 0, "tmux not searched");
        assert!(after_search.3 - before_search.3 > 0, "rex not searched");

        // 4. R15-Parity slice 1: `terminal.get` resolves one target's metadata
        // on all four providers and never reads a body.
        let pick = |kind: &str| -> Value {
            listed_terminals
                .iter()
                .find(|t| {
                    t["backend_kind"] == json!(kind)
                        && (kind != "rex" || t["is_terminal"] == json!(true))
                })
                .unwrap_or_else(|| panic!("missing {kind} entry: {listed}"))
                .clone()
        };
        for (idx, entry) in [pick("core"), pick("tui"), pick("tmux"), pick("rex")]
            .iter()
            .enumerate()
        {
            let tui_reads_before = fx.tui.read_rpc_count();
            let target = entry["target"].as_str().expect("target");
            let before = fx.counts();
            let got = terminal_readonly_call_with_access_and_options(
                &terminals,
                &fx.core_cfg,
                &fx.tui_cfg,
                TerminalReadAccess::LoopbackUnrestricted,
                crate::progressive_skills::TERMINAL_GET_METHOD,
                &json!({"target": target}),
                Instant::now() + TERMINAL_OVERALL_DEADLINE,
                Some(&fx.tmux_wrapper),
                None,
            );
            assert_eq!(got["ok"], json!(true), "{target}: {got}");
            match idx {
                0 => {
                    assert_eq!(
                        got["capabilities"],
                        core_terminal::capabilities_json(),
                        "{target}: {got}"
                    );
                    assert_eq!(
                        got["capabilities"]["send_keys"],
                        json!("unsupported"),
                        "{target}: {got}"
                    );
                    assert_eq!(
                        got["capabilities"]["send_text"],
                        json!("unsupported"),
                        "{target}: {got}"
                    );
                }
                1 => {
                    let mut expected = tui_terminal::capabilities_json();
                    expected["run"] = json!("supported");
                    assert_eq!(got["capabilities"], expected, "{target}: {got}");
                }
                3 => assert_eq!(
                    got["capabilities"],
                    rex_terminal::capabilities_json(),
                    "{target}: {got}"
                ),
                _ => {}
            }
            assert_eq!(got["fallback_allowed"], json!(false), "{target}: {got}");
            assert_eq!(got["terminal_ref"], entry["terminal_ref"], "{target}");
            let expected_obj_gen = entry
                .get("object_generation")
                .filter(|v| !v.is_null())
                .or_else(|| entry.pointer("/identity/object_generation"))
                .expect("object_generation in list entry");
            assert_eq!(got["object_generation"], *expected_obj_gen, "{target}");
            assert_eq!(
                got["identity"]["object_generation"], *expected_obj_gen,
                "{target}"
            );
            assert_eq!(
                got["endpoint_generation"], entry["endpoint_generation"],
                "{target}"
            );
            assert!(
                got.get("text").is_none()
                    && got.get("content").is_none()
                    && got.get("body").is_none()
                    && got.get("preview").is_none(),
                "{target}: get must never read a body: {got}"
            );
            let serialized_got = got.to_string();
            for needle in [
                "CORE_MP1_NEEDLE",
                "TUI_MP1_NEEDLE",
                "TMUX_MP1_NEEDLE",
                "REX_MP1_NEEDLE",
            ] {
                assert!(
                    !serialized_got.contains(needle),
                    "{target}: get leaked body text {needle}: {got}"
                );
            }
            let after = fx.counts();
            let deltas = [
                after.0 - before.0,
                after.1 - before.1,
                after.2 - before.2,
                after.3 - before.3,
            ];
            for (hit, delta) in deltas.iter().enumerate() {
                if hit == idx {
                    assert!(
                        *delta > 0,
                        "{target}: expected provider {hit} RPC > 0 ({deltas:?})"
                    );
                    if hit == 0 {
                        assert_eq!(*delta, 1, "{target}: expected single Core metadata RPC");
                    }
                } else {
                    assert_eq!(*delta, 0, "{target}: untouched provider {hit} ({deltas:?})");
                }
            }
            assert_eq!(
                fx.tui.read_rpc_count(),
                tui_reads_before,
                "{target}: get must never issue a TUI body read"
            );
        }

        // A generation-bound ref re-resolves to the same object through `get`.
        let core_ref = pick("core")["terminal_ref"].clone();
        let by_ref = terminal_readonly_call_with_access_and_options(
            &terminals,
            &fx.core_cfg,
            &fx.tui_cfg,
            TerminalReadAccess::LoopbackUnrestricted,
            crate::progressive_skills::TERMINAL_GET_METHOD,
            &json!({"terminal_ref": core_ref}),
            Instant::now() + TERMINAL_OVERALL_DEADLINE,
            Some(&fx.tmux_wrapper),
            None,
        );
        assert_eq!(by_ref["ok"], json!(true), "{by_ref}");
        assert_eq!(by_ref["target"], json!("core:t7"), "{by_ref}");

        // 5. Rex endpoint summary, terminal rows, and `get` preserve the writable
        //    shape and honor readonly / remote read-only write restrictions
        //    (including legacy `send_text` mirroring `send` when writes are off).
        let rex_rw = rex_terminal::capabilities_json();
        let rex_ep = listed["endpoints"]
            .as_array()
            .expect("endpoints")
            .iter()
            .find(|ep| ep["backend_kind"] == json!("rex"))
            .expect("rex endpoint summary");
        assert_eq!(rex_ep["capabilities"], rex_rw, "{rex_ep}");
        for row in listed_terminals
            .iter()
            .filter(|row| row["backend_kind"] == json!("rex"))
        {
            assert_eq!(row["capabilities"], rex_rw, "{row}");
        }
        let mut rex_ro = rex_rw.clone();
        for verb in [
            "run",
            "send",
            "keys",
            "kill",
            "label",
            "put",
            "exec",
            "send_text",
        ] {
            rex_ro[verb] = json!("unavailable");
        }
        let mut remote_terminals = terminals.clone();
        remote_terminals.remote_read_allowlist.insert(
            "rx1".to_owned(),
            crate::config::TerminalRemoteReadGrant {
                objects: vec!["*".to_owned()],
            },
        );
        let rex_allow = RemoteTerminalAllowlist::from_config(&remote_terminals).unwrap();
        for (lbl, is_ro, acc) in [
            ("ro", true, TerminalReadAccess::LoopbackUnrestricted),
            (
                "remote",
                false,
                TerminalReadAccess::RemoteAllowlist(&rex_allow),
            ),
        ] {
            let _ro = is_ro.then(|| crate::test_env::readonly(true));
            let call = |method, params| {
                terminal_readonly_call_with_access_and_options(
                    &remote_terminals,
                    &fx.core_cfg,
                    &fx.tui_cfg,
                    acc,
                    method,
                    &params,
                    Instant::now() + TERMINAL_OVERALL_DEADLINE,
                    Some(&fx.tmux_wrapper),
                    None,
                )
            };
            let list_resp = call(TERMINAL_LIST_METHOD, json!({"backend_instance": "rx1"}));
            assert_eq!(list_resp["ok"], json!(true), "{lbl}: {list_resp}");
            assert_eq!(
                list_resp["endpoints"][0]["capabilities"], rex_ro,
                "{lbl}: {list_resp}"
            );
            let rows = list_resp["terminals"]
                .as_array()
                .expect("rex terminals array");
            assert!(!rows.is_empty(), "{lbl}: {list_resp}");
            for row in rows {
                assert_eq!(row["capabilities"], rex_ro, "{lbl}: {row}");
            }
            let get_resp = call(TERMINAL_GET_METHOD, json!({"target": &rex_target}));
            assert_eq!(get_resp["ok"], json!(true), "{lbl}: {get_resp}");
            assert_eq!(get_resp["capabilities"], rex_ro, "{lbl}: {get_resp}");
        }

        // The parent asserts on this marker: it proves the child ran the
        // scenario instead of being filtered out.
        println!("mp1 child ok");
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mp1_missing_unavailable_and_stale_provider_errors_never_fallback_or_touch_peers() {
        let fx = Mp1Providers::launch_mp1("mp1-errors").await;
        let dead_rex = fx.root.join("missing-rex.sock");

        let mut terminals = fx.terminals();
        terminals.rex.insert(
            "dead_rex".to_owned(),
            dead_rex.to_string_lossy().into_owned(),
        );

        // Capture live refs and check unavailable provider projection in bare list.
        let initial = terminal_readonly_list_for_cli(
            &terminals,
            &fx.core_cfg,
            &fx.tui_cfg,
            &json!({}),
            None,
            Instant::now() + TERMINAL_OVERALL_DEADLINE,
            Some(&fx.tmux_wrapper),
        );
        assert_eq!(initial["ok"], json!(true), "{initial}");
        assert_eq!(initial["partial_failures"], json!(1), "{initial}");

        let dead_provider = initial["providers"]
            .as_array()
            .expect("providers")
            .iter()
            .find(|p| p["instance"] == json!("dead_rex"))
            .expect("dead_rex provider summary");
        assert_eq!(dead_provider["kind"], json!("rex"));
        assert_eq!(dead_provider["enabled"], json!(true));
        assert!(dead_provider.get("detected").is_none(), "{dead_provider}");
        assert_eq!(dead_provider["available"], json!(false));
        assert_eq!(dead_provider["reason"], json!("endpoint_unavailable"));
        assert!(dead_provider["generation"].is_null());
        assert_eq!(
            dead_provider["capabilities"],
            json!({"list": "unavailable", "get": "unavailable", "read": "unavailable", "search": "unavailable", "run": "unavailable", "send": "unavailable", "keys": "unavailable", "kill": "unavailable", "wait": "unavailable", "events": "unavailable", "label": "unavailable", "rm": "unsupported", "put": "unavailable", "exec": "unavailable", "dispatch_agent": "unsupported"})
        );

        let disabled_list = terminal_readonly_list_for_cli(
            &TerminalsConfig::default(),
            &CoreEndpointConfig::Disabled,
            &TuiEndpointConfig::Disabled,
            &json!({}),
            None,
            Instant::now() + TERMINAL_OVERALL_DEADLINE,
            Some(&fx.tmux_wrapper),
        );
        assert_eq!(disabled_list["ok"], json!(true), "{disabled_list}");
        let disabled_providers = disabled_list["providers"].as_array().expect("providers");
        assert_eq!(disabled_providers.len(), 2, "{disabled_list}");
        assert!(disabled_providers.iter().all(|p| {
            p["enabled"] == json!(false)
                && p.get("detected").is_none()
                && p["available"] == json!(false)
                && p["reason"] == json!("provider_disabled")
        }));

        let unconfigured_list = terminal_readonly_list_for_cli(
            &TerminalsConfig::default(),
            &CoreEndpointConfig::Unconfigured("no core socket".to_owned()),
            &TuiEndpointConfig::Unconfigured("no tui socket".to_owned()),
            &json!({}),
            None,
            Instant::now() + TERMINAL_OVERALL_DEADLINE,
            Some(&fx.tmux_wrapper),
        );
        assert_eq!(unconfigured_list["ok"], json!(true), "{unconfigured_list}");
        let unconfigured_providers = unconfigured_list["providers"]
            .as_array()
            .expect("providers");
        assert!(unconfigured_providers.iter().all(|p| {
            p["enabled"] == json!(true)
                && p["detected"] == json!(false)
                && p["available"] == json!(false)
        }));

        let entries = initial["terminals"].as_array().expect("terminals");
        let tui_ref = entries
            .iter()
            .find(|t| t["backend_kind"] == json!("tui"))
            .and_then(|t| t["terminal_ref"].as_str())
            .expect("tui_ref")
            .to_owned();
        let tmux_ref = entries
            .iter()
            .find(|t| t["backend_kind"] == json!("tmux"))
            .and_then(|t| t["terminal_ref"].as_str())
            .expect("tmux_ref")
            .to_owned();
        let rex_ref = entries
            .iter()
            .find(|t| t["backend_kind"] == json!("rex") && t["is_terminal"] == json!(true))
            .and_then(|t| t["terminal_ref"].as_str())
            .expect("rex_ref")
            .to_owned();

        let corrupt_ref_identity = |raw: &str, replacement_ep: &str| -> String {
            let mut parts: Vec<&str> = raw.split('|').collect();
            assert_eq!(parts.len(), 6, "expected 6-part ref: {raw}");
            parts[2] = replacement_ep;
            parts.join("|")
        };

        let stale_tui_ref = corrupt_ref_identity(&tui_ref, "tui_ep_0000000000000000");
        let stale_tmux_ref = corrupt_ref_identity(&tmux_ref, "tmux_ep_0000000000000000");
        let stale_rex_ref = corrupt_ref_identity(&rex_ref, "rex_ep_0000000000000000");

        let before = fx.counts();

        // 1. Missing provider on terminal.list -> endpoint_not_registered, zero backend calls.
        let missing_list = terminal_readonly_list_for_cli(
            &terminals,
            &fx.core_cfg,
            &fx.tui_cfg,
            &json!({"backend_instance": "ghost"}),
            None,
            Instant::now() + TERMINAL_OVERALL_DEADLINE,
            Some(&fx.tmux_wrapper),
        );
        assert_eq!(missing_list["ok"], json!(false), "{missing_list}");
        assert_eq!(missing_list["code"], json!("endpoint_not_registered"));
        assert_eq!(missing_list["fallback_allowed"], json!(false));
        assert_eq!(missing_list["delivery_state"], json!("not_delivered"));
        assert_eq!(fx.counts(), before);

        // 2. Missing/ambiguous provider on terminal.read -> structured error, zero backend calls.
        for (params, expected_code) in [
            (
                json!({"target": "tmux:%0", "backend_instance": "ghost"}),
                "endpoint_not_registered",
            ),
            (
                json!({"terminal_ref": "tmux_ref_v1|ghost|tmux_ep_0000000000000000|tmuxgen_1_2_3_4|%0|1"}),
                "endpoint_not_registered",
            ),
            (
                json!({"terminal_ref": "rex_ref_v1|ghost|rex_ep_0000000000000000|rexgen_1_2_3_4|session:s1|block:b1"}),
                "endpoint_not_registered",
            ),
            (
                json!({"target": "rex:ghost/sess/blk", "backend_instance": "ghost"}),
                "endpoint_not_registered",
            ),
            (
                json!({"target": "rex:ghost/sess/blk"}),
                "ambiguous_endpoint",
            ),
        ] {
            let resp = terminal_readonly_read_for_cli(
                &terminals,
                &fx.core_cfg,
                &fx.tui_cfg,
                &params,
                Instant::now() + TERMINAL_OVERALL_DEADLINE,
                Some(&fx.tmux_wrapper),
            );
            assert_eq!(resp["ok"], json!(false), "{params}: {resp}");
            assert_eq!(resp["code"], json!(expected_code), "{params}: {resp}");
            assert_eq!(resp["fallback_allowed"], json!(false));
            assert_eq!(resp["delivery_state"], json!("not_delivered"));
            assert_eq!(fx.counts(), before, "{params}");
        }

        // 3. Disabled built-in providers fail closed without touching peers.
        for (core_cfg, tui_cfg, target) in [
            (&CoreEndpointConfig::Disabled, &fx.tui_cfg, "core:t7"),
            (&fx.core_cfg, &TuiEndpointConfig::Disabled, "tui:w1:p1"),
        ] {
            let resp = terminal_readonly_read_for_cli(
                &terminals,
                core_cfg,
                tui_cfg,
                &json!({"target": target}),
                Instant::now() + TERMINAL_OVERALL_DEADLINE,
                Some(&fx.tmux_wrapper),
            );
            assert_eq!(resp["ok"], json!(false));
            assert_eq!(resp["code"], json!("endpoint_not_registered"));
            assert_eq!(resp["fallback_allowed"], json!(false));
            assert_eq!(fx.counts(), before);
        }

        // 4. Explicit unavailable provider fails closed and exposes unavailable projection.
        let unavail_list = terminal_readonly_list_for_cli(
            &terminals,
            &fx.core_cfg,
            &fx.tui_cfg,
            &json!({"backend_instance": "dead_rex"}),
            None,
            Instant::now() + TERMINAL_OVERALL_DEADLINE,
            Some(&fx.tmux_wrapper),
        );
        assert_eq!(unavail_list["ok"], json!(false), "{unavail_list}");
        assert_eq!(unavail_list["code"], json!("endpoint_unavailable"));
        assert_eq!(unavail_list["fallback_allowed"], json!(false));
        assert_eq!(unavail_list["delivery_state"], json!("not_delivered"));
        assert_eq!(unavail_list["providers"][0]["instance"], json!("dead_rex"));
        assert!(unavail_list["providers"][0].get("detected").is_none());
        assert_eq!(unavail_list["providers"][0]["available"], json!(false));
        assert_eq!(
            unavail_list["providers"][0]["capabilities"]["read"],
            json!("unavailable")
        );
        assert_eq!(fx.counts(), before);

        // 5. Stale terminal_ref fails closed before contacting any backend.
        for (params, expected_code) in [
            (json!({"terminal_ref": stale_tui_ref}), "stale_generation"),
            (json!({"terminal_ref": stale_tmux_ref}), "stale_target"),
            (json!({"terminal_ref": stale_rex_ref}), "stale_target"),
        ] {
            let stale = terminal_readonly_read_for_cli(
                &terminals,
                &fx.core_cfg,
                &fx.tui_cfg,
                &params,
                Instant::now() + TERMINAL_OVERALL_DEADLINE,
                Some(&fx.tmux_wrapper),
            );
            assert_eq!(stale["ok"], json!(false), "{params}: {stale}");
            assert_eq!(stale["code"], json!(expected_code), "{params}: {stale}");
            assert_eq!(stale["fallback_allowed"], json!(false));
            assert_eq!(stale["delivery_state"], json!("not_delivered"));
            assert_eq!(fx.counts(), before, "{params}");
        }

        // 6. Stale expected_generation on Core never falls back to peers.
        let stale_core = terminal_readonly_read_for_cli(
            &terminals,
            &fx.core_cfg,
            &fx.tui_cfg,
            &json!({
                "target": "core:t7",
                "expected_generation": "unix:99999:1:2:0123456789abcdef0123456789abcdef",
            }),
            Instant::now() + TERMINAL_OVERALL_DEADLINE,
            Some(&fx.tmux_wrapper),
        );
        assert_eq!(stale_core["ok"], json!(false), "{stale_core}");
        assert_eq!(stale_core["code"], json!("stale_generation"));
        assert_eq!(stale_core["fallback_allowed"], json!(false));
        assert_eq!(stale_core["delivery_state"], json!("not_delivered"));
        let after_core_stale = fx.counts();
        assert_eq!(after_core_stale.1, before.1, "tui must not be touched");
        assert_eq!(after_core_stale.2, before.2, "tmux must not be touched");
        assert_eq!(after_core_stale.3, before.3, "rex must not be touched");
    }

    // ------------------------------------------------------------------
    // MP2: `runtime.backend` stays the single legacy primary provider.
    // Legacy tools never pick a registered tmux/rex endpoint or the sibling
    // built-in runtime; explicit `herdr_mcp.terminal.*` targets still do.
    // ------------------------------------------------------------------

    /// Writes an isolated runtime config and returns the matching admitted
    /// selection, so legacy routing is asserted against a real pinned config.
    #[cfg(unix)]
    fn mp2_config(
        root: &std::path::Path,
        backend: crate::config::RuntimeBackend,
        core_socket: Option<&std::path::Path>,
        terminals: &TerminalsConfig,
    ) -> (
        crate::runtime_adapter::RuntimeBackendSelection,
        crate::runtime_adapter::AdmittedBackendConfig,
    ) {
        let config = crate::config::Config {
            runtime_backend: backend,
            runtime_herdr_core_socket: core_socket.map(|path| path.to_string_lossy().into_owned()),
            terminals: terminals.clone(),
            ..Default::default()
        };
        let path = root.join(format!("mp2-config-{}.json", backend.as_str()));
        std::fs::write(&path, config.render()).unwrap();
        (
            crate::runtime_adapter::RuntimeBackendSelection {
                backend,
                source: "test",
                herdr_core_socket: core_socket.map(std::path::Path::to_path_buf),
            },
            crate::runtime_adapter::AdmittedBackendConfig::from_parts(
                path,
                crate::instance::InstanceId::default_instance(),
                crate::runtime_adapter::EnvOverrides::default(),
            ),
        )
    }

    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    fn mp2_context<'a>(
        client: &'a crate::herdr::HerdrClient,
        cache: &'a crate::state_cache::EventCache,
        exec: &'a crate::exec_sessions::ExecRegistry,
        prompt: &'a crate::prompt::PromptRegistry,
        skill: &'a crate::skill::SkillService,
        state_store: &'a std::sync::Arc<std::sync::Mutex<crate::state_store::StateStore>>,
        selection: &'a crate::runtime_adapter::RuntimeBackendSelection,
        admitted: &'a crate::runtime_adapter::AdmittedBackendConfig,
    ) -> crate::mcp::RuntimeContext<'a> {
        crate::mcp::RuntimeContext {
            client,
            cache,
            exec,
            prompt,
            skill,
            state_store,
            caller_webchat_control_grants: &[],
            caller_webchat_authorization: None,
            caller_browser_session: None,
            caller_page_assist_grants: &[],
            caller_browser_on_other_device: false,
            caller_relayed_source_turn: None,
            caller_lease_holder_id: None,
            caller_lease_epoch: None,
            caller_lease_token: None,
            local_device_id: None,
            caller_tailnet_device_id: None,
            browser_actuator: None,
            browser_mutation_gate: None,
            browser_mutation_admission: None,
            runtime_backend: selection,
            admitted_config: Some(admitted),
            trusted_local_ipc: true,
            caller_transport_is_relay: false,
            wire_request_id: None,
            request_cancellation: None,
        }
    }

    #[cfg(all(test, unix))]
    fn mp2_call_body(
        context: &crate::mcp::RuntimeContext<'_>,
        tool: &str,
        arguments: &Value,
    ) -> Value {
        let response = crate::mcp::handle(
            &json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": tool, "arguments": arguments}
            }),
            context,
        )
        .expect("tools/call response");
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
            .expect("tool result body")
    }

    /// Runs inside an isolated child process: `terminal.read tui:...` resolves
    /// the TUI endpoint from `HERDR_SOCKET_PATH`, so the scenario needs a
    /// process with only fixture endpoints visible. All fixtures are created in
    /// the child, which then points `HERDR_SOCKET_PATH` at the fake TUI socket.
    #[cfg(all(test, unix))]
    #[test]
    fn mp2_legacy_tools_follow_only_runtime_backend_while_explicit_terminal_read_crosses() {
        const CHILD_ROOT: &str = "HERDR_MP2_CHILD_ROOT";
        const TEST_NAME: &str = "terminal_router::tests::mp2_legacy_tools_follow_only_runtime_backend_while_explicit_terminal_read_crosses";

        let Some(root) = std::env::var_os(CHILD_ROOT).map(std::path::PathBuf::from) else {
            // This root becomes the child's `TMPDIR`, so it must stay short
            // enough for everything the child binds inside it.
            let root = crate::test_env::short_socket_base()
                .join(format!("mp2-child-{}", std::process::id()));
            std::fs::create_dir(&root).unwrap();
            let _root_guard = crate::test_env::TempUnixSocketGuard::dir(&root);
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST_NAME, "--nocapture"])
                .env_clear()
                .env(CHILD_ROOT, &root)
                .env("HOME", &root)
                .env("TMPDIR", &root)
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                // The fixture binds exactly this path, and the router resolves
                // the built-in TUI endpoint from the environment at request
                // time, so the child starts with it already in place.
                .env("HERDR_SOCKET_PATH", root.join("sockets").join("tui.sock"))
                .env("HERDR_MCP_DEV_STATE_DIR", root.join("state"))
                .env("XDG_CONFIG_HOME", root.join("xdg-config"))
                .env("XDG_STATE_HOME", root.join("xdg-state"))
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "child failed:\n{stdout}\n{stderr}");
            assert!(
                stdout.contains("mp2 child ok"),
                "child test did not run: {stdout}"
            );
            return;
        };

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            use crate::config::RuntimeBackend;

            let fx = Mp1Providers::launch_mp1_in(root.join("sockets")).await;
            let terminals = fx.terminals();
            let core_socket = match &fx.core_cfg {
                CoreEndpointConfig::Configured(path) => path.clone(),
                other => panic!("unexpected core fixture: {other:?}"),
            };
            let tui_socket = match &fx.tui_cfg {
                TuiEndpointConfig::Configured(path) => path.clone(),
                other => panic!("unexpected tui fixture: {other:?}"),
            };
            // The parent already exported this path as `HERDR_SOCKET_PATH`.
            assert_eq!(
                std::env::var_os("HERDR_SOCKET_PATH").map(std::path::PathBuf::from),
                Some(tui_socket.clone()),
                "fixture TUI socket and exported HERDR_SOCKET_PATH must agree"
            );
            // `herdr_prompt`/`herdr_exec` are admitted on Core only when the
            // selected listener advertises their capability; advertise it so
            // this test asserts routing, not capability negotiation.
            {
                let mut state = fx.core.state.lock().expect("core state");
                for method in ["terminal.send", "doc.get"] {
                    if !state.methods.iter().any(|known| known == method) {
                        state.methods.push(method.to_owned());
                    }
                }
            }

            let client = crate::herdr::HerdrClient::new(&tui_socket);
            let cache = crate::state_cache::EventCache::from_snapshot_for_test(json!({
                "workspaces": [{"workspace_id": "w1"}],
                "tabs": [{"tab_id": "tab1", "workspace_id": "w1"}],
                "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "tab_id": "tab1"}],
                "agents": [{"name": "pi-1", "agent": "pi", "pane_id": "w1:p1"}],
            }));
            let exec = crate::exec_sessions::ExecRegistry::new(root.join("mp2-exec")).unwrap();
            let state_store = std::sync::Arc::new(std::sync::Mutex::new(
                crate::state_store::StateStore::open(":memory:").unwrap(),
            ));
            // Pin the prompt registry's Core endpoint to the fixture; without
            // this override `core:` prompt paths resolve an ambient Core socket.
            let prompt = crate::prompt::PromptRegistry::with_store_only_and_core_socket(
                state_store.clone(),
                Some(core_socket.clone()),
            );
            let skill = crate::skill::SkillService::new();

            let rex_target = terminal_readonly_list_for_cli(
                &terminals,
                &fx.core_cfg,
                &fx.tui_cfg,
                &json!({"backend_instance": "rx1"}),
                None,
                Instant::now() + TERMINAL_OVERALL_DEADLINE,
                Some(&fx.tmux_wrapper),
            )["terminals"]
                .as_array()
                .and_then(|entries| {
                    entries
                        .iter()
                        .find(|entry| entry["is_terminal"] == json!(true))
                })
                .and_then(|entry| entry["target"].as_str())
                .expect("rex canonical target")
                .to_owned();

            for backend in [RuntimeBackend::Tui, RuntimeBackend::HerdrCore] {
                let label = backend.as_str();
                let (selection, admitted) =
                    mp2_config(&root, backend, Some(&core_socket), &terminals);
                let context = mp2_context(
                    &client,
                    &cache,
                    &exec,
                    &prompt,
                    &skill,
                    &state_store,
                    &selection,
                    &admitted,
                );

                // herdr_inspect: served by the selected primary, never the sibling.
                let before = fx.counts();
                let inspected = mp2_call_body(&context, "herdr_inspect", &json!({}));
                let after = fx.counts();
                assert_eq!(inspected["ok"], json!(true), "{label}: {inspected}");
                assert_eq!(
                    inspected["runtime_backend"]["selected"],
                    json!(label),
                    "{label}: {inspected}"
                );
                match backend {
                    RuntimeBackend::Tui => {
                        assert!(
                            after.1 > before.1,
                            "{label}: herdr_inspect must serve from the TUI primary"
                        );
                        assert_eq!(after.0, before.0, "{label}: Core sibling contacted");
                    }
                    _ => {
                        assert!(
                            after.0 > before.0,
                            "{label}: herdr_inspect must serve from the Core primary"
                        );
                        assert!(inspected["herdr_core"].is_object(), "{label}: {inspected}");
                        assert_eq!(after.1, before.1, "{label}: TUI sibling contacted");
                    }
                }
                assert_eq!(after.2, before.2, "{label}: herdr_inspect leaked to tmux");
                assert_eq!(after.3, before.3, "{label}: herdr_inspect leaked to rex");

                // herdr_prompt with a bare TUI target: the primary decides. TUI
                // submits through the TUI socket; Core refuses without a TUI
                // fallback, before touching the TUI socket.
                let before = fx.counts();
                let prompted = mp2_call_body(
                    &context,
                    "herdr_prompt",
                    &json!({"target": "tui:w1:p1", "text": "mp2 probe"}),
                );
                let after = fx.counts();
                match backend {
                    RuntimeBackend::Tui => {
                        assert_eq!(prompted["target"], json!("w1:p1"), "{prompted}");
                        assert!(
                            after.1 > before.1,
                            "{label}: herdr_prompt must submit through the TUI primary: {prompted}"
                        );
                        assert_eq!(after.0, before.0, "{label}: herdr_prompt touched Core");
                    }
                    _ => {
                        assert_eq!(prompted["code"], json!("invalid_params"), "{prompted}");
                        assert!(
                            prompted["message"]
                                .as_str()
                                .unwrap_or_default()
                                .contains("no TUI fallback"),
                            "{prompted}"
                        );
                        assert_eq!(after.1, before.1, "{label}: herdr_prompt fell back to TUI");
                    }
                }
                assert_eq!(after.2, before.2, "{label}: herdr_prompt touched tmux");
                assert_eq!(after.3, before.3, "{label}: herdr_prompt touched rex");

                // herdr_exec: TUI answers from its own project-root model, Core
                // reads its own topology. Neither may borrow the other provider.
                let before = fx.counts();
                let executed = mp2_call_body(
                    &context,
                    "herdr_exec",
                    &json!({"command": "echo mp2", "workspace": "w1"}),
                );
                let after = fx.counts();
                match backend {
                    RuntimeBackend::Tui => {
                        assert_eq!(
                            executed["reason"],
                            json!("project_root_required"),
                            "{executed}"
                        );
                        assert_eq!(after.0, before.0, "{label}: herdr_exec touched Core");
                    }
                    _ => {
                        assert_eq!(
                            executed["code"],
                            json!("core_workspace_layout_unavailable"),
                            "{executed}"
                        );
                        assert!(
                            after.0 > before.0,
                            "{label}: herdr_exec must read Core topology: {executed}"
                        );
                        assert_eq!(after.1, before.1, "{label}: herdr_exec fell back to TUI");
                    }
                }
                assert_eq!(after.2, before.2, "{label}: herdr_exec touched tmux");
                assert_eq!(after.3, before.3, "{label}: herdr_exec touched rex");

                // Wrapped `agent.task.dispatch` reaches the same decision: TUI
                // runs it, Core refuses it as TUI-bound instead of dispatching
                // elsewhere.
                let before = fx.counts();
                let dispatched = mp2_call_body(
                    &context,
                    "herdr_call",
                    &json!({
                        "method": "herdr_mcp.agent.task.dispatch",
                        "params": {
                            "target": "tui:w1:p1",
                            "text": "mp2 probe",
                            "idempotency_key": format!("mp2-dispatch-{label}")
                        }
                    }),
                );
                let after = fx.counts();
                match backend {
                    RuntimeBackend::Tui => {
                        assert!(
                            after.1 > before.1,
                            "{label}: agent.task.dispatch must run on the TUI primary: {dispatched}"
                        );
                        assert_eq!(after.0, before.0, "{label}: dispatch touched Core");
                    }
                    _ => {
                        assert_eq!(
                            dispatched["code"],
                            json!("runtime_capability_unsupported"),
                            "{dispatched}"
                        );
                        assert_eq!(
                            dispatched["required_capability"],
                            json!("tui_backend_isolation"),
                            "{dispatched}"
                        );
                        assert_eq!(after.1, before.1, "{label}: dispatch fell back to TUI");
                    }
                }
                assert_eq!(after.2, before.2, "{label}: dispatch touched tmux");
                assert_eq!(after.3, before.3, "{label}: dispatch touched rex");

                // MP2 decision A: an explicit legacy `core:<terminal>` target
                // is an explicit Core endpoint choice, independent of
                // `runtime.backend`. It reads the configured Core baseline once
                // and never delivers through TUI, tmux, or Rex.
                let before = fx.counts();
                let core_prompt = mp2_call_body(
                    &context,
                    "herdr_prompt",
                    &json!({"target": "core:t7", "text": "mp2 core probe"}),
                );
                let after = fx.counts();
                assert_eq!(core_prompt["ok"], json!(false), "{label}: {core_prompt}");
                assert_eq!(
                    core_prompt["runtime"],
                    json!("herdr-core"),
                    "{label}: {core_prompt}"
                );
                assert_eq!(
                    core_prompt["code"],
                    json!("target_busy"),
                    "{label}: {core_prompt}"
                );
                assert_eq!(
                    core_prompt["core_status"]["turn"],
                    json!(3),
                    "{label}: explicit core: prompt must read the configured Core: {core_prompt}"
                );
                assert_eq!(
                    core_prompt["delivery_state"],
                    json!("not_delivered"),
                    "{label}: {core_prompt}"
                );
                assert_eq!(
                    core_prompt["fallback_allowed"],
                    json!(false),
                    "{label}: {core_prompt}"
                );
                assert!(
                    after.0 > before.0,
                    "{label}: explicit core: prompt must read the configured Core"
                );
                assert_eq!(
                    after.1, before.1,
                    "{label}: explicit core: prompt delivered through TUI"
                );
                assert_eq!(
                    after.2, before.2,
                    "{label}: explicit core: prompt touched tmux"
                );
                assert_eq!(
                    after.3, before.3,
                    "{label}: explicit core: prompt touched rex"
                );

                // An explicit `terminal.read` target still reaches another
                // enabled provider: `runtime.backend` is never a target override.
                // TUI primary reads the Core sibling; Core primary reads the TUI
                // sibling and a registered Rex endpoint.
                let reads: &[(&str, &str)] = match backend {
                    RuntimeBackend::Tui => &[("core:t7", "CORE_MP1_NEEDLE")],
                    _ => &[
                        ("tui:w1:p1", "TUI_MP1_NEEDLE"),
                        (rex_target.as_str(), "REX_MP1_NEEDLE"),
                    ],
                };
                for (target, needle) in reads {
                    let before = fx.counts();
                    let read = mp2_call_body(
                        &context,
                        "herdr_call",
                        &json!({"method": "herdr_mcp.terminal.read", "params": {"target": target}}),
                    );
                    let after = fx.counts();
                    assert_eq!(read["ok"], json!(true), "{label} {target}: {read}");
                    assert!(
                        read["text"]
                            .as_str()
                            .or_else(|| read["content"].as_str())
                            .unwrap_or_default()
                            .contains(needle),
                        "{label} {target}: {read}"
                    );
                    assert_eq!(
                        read["fallback_allowed"],
                        json!(false),
                        "{label} {target}: {read}"
                    );
                    if target.starts_with("core:") {
                        assert!(
                            after.0 > before.0,
                            "{label}: explicit Core read missed Core"
                        );
                        assert_eq!(after.1, before.1, "{label}: explicit Core read touched TUI");
                        assert_eq!(after.3, before.3, "{label}: explicit Core read touched rex");
                    } else if target.starts_with("tui:") {
                        assert!(
                            after.1 > before.1,
                            "{label}: explicit TUI read missed the TUI endpoint"
                        );
                        assert_eq!(after.0, before.0, "{label}: explicit TUI read touched Core");
                        assert_eq!(after.3, before.3, "{label}: explicit TUI read touched rex");
                    } else {
                        assert!(
                            after.3 > before.3,
                            "{label}: explicit rex read missed the registered endpoint"
                        );
                        assert_eq!(after.0, before.0, "{label}: explicit rex read touched Core");
                        assert_eq!(after.1, before.1, "{label}: explicit rex read touched TUI");
                    }
                    assert_eq!(
                        after.2, before.2,
                        "{label} {target}: explicit read touched tmux"
                    );
                }
            }

            // A populated PTY list would open the label store. Inspect must only
            // read endpoint identity, even while a primary probe fails.
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &root);
                let created = pty_terminal::run(&json!({
                    "argv": ["/bin/sh", "-c", "exit 0"], "cwd": root
                }));
                assert_eq!(created["ok"], true, "{created}");
            }
            let unused_state = root.join("inspect-state");
            let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &unused_state);
            let inspect = |backend, client: &crate::herdr::HerdrClient| {
                let (selection, admitted) =
                    mp2_config(&root, backend, Some(&core_socket), &TerminalsConfig::default());
                let context = mp2_context(
                    client, &cache, &exec, &prompt, &skill, &state_store, &selection, &admitted,
                );
                let result = mp2_call_body(
                    &context, "herdr_inspect", &json!({"terminal_providers": true}),
                );
                assert_eq!(result["ok"], false, "{result}");
                assert!(!unused_state.exists(), "inspect created a state store");
                let rows = result["terminal_providers"].as_array().unwrap();
                let provider = |instance: &str| {
                    rows.iter().find(|row| row["instance"] == instance).unwrap()
                };
                if pty_terminal::SUPPORTED {
                    assert_eq!(provider("pty")["available"], true);
                }
                let (failed, sibling, reason) = match backend {
                    RuntimeBackend::HerdrCore => ("core", "tui", "unexpected_eof"),
                    _ => ("tui", "core", "tui_timeout"),
                };
                assert_eq!(provider(failed)["reason"], reason);
                assert_eq!(provider(failed)["capabilities"]["read"], "unknown");
                assert_eq!(provider(sibling)["capabilities"]["read"], "supported");
            };
            fx.core.write.lock().unwrap().drop_on_method = Some("server.status".into());
            let before = fx.core.business_rpc_count();
            inspect(RuntimeBackend::HerdrCore, &client);
            assert_eq!(fx.core.business_rpc_count(), before + 1);
            fx.core.write.lock().unwrap().drop_on_method = None;

            // Return a structured timeout immediately, leaving any retry queued.
            let timeout_socket = root.join("timeout.sock");
            let _socket = RestoreEnvVar::set("HERDR_SOCKET_PATH", &timeout_socket);
            let listener = std::os::unix::net::UnixListener::bind(&timeout_socket).unwrap();
            let _socket_guard = crate::test_env::TempUnixSocketGuard::file(&timeout_socket);
            let ping = std::thread::spawn(move || {
                use std::io::{BufRead, BufReader, Write};
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["method"], "ping");
                let reply = json!({"id": request["id"], "error": {"code": "timeout", "message": "fixture"}});
                writeln!(stream, "{reply}").unwrap();
                listener
            });
            inspect(RuntimeBackend::Tui, &crate::herdr::HerdrClient::new(timeout_socket));
            let listener = ping.join().unwrap();
            listener.set_nonblocking(true).unwrap();
            assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
            println!("mp2 child ok");
        });
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mp2_none_backend_refuses_legacy_pane_tools_without_switching_to_registered_endpoints()
    {
        use crate::config::RuntimeBackend;

        let fx = Mp1Providers::launch_mp1("mp2-none").await;
        let terminals = fx.terminals();
        let (selection, admitted) = mp2_config(&fx.root, RuntimeBackend::None, None, &terminals);
        let client = crate::herdr::HerdrClient::new("/nonexistent/mp2-tui.sock");
        let cache = crate::state_cache::EventCache::from_snapshot_for_test(json!({
            "workspaces": [{"workspace_id": "w1"}],
            "tabs": [{"tab_id": "tab1", "workspace_id": "w1"}],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "tab_id": "tab1"}],
            "agents": [{"name": "pi-1", "agent": "pi", "pane_id": "w1:p1"}],
        }));
        let exec = crate::exec_sessions::ExecRegistry::new(fx.root.join("mp2-none-exec")).unwrap();
        let state_store = std::sync::Arc::new(std::sync::Mutex::new(
            crate::state_store::StateStore::open(":memory:").unwrap(),
        ));
        let prompt = crate::prompt::PromptRegistry::with_store_only_and_core_socket(
            state_store.clone(),
            Some(match &fx.core_cfg {
                CoreEndpointConfig::Configured(path) => path.clone(),
                other => panic!("unexpected core fixture: {other:?}"),
            }),
        );
        let skill = crate::skill::SkillService::new();
        let context = mp2_context(
            &client,
            &cache,
            &exec,
            &prompt,
            &skill,
            &state_store,
            &selection,
            &admitted,
        );

        let rex_target = terminal_readonly_list_for_cli(
            &terminals,
            &fx.core_cfg,
            &fx.tui_cfg,
            &json!({"backend_instance": "rx1"}),
            None,
            Instant::now() + TERMINAL_OVERALL_DEADLINE,
            Some(&fx.tmux_wrapper),
        )["terminals"]
            .as_array()
            .and_then(|entries| {
                entries
                    .iter()
                    .find(|entry| entry["is_terminal"] == json!(true))
            })
            .and_then(|entry| entry["target"].as_str())
            .expect("rex canonical target")
            .to_owned();

        let before = fx.counts();
        // `herdr_inspect` keeps its own `none` runtime summary; it is not a
        // pane tool and must not borrow a registered endpoint either.
        let inspected = mp2_call_body(&context, "herdr_inspect", &json!({}));
        assert_eq!(inspected["ok"], json!(true), "{inspected}");
        assert_eq!(inspected["runtime_backend"]["selected"], json!("none"));
        assert_eq!(
            inspected["terminal"],
            json!("not_configured"),
            "{inspected}"
        );
        assert_eq!(inspected["fallback_allowed"], Value::Null, "{inspected}");

        let refusal_code = crate::runtime_adapter::TERMINAL_RUNTIME_NOT_CONFIGURED_CODE;
        for (tool, arguments) in [
            (
                "herdr_prompt",
                json!({"target": "tui:w1:p1", "text": "mp2 probe"}),
            ),
            (
                "herdr_call",
                json!({
                    "method": "herdr_mcp.agent.task.dispatch",
                    "params": {
                        "target": "tui:w1:p1",
                        "text": "mp2 probe",
                        "idempotency_key": "mp2-none"
                    }
                }),
            ),
            (
                "herdr_call",
                json!({"method": "herdr_mcp.terminal.read", "params": {"backend_instance": "ghost"}}),
            ),
            (
                "herdr_call",
                json!({"method": "herdr_mcp.terminal.read", "params": {}}),
            ),
        ] {
            let body = mp2_call_body(&context, tool, &arguments);
            assert_eq!(body["ok"], json!(false), "{tool} {arguments}: {body}");
            assert_eq!(
                body["code"],
                json!(refusal_code),
                "{tool} {arguments}: {body}"
            );
            assert_eq!(body["fallback_allowed"], json!(false), "{tool}: {body}");
            assert_eq!(
                body["delivery_state"],
                json!("not_delivered"),
                "{tool}: {body}"
            );
        }
        // `herdr_exec` is workspace-local under `none`, not pane-class: it is
        // no longer refused by the terminal-runtime gate. With no
        // `workspace_roots` configured it still fails closed before launch,
        // without borrowing any terminal provider.
        let executed = mp2_call_body(
            &context,
            "herdr_exec",
            &json!({"command": "echo mp2", "workspace": "w1"}),
        );
        assert_eq!(executed["ok"], json!(false), "{executed}");
        assert_eq!(
            executed["reason"],
            json!("project_root_required"),
            "{executed}"
        );
        assert_eq!(
            executed["delivery_state"],
            json!("not_delivered"),
            "{executed}"
        );

        // Every refusal was decided before touching any provider, so no silent
        // switch to a registered or built-in endpoint happened.
        assert_eq!(
            fx.counts(),
            before,
            "a refused legacy call touched a provider under none"
        );

        // Explicit terminal.read of the registered endpoint still works under
        // `none`, and reaches only that endpoint.
        let read = mp2_call_body(
            &context,
            "herdr_call",
            &json!({"method": "herdr_mcp.terminal.read", "params": {"target": rex_target}}),
        );
        assert_eq!(read["ok"], json!(true), "{read}");
        assert!(
            read["content"]
                .as_str()
                .unwrap_or_default()
                .contains("REX_MP1_NEEDLE"),
            "{read}"
        );
        let after = fx.counts();
        assert!(
            after.3 > before.3,
            "explicit rex read must reach the registered endpoint"
        );
        assert_eq!(after.0, before.0, "core must stay untouched under none");
        assert_eq!(after.1, before.1, "tui must stay untouched under none");
        assert_eq!(after.2, before.2, "registered tmux must stay untouched");
    }

    #[cfg(unix)]
    struct Mp3aIsolatedHcEnv {
        hc_bin: std::path::PathBuf,
        root: std::path::PathBuf,
        home_dir: std::path::PathBuf,
        xdg_state: std::path::PathBuf,
        xdg_config: std::path::PathBuf,
        xdg_cache: std::path::PathBuf,
        tmp_dir: std::path::PathBuf,
        session: String,
        socket_path: std::path::PathBuf,
        _sock_guard: crate::test_env::TempUnixSocketGuard,
    }

    #[cfg(unix)]
    impl Mp3aIsolatedHcEnv {
        fn launch_isolated_hc(hc_bin: std::path::PathBuf, tag: &str) -> Self {
            use std::os::unix::fs::FileTypeExt;
            let base = if std::path::Path::new("/private/tmp").is_dir() {
                std::path::PathBuf::from("/private/tmp")
            } else {
                std::env::temp_dir()
            };
            let root = base.join(format!("hm-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let home_dir = root.join("home");
            let xdg_state = root.join("xdg_state");
            let xdg_config = root.join("xdg_config");
            let xdg_cache = root.join("xdg_cache");
            let tmp_dir = root.join("tmp");
            for dir in [&home_dir, &xdg_state, &xdg_config, &xdg_cache, &tmp_dir] {
                std::fs::create_dir_all(dir).unwrap();
            }
            let session = format!("mp3a{tag}{}", std::process::id());
            let socket_path = xdg_state
                .join("herdr-core")
                .join(&session)
                .join(format!("{session}.sock"));
            let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&socket_path);
            let env = Self {
                hc_bin,
                root,
                home_dir,
                xdg_state,
                xdg_config,
                xdg_cache,
                tmp_dir,
                session,
                socket_path,
                _sock_guard,
            };
            let out = env.cmd(&["server", "start", "--json"]);
            assert!(
                out.status.success(),
                "isolated hc server start failed: stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let meta = std::fs::symlink_metadata(&env.socket_path)
                .expect("private isolated hc socket must exist before use");
            assert!(
                meta.file_type().is_socket(),
                "private hc socket path must be a Unix socket: {}",
                env.socket_path.display()
            );
            crate::test_env::ensure_herdr_core_watchdog(
                &env.hc_bin,
                &env.xdg_state,
                &env.session,
                &env.socket_path,
            )
            .expect("arm isolated mp3a herdr-core watchdog");
            env
        }

        fn cmd(&self, args: &[&str]) -> std::process::Output {
            std::process::Command::new(&self.hc_bin)
                .env_clear()
                .env("HOME", &self.home_dir)
                .env("XDG_STATE_HOME", &self.xdg_state)
                .env("XDG_CONFIG_HOME", &self.xdg_config)
                .env("XDG_CACHE_HOME", &self.xdg_cache)
                .env("TMPDIR", &self.tmp_dir)
                .env("PATH", "/usr/bin:/bin")
                .env("HC_SESSION", &self.session)
                .env("HC_SOCKET", &self.socket_path)
                .args(args)
                .output()
                .expect("spawn isolated hc with env -i")
        }

        fn stop(&self) {
            let _ = self.cmd(&["server", "stop", "--json"]);
        }
    }

    #[cfg(unix)]
    impl Drop for Mp3aIsolatedHcEnv {
        fn drop(&mut self) {
            self.stop();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    fn mp3a_make_context<'a>(
        admitted: &'a AdmittedBackendConfig,
        state_store: &'a std::sync::Arc<std::sync::Mutex<crate::state_store::StateStore>>,
        client: &'a crate::herdr::HerdrClient,
        cache: &'a crate::state_cache::EventCache,
        exec: &'a crate::exec_sessions::ExecRegistry,
        prompt: &'a crate::prompt::PromptRegistry,
        skill: &'a crate::skill::SkillService,
        backend: &'a crate::runtime_adapter::RuntimeBackendSelection,
        device_id: &'a str,
    ) -> crate::mcp::RuntimeContext<'a> {
        crate::mcp::RuntimeContext {
            client,
            cache,
            exec,
            prompt,
            skill,
            state_store,
            caller_webchat_control_grants: &[],
            caller_webchat_authorization: None,
            caller_browser_session: None,
            caller_page_assist_grants: &[],
            caller_browser_on_other_device: false,
            caller_relayed_source_turn: None,
            caller_lease_holder_id: None,
            caller_lease_epoch: None,
            caller_lease_token: None,
            local_device_id: Some(device_id),
            caller_tailnet_device_id: None,
            browser_actuator: None,
            browser_mutation_gate: None,
            browser_mutation_admission: None,
            runtime_backend: backend,
            admitted_config: Some(admitted),
            trusted_local_ipc: true,
            caller_transport_is_relay: false,
            wire_request_id: None,
            request_cancellation: None,
        }
    }

    #[cfg(unix)]
    fn mp3a_herdr_call(
        ctx: &crate::mcp::RuntimeContext<'_>,
        method: &str,
        params: Value,
        client_request_id: Option<&str>,
    ) -> Value {
        let mut arguments = json!({ "method": method, "params": params });
        if let Some(key) = client_request_id {
            arguments
                .as_object_mut()
                .unwrap()
                .insert("client_request_id".to_owned(), json!(key));
        }
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "herdr_call", "arguments": arguments }
        });
        let resp = crate::mcp::handle(&req, ctx).unwrap();
        serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn mp3a_core_controlled_kill_main_path_on_isolated_real_hc() {
        use std::sync::{Arc, Mutex};
        let Some(hc_bin) = resolve_hc_binary_for_test() else {
            eprintln!("SKIPPED: hc binary not installed");
            return;
        };
        let _env_guard = crate::test_env::lock();
        let hc = Mp3aIsolatedHcEnv::launch_isolated_hc(hc_bin, "main");
        let work_dir = hc.root.join("work");
        let state_dir = hc.root.join("mcp-state");
        std::fs::create_dir_all(&work_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        let work_canon = std::fs::canonicalize(&work_dir).unwrap();
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_canon);

        let config_path = hc.root.join("config.json");
        let cfg = Config {
            runtime_herdr_core_socket: Some(hc.socket_path.to_string_lossy().into_owned()),
            ..Default::default()
        };
        std::fs::write(&config_path, cfg.render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );
        let state_store = Arc::new(Mutex::new(
            crate::state_store::StateStore::open_in_dir(&state_dir, "state").unwrap(),
        ));
        let client = crate::herdr::HerdrClient::detached();
        let cache = crate::state_cache::EventCache::detached();
        let exec = crate::exec_sessions::ExecRegistry::new(hc.root.join("exec")).unwrap();
        let prompt = crate::prompt::PromptRegistry::with_store_only(Arc::clone(&state_store));
        let skill = crate::skill::SkillService::default();
        let backend = crate::runtime_adapter::RuntimeBackendSelection {
            backend: crate::runtime_adapter::RuntimeBackend::Tui,
            source: "test",
            herdr_core_socket: Some(hc.socket_path.clone()),
        };
        let ctx = mp3a_make_context(
            &admitted,
            &state_store,
            &client,
            &cache,
            &exec,
            &prompt,
            &skill,
            &backend,
            "ws-mp3a-main",
        );

        // 1. MP1 capability projection and method catalog advertise Core kill.
        let listed = mp3a_herdr_call(&ctx, TERMINAL_LIST_METHOD, json!({}), None);
        assert_eq!(listed["ok"], json!(true), "{listed}");
        let core_provider = listed["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["kind"] == json!("herdr-core"))
            .expect("core provider in terminal.list");
        assert_eq!(core_provider["capabilities"]["kill"], json!("supported"));
        let kill_schema = crate::progressive_skills::local_method_schemas("terminal.kill")
            .into_iter()
            .find(|s| s["method"] == json!(TERMINAL_KILL_METHOD))
            .expect("terminal.kill schema");
        assert!(
            kill_schema["description"]
                .as_str()
                .unwrap_or_default()
                .contains("Core"),
            "{kill_schema}"
        );

        // 2. Run a live terminal on isolated real Core, then kill with fresh ref + client_request_id.
        let run_resp = mp3a_herdr_call(
            &ctx,
            TERMINAL_RUN_METHOD,
            json!({
                "backend_instance": "core",
                "argv": ["/bin/sh", "-c", "sleep 60"],
                "cwd": work_canon.to_string_lossy(),
            }),
            Some("mp3a-run-main-0001"),
        );
        assert_eq!(run_resp["ok"], json!(true), "{run_resp}");
        assert_eq!(run_resp["receipt_recorded"], json!(true), "{run_resp}");
        let fresh_ref = run_resp["terminal_ref"].as_str().unwrap().to_owned();
        let address = run_resp["address"].as_str().unwrap().to_owned();
        let created_ms = run_resp["created_ms"].as_u64().unwrap();
        let endpoint_id = run_resp["endpoint_identity"].as_str().unwrap().to_owned();
        let op_id = run_resp["creation_receipt"]["op_id"]
            .as_str()
            .unwrap()
            .to_owned();

        let kill_resp = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({ "terminal_ref": fresh_ref }),
            Some("mp3a-kill-main-0001"),
        );
        assert_eq!(kill_resp["ok"], json!(true), "{kill_resp}");
        assert_eq!(
            kill_resp["delivery_state"],
            json!("delivered"),
            "{kill_resp}"
        );
        assert_eq!(kill_resp["killed"], json!(true), "{kill_resp}");
        assert_eq!(kill_resp["already_finished"], json!(false), "{kill_resp}");
        assert_eq!(kill_resp["state"], json!("finished"), "{kill_resp}");
        assert_eq!(kill_resp["reason"], json!("killed"), "{kill_resp}");
        assert_eq!(kill_resp["receipt_reclaimed"], json!(true), "{kill_resp}");
        assert_eq!(kill_resp["address"], json!(address));
        assert_eq!(kill_resp["created_ms"], json!(created_ms));

        // 3. `terminal.get` confirms the same object is finished/killed; receipt is reclaimed.
        let get_resp = mp3a_herdr_call(
            &ctx,
            crate::progressive_skills::CORE_TERMINALS_GET_METHOD,
            json!({ "terminal": address }),
            None,
        );
        assert_eq!(get_resp["ok"], json!(true), "{get_resp}");
        assert_eq!(get_resp["terminal"]["address"], json!(address));
        assert_eq!(get_resp["terminal"]["created_ms"], json!(created_ms));
        assert_eq!(get_resp["terminal"]["state"], json!("finished"));
        assert_eq!(get_resp["terminal"]["reason"], json!("killed"));
        {
            let store = state_store.lock().unwrap();
            let row = store
                .operation_ledger(&format!("core_receipt:{op_id}"))
                .unwrap()
                .expect("receipt row");
            assert_eq!(row.phase.as_deref(), Some("reclaimed"));
            assert_eq!(row.state.as_deref(), Some("reclaimed"));
            assert!(
                core_terminal::find_matching_creation_receipt(
                    &store,
                    &endpoint_id,
                    &address,
                    created_ms
                )
                .unwrap()
                .is_none()
            );
        }

        // 4. Natural-exit target is reported as already finished, not killed by this request.
        let nat_run = mp3a_herdr_call(
            &ctx,
            TERMINAL_RUN_METHOD,
            json!({
                "backend_instance": "core",
                "argv": ["/bin/sh", "-c", "exit 0"],
                "cwd": work_canon.to_string_lossy(),
            }),
            Some("mp3a-run-nat-0001"),
        );
        assert_eq!(nat_run["ok"], json!(true), "{nat_run}");
        let nat_ref = nat_run["terminal_ref"].as_str().unwrap().to_owned();
        let nat_addr = nat_run["address"].as_str().unwrap().to_owned();
        let nat_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < nat_deadline {
            let g = mp3a_herdr_call(
                &ctx,
                crate::progressive_skills::CORE_TERMINALS_GET_METHOD,
                json!({ "terminal": nat_addr }),
                None,
            );
            if g["terminal"]["state"] == json!("finished") {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let nat_kill = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({ "terminal_ref": nat_ref }),
            Some("mp3a-kill-nat-0001"),
        );
        assert_eq!(nat_kill["ok"], json!(false), "{nat_kill}");
        assert_eq!(nat_kill["code"], json!("finished"), "{nat_kill}");
        assert_eq!(nat_kill["killed"], json!(false), "{nat_kill}");
        assert_eq!(nat_kill["already_finished"], json!(true), "{nat_kill}");
        assert_eq!(nat_kill["reason"], json!("exited"), "{nat_kill}");
        assert_eq!(
            nat_kill["delivery_state"],
            json!("not_delivered"),
            "{nat_kill}"
        );

        // 5. Stop the isolated server so any second RPC would fail, and prove same-key replay succeeds locally.
        hc.stop();
        assert!(
            !hc.socket_path.exists(),
            "isolated hc socket must disappear after server stop"
        );
        let replay = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({ "terminal_ref": fresh_ref }),
            Some("mp3a-kill-main-0001"),
        );
        assert_eq!(replay["ok"], json!(true), "{replay}");
        assert_eq!(replay["deduplicated"], json!(true), "{replay}");
        assert_eq!(replay["idempotency_persisted"], json!(true), "{replay}");
    }

    #[cfg(unix)]
    #[test]
    fn mp3a_core_controlled_kill_failure_paths_unknown_refusals_and_isolation() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let _env_guard = crate::test_env::lock();
        let base = if std::path::Path::new("/private/tmp").is_dir() {
            std::path::PathBuf::from("/private/tmp")
        } else {
            std::env::temp_dir()
        };
        let root = base.join(format!("hm-mp3a-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state_dir = root.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &root);

        let core_sock = root.join("fake-core.sock");
        let rex_sock = root.join("fake-rex.sock");
        let _core_guard = crate::test_env::TempUnixSocketGuard::file(&core_sock);
        let _rex_guard = crate::test_env::TempUnixSocketGuard::file(&rex_sock);
        let core_listener = UnixListener::bind(&core_sock).unwrap();
        let rex_listener = UnixListener::bind(&rex_sock).unwrap();
        core_listener.set_nonblocking(true).unwrap();
        rex_listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let kill_calls = Arc::new(AtomicUsize::new(0));
        let other_provider_calls = Arc::new(AtomicUsize::new(0));
        let created_ms = 1_796_800_000_000u64;

        let stop_rex = Arc::clone(&stop);
        let other_bg = Arc::clone(&other_provider_calls);
        let rex_srv = std::thread::spawn(move || {
            while !stop_rex.load(Ordering::SeqCst) {
                match rex_listener.accept() {
                    Ok((stream, _)) => {
                        other_bg.fetch_add(1, Ordering::SeqCst);
                        drop(stream);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let stop_core = Arc::clone(&stop);
        let kill_bg = Arc::clone(&kill_calls);
        let root_str = root.to_string_lossy().into_owned();
        let core_srv = std::thread::spawn(move || {
            while !stop_core.load(Ordering::SeqCst) {
                let (mut stream, _) = match core_listener.accept() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = stream.set_nonblocking(false);
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    let id = req["id"].clone();
                    let method = req["method"].as_str().unwrap_or("");
                    let params = &req["params"];
                    let reply = match method {
                        "hello" => json!({
                            "jsonrpc": "2.0", "id": id,
                            "result": {
                                "generation": 1,
                                "core": { "id": "core_mp3a_fail", "name": "mp3a" },
                                "version": "0.1.23",
                                "methods": ["server.status", "terminal.list", "terminal.get", "terminal.read", "terminal.kill"]
                            }
                        }),
                        "terminal.get" => {
                            let addr = params["terminal"].as_str().unwrap_or("t_drop");
                            json!({
                                "jsonrpc": "2.0", "id": id,
                                "result": {
                                    "address": addr, "created_ms": created_ms, "state": "live",
                                    "cwd": root_str, "title": "live", "reported": true,
                                    "keep": false, "labels": {}, "argv": ["sh"],
                                    "screen": "exact", "cols": 80, "rows": 24
                                }
                            })
                        }
                        "terminal.kill" => {
                            kill_bg.fetch_add(1, Ordering::SeqCst);
                            let addr = params["terminal"].as_str().unwrap_or("");
                            match addr {
                                "t_drop" => break,
                                "t_race_exit" => json!({
                                    "jsonrpc": "2.0", "id": id,
                                    "result": {
                                        "address": "t_race_exit", "created_ms": created_ms,
                                        "state": "finished", "reason": "exited", "exit_code": 0,
                                        "finished_ms": created_ms + 500, "labels": {},
                                        "argv": ["sh"], "cwd": root_str, "screen": "exact", "cols": 80, "rows": 24
                                    }
                                }),
                                "t_bad_resp" => json!({
                                    "jsonrpc": "2.0", "id": id,
                                    "result": {
                                        "address": "t_bad_resp", "created_ms": created_ms,
                                        "labels": {}, "argv": ["sh"], "cwd": root_str,
                                        "screen": "exact", "cols": 80, "rows": 24
                                    }
                                }),
                                "t_reclaim_fail" => json!({
                                    "jsonrpc": "2.0", "id": id,
                                    "result": {
                                        "address": "t_reclaim_fail", "created_ms": created_ms,
                                        "state": "finished", "reason": "killed", "signal": 1,
                                        "finished_ms": created_ms + 600, "labels": {},
                                        "argv": ["sh"], "cwd": root_str, "screen": "exact", "cols": 80, "rows": 24
                                    }
                                }),
                                _ => {
                                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32004, "message": "not found", "data": {"kind": "not_found"}}})
                                }
                            }
                        }
                        _ => {
                            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "unsupported"}})
                        }
                    };
                    if writeln!(stream, "{reply}").is_err() || stream.flush().is_err() {
                        break;
                    }
                }
            }
        });

        let state_store = Arc::new(Mutex::new(
            crate::state_store::StateStore::open_in_dir(&state_dir, "state").unwrap(),
        ));
        {
            let mut store = state_store.lock().unwrap();
            for (op_id, addr) in [
                ("op_mp3a_drop", "t_drop"),
                ("op_mp3a_race_exit", "t_race_exit"),
                ("op_mp3a_bad_resp", "t_bad_resp"),
                ("op_mp3a_reclaim_fail", "t_reclaim_fail"),
            ] {
                core_terminal::record_creation_receipt(
                    &mut store,
                    &core_terminal::CoreCreationReceipt {
                        schema_version: 1,
                        op_id: op_id.to_owned(),
                        source: "terminal_run".to_owned(),
                        task_id: None,
                        core_id: "core_mp3a_fail".to_owned(),
                        address: addr.to_owned(),
                        created_ms,
                        cwd: root.to_string_lossy().into_owned(),
                        recorded_at_ms: created_ms + 10,
                    },
                )
                .unwrap();
            }
        }

        let config_path = root.join("config.json");
        let mut cfg = Config {
            runtime_herdr_core_socket: Some(core_sock.to_string_lossy().into_owned()),
            ..Default::default()
        };
        cfg.terminals.rex.insert(
            "peer_rex".to_owned(),
            rex_sock.to_string_lossy().into_owned(),
        );
        std::fs::write(&config_path, cfg.render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );
        let client = crate::herdr::HerdrClient::detached();
        let cache = crate::state_cache::EventCache::detached();
        let exec = crate::exec_sessions::ExecRegistry::new(root.join("exec")).unwrap();
        let prompt = crate::prompt::PromptRegistry::with_store_only(Arc::clone(&state_store));
        let skill = crate::skill::SkillService::default();
        let backend = crate::runtime_adapter::RuntimeBackendSelection {
            backend: crate::runtime_adapter::RuntimeBackend::Tui,
            source: "test",
            herdr_core_socket: Some(core_sock.clone()),
        };
        let ctx = mp3a_make_context(
            &admitted,
            &state_store,
            &client,
            &cache,
            &exec,
            &prompt,
            &skill,
            &backend,
            "ws-mp3a-fail",
        );

        // 1. Missing client_request_id, no-receipt user terminal, and stale ref -> refused with ZERO kills.
        let missing_key = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({ "target": "core:t_drop" }),
            None,
        );
        assert_eq!(missing_key["ok"], json!(false));
        assert_eq!(missing_key["code"], json!("invalid_params"));
        assert_eq!(missing_key["delivery_state"], json!("not_delivered"));

        let no_receipt = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({ "target": "core:t_user" }),
            Some("mp3a-fail-noreceipt"),
        );
        assert_eq!(no_receipt["ok"], json!(false));
        assert_eq!(no_receipt["code"], json!("creation_receipt_missing"));
        assert_eq!(no_receipt["delivery_state"], json!("not_delivered"));

        let stale_ref = format!(
            "core_ref_v1|core|core_mp3a_fail|unix:999999:1:1:core_mp3a_fail|t_drop|{created_ms}"
        );
        let stale = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({ "terminal_ref": stale_ref }),
            Some("mp3a-fail-stale"),
        );
        assert_eq!(stale["ok"], json!(false));
        assert_eq!(stale["code"], json!("stale_generation"));
        assert_eq!(stale["delivery_state"], json!("not_delivered"));
        assert_eq!(kill_calls.load(Ordering::SeqCst), 0);

        // 2. Dropped response after send -> unknown, retryable=false; replay AND new-key send ZERO extra kill.
        let drop_resp = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({ "target": "core:t_drop" }),
            Some("mp3a-fail-drop-1"),
        );
        assert_eq!(drop_resp["ok"], json!(false), "{drop_resp}");
        assert_eq!(drop_resp["delivery_state"], json!("unknown"), "{drop_resp}");
        assert_eq!(drop_resp["retryable"], json!(false), "{drop_resp}");
        assert_eq!(drop_resp["fallback_allowed"], json!(false), "{drop_resp}");
        assert_eq!(kill_calls.load(Ordering::SeqCst), 1);
        {
            let store = state_store.lock().unwrap();
            let row = store
                .operation_ledger("core_receipt:op_mp3a_drop")
                .unwrap()
                .unwrap();
            assert_eq!(row.phase.as_deref(), Some("kill_unknown"));
        }

        let drop_replay = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({ "target": "core:t_drop" }),
            Some("mp3a-fail-drop-1"),
        );
        assert_eq!(drop_replay["ok"], json!(false), "{drop_replay}");
        assert_eq!(
            drop_replay["code"],
            json!("delivery_unknown"),
            "{drop_replay}"
        );
        assert_eq!(drop_replay["retryable"], json!(false));
        assert_eq!(kill_calls.load(Ordering::SeqCst), 1);

        let drop_new_key = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({ "target": "core:t_drop" }),
            Some("mp3a-fail-drop-2"),
        );
        assert_eq!(drop_new_key["ok"], json!(false), "{drop_new_key}");
        assert_eq!(
            drop_new_key["code"],
            json!("kill_outcome_unknown"),
            "{drop_new_key}"
        );
        assert_eq!(drop_new_key["delivery_state"], json!("not_delivered"));
        assert_eq!(kill_calls.load(Ordering::SeqCst), 1);

        // 3. Natural exit in RPC window -> reported as finished, not killed.
        let race_exit = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({ "target": "core:t_race_exit" }),
            Some("mp3a-fail-race-exit"),
        );
        assert_eq!(race_exit["ok"], json!(false), "{race_exit}");
        assert_eq!(race_exit["code"], json!("finished"), "{race_exit}");
        assert_eq!(race_exit["killed"], json!(false), "{race_exit}");
        assert_eq!(race_exit["already_finished"], json!(true), "{race_exit}");
        assert_eq!(race_exit["reason"], json!("exited"), "{race_exit}");
        assert_eq!(race_exit["exit_code"], json!(0), "{race_exit}");
        assert_eq!(kill_calls.load(Ordering::SeqCst), 2);

        // 4. Response missing explicit `state` -> kill_unconfirmed (unknown), never synthesized/reclaimed, no second kill.
        let bad_resp = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({ "target": "core:t_bad_resp" }),
            Some("mp3a-fail-bad-resp-1"),
        );
        assert_eq!(bad_resp["ok"], json!(false), "{bad_resp}");
        assert_eq!(bad_resp["code"], json!("kill_unconfirmed"), "{bad_resp}");
        assert_eq!(bad_resp["delivery_state"], json!("unknown"), "{bad_resp}");
        assert_eq!(bad_resp["retryable"], json!(false));
        assert_eq!(kill_calls.load(Ordering::SeqCst), 3);
        let bad_resp_2 = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({ "target": "core:t_bad_resp" }),
            Some("mp3a-fail-bad-resp-2"),
        );
        assert_eq!(bad_resp_2["code"], json!("kill_outcome_unknown"));
        assert_eq!(kill_calls.load(Ordering::SeqCst), 3);

        // 5. Receipt-update failure reported truthfully (`receipt_reclaimed: false`, `receipt_update_error`)
        //    and NEVER triggers a second kill on replay or new key.
        {
            let conn = rusqlite::Connection::open(state_dir.join("state.db")).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER mp3a_block_reclaim BEFORE UPDATE ON operations
                 WHEN NEW.op_id = 'core_receipt:op_mp3a_reclaim_fail' AND NEW.phase = 'reclaimed'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected_reclaim_failure');
                 END;",
            )
            .unwrap();
        }
        let reclaim_fail = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({ "target": "core:t_reclaim_fail" }),
            Some("mp3a-fail-reclaim-1"),
        );
        assert_eq!(reclaim_fail["ok"], json!(true), "{reclaim_fail}");
        assert_eq!(reclaim_fail["killed"], json!(true), "{reclaim_fail}");
        assert_eq!(
            reclaim_fail["receipt_reclaimed"],
            json!(false),
            "{reclaim_fail}"
        );
        assert!(
            reclaim_fail["receipt_update_error"]
                .as_str()
                .unwrap_or_default()
                .contains("injected_reclaim_failure"),
            "{reclaim_fail}"
        );
        assert_eq!(kill_calls.load(Ordering::SeqCst), 4);
        let reclaim_new_key = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({ "target": "core:t_reclaim_fail" }),
            Some("mp3a-fail-reclaim-2"),
        );
        assert_eq!(reclaim_new_key["ok"], json!(false), "{reclaim_new_key}");
        assert_eq!(reclaim_new_key["code"], json!("kill_outcome_unknown"));
        assert_eq!(kill_calls.load(Ordering::SeqCst), 4);
        assert_eq!(other_provider_calls.load(Ordering::SeqCst), 0);

        stop.store(true, Ordering::SeqCst);
        let _ = core_srv.join();
        let _ = rex_srv.join();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn r15_par2_rex_keys_main_path_ack_accepted_and_projections_consistent() {
        use std::sync::{Arc, Mutex};

        let _env_guard = crate::test_env::lock();
        let state = Arc::new(Mutex::new(B5MockRexState::new()));
        let server = b5_start_stateful_mock_rex(Arc::clone(&state)).await;
        let (root, admitted, state_dir, work_dir) = b5_setup_env(
            "par2-main",
            "rex-work",
            &server.socket_path,
            crate::config::RuntimeBackend::Tui,
        );
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);

        let store = Arc::new(Mutex::new(
            crate::state_store::StateStore::open_in_dir(&state_dir, "state").unwrap(),
        ));
        let client = crate::herdr::HerdrClient::detached();
        let cache = crate::state_cache::EventCache::detached();
        let exec = crate::exec_sessions::ExecRegistry::new(root.join("exec")).unwrap();
        let prompt = crate::prompt::PromptRegistry::with_store_only(Arc::clone(&store));
        let skill = crate::skill::SkillService::default();
        let backend = crate::runtime_adapter::RuntimeBackendSelection {
            backend: crate::runtime_adapter::RuntimeBackend::Tui,
            source: "test",
            herdr_core_socket: None,
        };
        let ctx = mp3a_make_context(
            &admitted,
            &store,
            &client,
            &cache,
            &exec,
            &prompt,
            &skill,
            &backend,
            "dev_par2_main",
        );

        let created = mp3a_herdr_call(
            &ctx,
            TERMINAL_RUN_METHOD,
            json!({
                "backend_instance": "rex-work",
                "argv": ["/bin/sh", "-c", "sleep 5"],
                "cwd": work_dir.to_string_lossy(),
            }),
            Some("par2-run-1"),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        assert_eq!(created["delivery_state"], json!("delivered"), "{created}");
        let terminal_ref = created["terminal_ref"].as_str().unwrap().to_owned();

        // 1. Rex `terminal.keys` full ACK -> `accepted`, ok=false, retryable=false, durable ledger settled as `accepted`.
        let before_keys = server.received.lock().unwrap().len();
        let keys_resp = mp3a_herdr_call(
            &ctx,
            TERMINAL_KEYS_METHOD,
            json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
                "keys": ["a", "enter"],
                "allow_submit": true,
            }),
            Some("par2-keys-1"),
        );
        assert_eq!(keys_resp["ok"], json!(false), "{keys_resp}");
        assert_eq!(keys_resp["code"], json!("delivery_accepted"), "{keys_resp}");
        assert_eq!(
            keys_resp["delivery_state"],
            json!("accepted"),
            "{keys_resp}"
        );
        assert_eq!(keys_resp["receipt_state"], json!("accepted"), "{keys_resp}");
        assert_eq!(keys_resp["retryable"], json!(false), "{keys_resp}");
        assert_eq!(keys_resp["fallback_allowed"], json!(false), "{keys_resp}");
        assert_eq!(keys_resp["keys_sent"], json!(2), "{keys_resp}");
        assert_eq!(keys_resp["frames_acked"], json!(4), "{keys_resp}");
        assert_eq!(
            keys_resp["safe_retry_mode"],
            json!("inspect_before_retry"),
            "{keys_resp}"
        );
        assert_eq!(
            b5_frame_kinds(&server.received.lock().unwrap()[before_keys..]),
            vec![
                "hello",
                "server.status",
                "session.attach_all",
                "session.list_blocks",
                "block.event",
                "block.event",
                "block.event",
                "block.event",
            ]
        );
        let recorded = state.lock().unwrap().recorded_key_events.clone();
        assert_eq!(recorded.len(), 4);
        assert_eq!(recorded[0]["event"]["payload"]["key"], json!("key_a"));
        assert_eq!(recorded[0]["event"]["payload"]["action"], json!("press"));
        assert_eq!(recorded[1]["event"]["payload"]["action"], json!("release"));
        assert_eq!(recorded[2]["event"]["payload"]["key"], json!("enter"));
        assert_eq!(recorded[2]["event"]["payload"]["action"], json!("press"));
        assert_eq!(recorded[3]["event"]["payload"]["action"], json!("release"));

        // 2. Same-key replay sends zero network frames and preserves `accepted` (distinct from `unknown`).
        let frames_before_replay = server.received.lock().unwrap().len();
        let replay = mp3a_herdr_call(
            &ctx,
            TERMINAL_KEYS_METHOD,
            json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
                "keys": ["a", "enter"],
                "allow_submit": true,
            }),
            Some("par2-keys-1"),
        );
        assert_eq!(server.received.lock().unwrap().len(), frames_before_replay);
        assert_eq!(replay["ok"], json!(false), "{replay}");
        assert_eq!(replay["code"], json!("delivery_accepted"), "{replay}");
        assert_eq!(replay["delivery_state"], json!("accepted"), "{replay}");
        assert_eq!(replay["state"], json!("accepted"), "{replay}");
        assert_eq!(replay["deduplicated"], json!(true), "{replay}");
        assert_eq!(replay["retryable"], json!(false), "{replay}");

        // 3. `request.status` preserves `accepted` vs `unknown`.
        let status = mp3a_herdr_call(
            &ctx,
            crate::progressive_skills::REQUEST_STATUS_METHOD,
            json!({ "client_request_id": "par2-keys-1" }),
            None,
        );
        assert_eq!(status["ok"], json!(true), "{status}");
        assert_eq!(status["found"], json!(true), "{status}");
        assert_eq!(status["durable"], json!(true), "{status}");
        assert_eq!(status["state"], json!("accepted"), "{status}");
        assert_eq!(status["delivery_state"], json!("accepted"), "{status}");
        assert_eq!(
            status["result"]["code"],
            json!("delivery_accepted"),
            "{status}"
        );

        // 4. Ledger classifier settles `accepted` and `unknown` BEFORE `ok:true -> applied`.
        assert_eq!(
            crate::request_ledger::classify_result_state(&json!({
                "ok": true,
                "delivery_state": "accepted",
            })),
            crate::request_ledger::RequestLedgerState::Accepted
        );
        assert_eq!(
            crate::request_ledger::classify_result_state(&json!({
                "ok": true,
                "delivery_state": "unknown",
            })),
            crate::request_ledger::RequestLedgerState::Unknown
        );

        // 5. All three projections (`terminal.list`, `herdr_methods`, `herdr_inspect`) match.
        let listed = mp3a_herdr_call(&ctx, TERMINAL_LIST_METHOD, json!({}), None);
        let rex_provider = listed["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["instance"] == json!("rex-work"))
            .unwrap();
        assert_eq!(rex_provider["capabilities"]["keys"], json!("supported"));
        assert_eq!(
            rex_provider["delivery_state_max"]["keys"],
            json!("accepted")
        );

        let call_tool =
            |tool: &str, args: Value, caller: &crate::mcp::RuntimeContext<'_>| -> Value {
                let req = json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": args }
                });
                let resp = crate::mcp::handle(&req, caller).unwrap();
                serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap()
            };
        let methods = call_tool("herdr_methods", json!({ "query": "terminal.keys" }), &ctx);
        let keys_schema = methods["methods"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["method"] == json!(TERMINAL_KEYS_METHOD))
            .unwrap();
        assert_eq!(keys_schema["delivery_state_max"]["rex"], json!("accepted"));
        assert_eq!(
            keys_schema["delivery_state_max"]["herdr-core"],
            json!("delivered")
        );
        assert_eq!(
            keys_schema["delivery_state_max"]["tmux"],
            json!("delivered")
        );

        let inspect_default = call_tool("herdr_inspect", json!({}), &ctx);
        assert!(inspect_default.get("terminal_providers").is_none());
        let remote_ctx = crate::mcp::RuntimeContext {
            caller_transport_is_relay: true,
            ..ctx
        };
        let inspect_remote = call_tool(
            "herdr_inspect",
            json!({ "terminal_providers": true }),
            &remote_ctx,
        );
        assert!(inspect_remote.get("terminal_providers").is_none());

        let inspect_local = call_tool("herdr_inspect", json!({ "terminal_providers": true }), &ctx);
        let inspect_rex = inspect_local["terminal_providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["instance"] == json!("rex-work"))
            .unwrap();
        assert_eq!(inspect_rex["capabilities"]["keys"], json!("supported"));
        assert_eq!(inspect_rex["delivery_state_max"]["keys"], json!("accepted"));

        // 6. All providers share the same table: `get` is supported across all
        //    providers (and PTY on supported platforms), and PTY's write limits
        //    are the table's `delivered`. This test is `#[cfg(unix)]`, so the
        //    platform gate is asserted explicitly rather than assumed.
        let get_schema = crate::progressive_skills::local_method_schemas("terminal.get")
            .into_iter()
            .find(|s| s["method"] == json!(crate::progressive_skills::TERMINAL_GET_METHOD))
            .expect("terminal.get schema must be advertised on all platforms");
        assert!(
            get_schema.get("delivery_state_max").is_none(),
            "{get_schema}"
        );
        let pty_row = |rows: &Value| -> Option<Value> {
            rows.as_array()
                .expect("provider rows")
                .iter()
                .find(|p| p["instance"] == json!(crate::pty_terminal::ALIAS))
                .cloned()
        };
        if crate::pty_terminal::SUPPORTED {
            let listed_pty = pty_row(&listed["providers"]).expect("pty row in terminal.list");
            let inspect_pty =
                pty_row(&inspect_local["terminal_providers"]).expect("pty row in herdr_inspect");
            for row in [&listed_pty, &inspect_pty] {
                assert_eq!(row["kind"], json!("pty"), "{row}");
                for verb in [
                    "events", "get", "keys", "kill", "label", "rm", "run", "send", "wait", "put",
                    "exec",
                ] {
                    assert_eq!(
                        row["capabilities"][verb],
                        json!("supported"),
                        "{verb}: {row}"
                    );
                }
                assert_eq!(
                    row["capabilities"]["dispatch_agent"],
                    json!("unsupported"),
                    "dispatch_agent: {row}"
                );
                for verb in ["run", "send", "keys", "kill", "label", "rm", "put"] {
                    assert_eq!(
                        row["delivery_state_max"][verb],
                        json!("delivered"),
                        "{verb}: {row}"
                    );
                }
                // exec can never exceed accepted: the .started proof is
                // forgeable by same-UID code (PAR7 identity rule).
                assert_eq!(
                    row["delivery_state_max"]["exec"],
                    json!("accepted"),
                    "exec: {row}"
                );
                assert!(
                    row["delivery_state_max"].get("dispatch_agent").is_none(),
                    "unsupported dispatch_agent carries no delivery grade: {row}"
                );
                assert!(
                    row["delivery_state_max"].get("get").is_none(),
                    "read verb must not carry a delivery limit: {row}"
                );
            }
            // Both projections describe the same live PTY endpoint.
            assert_eq!(
                listed_pty["endpoint_identity"],
                inspect_pty["endpoint_identity"]
            );
            assert_eq!(listed_pty["generation"], inspect_pty["generation"]);
            // `herdr_methods` carries the PTY limit for the same verb.
            assert_eq!(keys_schema["delivery_state_max"]["pty"], json!("delivered"));
        } else {
            // Unsupported platforms expose no PTY provider row.
            assert!(pty_row(&listed["providers"]).is_none(), "{listed}");
            assert!(
                pty_row(&inspect_local["terminal_providers"]).is_none(),
                "{inspect_local}"
            );
        }

        drop(server);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// R16: every projection of one tmux endpoint derives write availability
    /// from the same write-opt-in fact. `providers[]`/`herdr_inspect` already
    /// gate on it; `endpoints[]` and `terminal.get` used to re-emit the
    /// declared matrix verbatim, advertising `run`/`send`/`keys`/`kill`/
    /// `label`/`put`/`exec` as available on an endpoint that refuses them.
    #[cfg(unix)]
    #[test]
    fn tmux_endpoint_capabilities_follow_write_opt_in() {
        use crate::hm::tests::fake_core::temp_socket_dir;
        use crate::hm::tests::fake_endpoints::write_fake_tmux_script;
        use std::os::unix::net::UnixListener;

        const WRITE_VERBS: [&str; 7] = ["run", "send", "keys", "kill", "label", "put", "exec"];

        let _env_guard = crate::test_env::lock();
        let root = temp_socket_dir("r16caps");
        let tmux_sock = root.join("tmux.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&tmux_sock);
        let _listener = UnixListener::bind(&tmux_sock).expect("bind fake tmux socket");
        let fake_tmux = write_fake_tmux_script(&root, "R16_CAPS_LINE\n");
        // The read-only entrypoints resolve `tmux` from PATH (no override
        // parameter), so the fake executable is exposed there for this test.
        let bin_dir = root.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::copy(&fake_tmux, bin_dir.join("tmux")).unwrap();
        let mut paths = vec![bin_dir];
        if let Some(existing) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&existing));
        }
        let joined = std::env::join_paths(paths).expect("join PATH entries");
        let _path_env = RestoreEnvVar::set("PATH", joined);

        let mut terminals = TerminalsConfig::default();
        terminals
            .tmux
            .insert("tm1".to_owned(), tmux_sock.to_string_lossy().into_owned());

        // Opt-in disabled: every projection must report write verbs unavailable.
        let listed =
            terminal_readonly_call_with_config(&terminals, TERMINAL_LIST_METHOD, &json!({}));
        assert_eq!(listed["ok"], json!(true), "{listed}");
        let listed_endpoint = listed["endpoints"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["backend_kind"] == json!("tmux")))
            .unwrap_or_else(|| panic!("missing tmux endpoint summary: {listed}"));
        let listed_provider = listed["providers"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["kind"] == json!("tmux")))
            .unwrap_or_else(|| panic!("missing tmux provider row: {listed}"));
        let got = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_GET_METHOD,
            &json!({"target": "tmux:%1"}),
        );
        assert_eq!(got["ok"], json!(true), "{got}");
        for verb in WRITE_VERBS {
            assert_eq!(
                listed_provider["capabilities"][verb],
                json!("unavailable"),
                "list providers[] must not advertise write verb '{verb}' without opt-in: {listed}"
            );
            assert_eq!(
                listed_endpoint["capabilities"][verb],
                json!("unavailable"),
                "list endpoints[] must not advertise write verb '{verb}' without opt-in: {listed}"
            );
            assert_eq!(
                got["capabilities"][verb],
                json!("unavailable"),
                "terminal.get must not advertise write verb '{verb}' without opt-in: {got}"
            );
        }
        // Read verbs and the closed verbs are unaffected by write opt-in.
        for projection in [
            listed_provider["capabilities"].clone(),
            listed_endpoint["capabilities"].clone(),
            got["capabilities"].clone(),
        ] {
            assert_eq!(projection["read"], json!("supported"), "{projection}");
            assert_eq!(
                projection["dispatch_agent"],
                json!("unsupported"),
                "{projection}"
            );
        }

        // Opt-in enabled: the same projections advertise the write verbs.
        terminals.tmux_write_opt_in.insert("tm1".to_owned());
        let opted_list =
            terminal_readonly_call_with_config(&terminals, TERMINAL_LIST_METHOD, &json!({}));
        let opted_endpoint = opted_list["endpoints"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["backend_kind"] == json!("tmux")))
            .unwrap_or_else(|| panic!("missing tmux endpoint summary: {opted_list}"));
        let opted_get = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_GET_METHOD,
            &json!({"target": "tmux:%1"}),
        );
        assert_eq!(opted_get["ok"], json!(true), "{opted_get}");
        for verb in WRITE_VERBS {
            assert_eq!(
                opted_endpoint["capabilities"][verb],
                json!("supported"),
                "opted-in list endpoints[] must advertise '{verb}': {opted_list}"
            );
            assert_eq!(
                opted_get["capabilities"][verb],
                json!("supported"),
                "opted-in terminal.get must advertise '{verb}': {opted_get}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tmux_summary_capabilities_follow_write_opt_in() {
        #[cfg(unix)]
        let fx = Mp1Providers::launch_mp1("s1tmux").await;
        #[cfg(unix)]
        let _env = fx.inspect_env();
        #[cfg(unix)]
        let summary = |opted_in: bool| {
            let mut terminals = fx.terminals();
            terminals.rex.clear();
            if !opted_in {
                terminals.tmux_write_opt_in.clear();
            }
            let backend = crate::config::RuntimeBackend::Tui;
            let (_, admitted) = mp2_config(
                &fx.root,
                backend,
                Some(&fx.root.join("core.sock")),
                &terminals,
            );
            project_terminal_providers_summary(Some(&admitted), backend, None)
        };
        // Platforms without Unix sockets exercise the same policy with a successful inventory.
        #[cfg(not(unix))]
        let summary = |opted_in: bool| {
            let mut terminals = TerminalsConfig::default();
            if opted_in {
                terminals.tmux_write_opt_in.insert("tm1".into());
            }
            let mut inventory = ProviderInventory::new(3);
            inventory.ok(TerminalBackendKind::Tmux, "tm1", None, None);
            inventory.ok(TerminalBackendKind::Tui, "tui", None, None);
            inventory.ok_with_core_methods(
                TerminalBackendKind::Core,
                "core",
                None,
                None,
                Some(["terminal.get".to_owned(), "terminal.read".to_owned()].into()),
            );
            Value::Array(inventory.into_json(
                &terminals,
                &CoreEndpointConfig::Disabled,
                &TuiEndpointConfig::Disabled,
                TerminalReadAccess::LoopbackUnrestricted,
                Some("tm1"),
            ))
        };
        let unopted = summary(false);
        let unopted_tmux = unopted
            .as_array()
            .unwrap()
            .iter()
            .find(|provider| provider["kind"] == json!("tmux"))
            .unwrap();
        assert_eq!(unopted_tmux["write_opt_in"], json!(false));
        assert_eq!(unopted_tmux["capabilities"]["send"], json!("unavailable"));
        assert_eq!(unopted_tmux["capabilities"]["keys"], json!("unavailable"));

        assert_eq!(
            unopted_tmux["probe_reason"]["send"],
            "tmux_write_opt_in_required"
        );
        let opted_in = summary(true);
        let opted_in_tmux = opted_in
            .as_array()
            .unwrap()
            .iter()
            .find(|provider| provider["kind"] == json!("tmux"))
            .unwrap();
        assert_eq!(opted_in_tmux["write_opt_in"], json!(true));
        assert_eq!(opted_in_tmux["capabilities"]["send"], json!("supported"));
        assert_eq!(opted_in_tmux["capabilities"]["keys"], json!("supported"));
        {
            let _ro = crate::test_env::readonly(true);
            let readonly = summary(true);
            let providers = readonly.as_array().unwrap();
            for (kind, unsupported) in [
                ("herdr-core", "dispatch_agent"),
                ("tui", "label"),
                ("tmux", "rm"),
            ] {
                let row = providers.iter().find(|p| p["kind"] == json!(kind)).unwrap();
                assert_eq!(row["enabled"], json!(true), "{row}");
                assert_eq!(row["write_opt_in"], json!(true), "{row}");
                assert_eq!(row["capabilities"]["send"], json!("unavailable"), "{row}");
                assert_eq!(row["capabilities"]["read"], json!("supported"), "{row}");
                assert_eq!(
                    row["capabilities"][unsupported],
                    json!("unsupported"),
                    "{row}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn r15_par2_rex_keys_failure_path_dropped_response_unknown_no_next_frame_or_replay() {
        use std::sync::{Arc, Mutex};

        let _env_guard = crate::test_env::lock();
        let state = Arc::new(Mutex::new(B5MockRexState::new()));
        let server = b5_start_stateful_mock_rex(Arc::clone(&state)).await;
        let (root, admitted, state_dir, work_dir) = b5_setup_env(
            "par2-fail",
            "rex-work",
            &server.socket_path,
            crate::config::RuntimeBackend::Tui,
        );
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);

        let store = Arc::new(Mutex::new(
            crate::state_store::StateStore::open_in_dir(&state_dir, "state").unwrap(),
        ));
        let client = crate::herdr::HerdrClient::detached();
        let cache = crate::state_cache::EventCache::detached();
        let exec = crate::exec_sessions::ExecRegistry::new(root.join("exec")).unwrap();
        let prompt = crate::prompt::PromptRegistry::with_store_only(Arc::clone(&store));
        let skill = crate::skill::SkillService::default();
        let backend = crate::runtime_adapter::RuntimeBackendSelection {
            backend: crate::runtime_adapter::RuntimeBackend::Tui,
            source: "test",
            herdr_core_socket: None,
        };
        let ctx = mp3a_make_context(
            &admitted,
            &store,
            &client,
            &cache,
            &exec,
            &prompt,
            &skill,
            &backend,
            "dev_par2_fail",
        );

        let created = mp3a_herdr_call(
            &ctx,
            TERMINAL_RUN_METHOD,
            json!({
                "backend_instance": "rex-work",
                "argv": ["/bin/sh", "-c", "sleep 5"],
                "cwd": work_dir.to_string_lossy(),
            }),
            Some("par2-fail-run-1"),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        let terminal_ref = created["terminal_ref"].as_str().unwrap().to_owned();

        // 1. Pre-send refusals touch zero network frames: missing client_request_id,
        //    missing allow_submit/allow_interrupt, missing backend_instance, and
        //    remote/relay caller targeting Rex `terminal.keys`.
        let frames_before_pre_refusals = server.received.lock().unwrap().len();
        let missing_key = mp3a_herdr_call(
            &ctx,
            TERMINAL_KEYS_METHOD,
            json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
                "keys": ["a"],
            }),
            None,
        );
        assert_eq!(missing_key["code"], json!("invalid_params"));
        assert_eq!(missing_key["delivery_state"], json!("not_delivered"));

        let missing_submit = mp3a_herdr_call(
            &ctx,
            TERMINAL_KEYS_METHOD,
            json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
                "keys": ["enter"],
            }),
            Some("par2-no-submit"),
        );
        assert_eq!(
            missing_submit["code"],
            json!("submit_key_authorization_required")
        );

        let missing_interrupt = mp3a_herdr_call(
            &ctx,
            TERMINAL_KEYS_METHOD,
            json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
                "keys": ["ctrl+c"],
            }),
            Some("par2-no-int"),
        );
        assert_eq!(
            missing_interrupt["code"],
            json!("interrupt_key_authorization_required")
        );

        let missing_instance = mp3a_herdr_call(
            &ctx,
            TERMINAL_KEYS_METHOD,
            json!({
                "terminal_ref": terminal_ref,
                "keys": ["a"],
            }),
            Some("par2-no-inst"),
        );
        assert_eq!(missing_instance["code"], json!("invalid_params"));

        let relay_ctx = crate::mcp::RuntimeContext {
            caller_transport_is_relay: true,
            ..ctx
        };
        let relay_refused = mp3a_herdr_call(
            &relay_ctx,
            TERMINAL_KEYS_METHOD,
            json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
                "keys": ["a"],
            }),
            Some("par2-relay-keys"),
        );
        assert_eq!(relay_refused["code"], json!("local_loopback_required"));
        assert_eq!(
            server.received.lock().unwrap().len(),
            frames_before_pre_refusals
        );

        // 2. Dropped response on frame 0 -> `unknown`, stops before sending next frame,
        //    and same-key replay sends zero bytes with `delivery_unknown`.
        state.lock().unwrap().drop_on_key_frame = Some(0);
        let dropped = mp3a_herdr_call(
            &ctx,
            TERMINAL_KEYS_METHOD,
            json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
                "keys": ["a", "b"],
            }),
            Some("par2-keys-drop-1"),
        );
        assert_eq!(dropped["ok"], json!(false), "{dropped}");
        assert_eq!(dropped["delivery_state"], json!("unknown"), "{dropped}");
        assert_eq!(dropped["retryable"], json!(false), "{dropped}");
        assert_eq!(
            dropped["safe_retry_mode"],
            json!("inspect_before_retry"),
            "{dropped}"
        );
        assert_eq!(
            state.lock().unwrap().recorded_key_events.len(),
            1,
            "must stop immediately after dropped frame 0 without sending release or key 'b'"
        );

        let frames_before_replay = server.received.lock().unwrap().len();
        let drop_replay = mp3a_herdr_call(
            &ctx,
            TERMINAL_KEYS_METHOD,
            json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
                "keys": ["a", "b"],
            }),
            Some("par2-keys-drop-1"),
        );
        assert_eq!(server.received.lock().unwrap().len(), frames_before_replay);
        assert_eq!(drop_replay["ok"], json!(false), "{drop_replay}");
        assert_eq!(
            drop_replay["code"],
            json!("delivery_unknown"),
            "{drop_replay}"
        );
        assert_eq!(drop_replay["state"], json!("unknown"), "{drop_replay}");

        let drop_status = mp3a_herdr_call(
            &ctx,
            crate::progressive_skills::REQUEST_STATUS_METHOD,
            json!({ "client_request_id": "par2-keys-drop-1" }),
            None,
        );
        assert_eq!(drop_status["state"], json!("unknown"), "{drop_status}");
        assert_eq!(
            drop_status["delivery_state"],
            json!("delivery_unknown"),
            "{drop_status}"
        );

        // 3. Partial batch (frame 0 ACKed, frame 1 returns 404 not_found) -> `unknown`,
        //    never sends frame 2+, and same-key replay sends zero bytes.
        {
            let mut st = state.lock().unwrap();
            st.drop_on_key_frame = None;
            st.key_calls = 0;
            st.recorded_key_events.clear();
            st.not_found_on_key_frame = Some(1);
        }
        let partial = mp3a_herdr_call(
            &ctx,
            TERMINAL_KEYS_METHOD,
            json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
                "keys": ["a", "b"],
            }),
            Some("par2-keys-partial-1"),
        );
        assert_eq!(partial["ok"], json!(false), "{partial}");
        assert_eq!(partial["delivery_state"], json!("unknown"), "{partial}");
        assert_eq!(partial["retryable"], json!(false), "{partial}");
        assert_eq!(
            state.lock().unwrap().recorded_key_events.len(),
            2,
            "must stop after frame 1 error without sending key 'b' frames"
        );
        let frames_before_partial_replay = server.received.lock().unwrap().len();
        let partial_replay = mp3a_herdr_call(
            &ctx,
            TERMINAL_KEYS_METHOD,
            json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
                "keys": ["a", "b"],
            }),
            Some("par2-keys-partial-1"),
        );
        assert_eq!(
            server.received.lock().unwrap().len(),
            frames_before_partial_replay
        );
        assert_eq!(
            partial_replay["code"],
            json!("delivery_unknown"),
            "{partial_replay}"
        );

        drop(server);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn r15_par3_rex_kill_main_path_close_ack_accepted_observed_and_not_replayed() {
        use std::sync::{Arc, Mutex};

        let _env_guard = crate::test_env::lock();
        let state = Arc::new(Mutex::new(B5MockRexState::new()));
        let server = b5_start_stateful_mock_rex(Arc::clone(&state)).await;
        let (root, admitted, state_dir, work_dir) = b5_setup_env(
            "par3-kill-main",
            "rex-work",
            &server.socket_path,
            crate::config::RuntimeBackend::Tui,
        );
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        let store = Arc::new(Mutex::new(
            crate::state_store::StateStore::open_in_dir(&state_dir, "state").unwrap(),
        ));
        let client = crate::herdr::HerdrClient::detached();
        let cache = crate::state_cache::EventCache::detached();
        let exec = crate::exec_sessions::ExecRegistry::new(root.join("exec")).unwrap();
        let prompt = crate::prompt::PromptRegistry::with_store_only(Arc::clone(&store));
        let skill = crate::skill::SkillService::default();
        let backend = crate::runtime_adapter::RuntimeBackendSelection {
            backend: crate::runtime_adapter::RuntimeBackend::Tui,
            source: "test",
            herdr_core_socket: None,
        };
        let ctx = mp3a_make_context(
            &admitted,
            &store,
            &client,
            &cache,
            &exec,
            &prompt,
            &skill,
            &backend,
            "dev_par3_kill_main",
        );

        let created = mp3a_herdr_call(
            &ctx,
            TERMINAL_RUN_METHOD,
            json!({
                "backend_instance": "rex-work",
                "argv": ["/bin/sh", "-c", "sleep 5"],
                "cwd": work_dir.to_string_lossy(),
            }),
            Some("par3-kill-run-1"),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        let terminal_ref = created["terminal_ref"].as_str().unwrap().to_owned();

        let kill = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
            }),
            Some("par3-kill-1"),
        );
        assert_eq!(kill["ok"], json!(false), "{kill}");
        assert_eq!(kill["code"], json!("delivery_accepted"), "{kill}");
        assert_eq!(kill["delivery_state"], json!("accepted"), "{kill}");
        assert_eq!(kill["receipt_state"], json!("accepted"), "{kill}");
        assert_eq!(kill["retryable"], json!(false), "{kill}");
        assert_eq!(kill["close_ack"]["revision"], json!(7), "{kill}");
        assert_eq!(
            kill["post_close_observation"]["state"],
            json!("target_absent_siblings_unchanged"),
            "{kill}"
        );
        assert_eq!(
            kill["post_close_observation"]["target_present"],
            json!(false),
            "{kill}"
        );
        assert_eq!(
            kill["post_close_observation"]["siblings_unchanged"],
            json!(true),
            "{kill}"
        );
        assert_eq!(
            kill["post_close_observation"]["program_exit_proven"],
            json!(false),
            "{kill}"
        );
        assert_eq!(state.lock().unwrap().close_calls, 1);

        let frames_before_replay = server.received.lock().unwrap().len();
        let replay = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
            }),
            Some("par3-kill-1"),
        );
        assert_eq!(server.received.lock().unwrap().len(), frames_before_replay);
        assert_eq!(replay["delivery_state"], json!("accepted"), "{replay}");
        assert_eq!(replay["state"], json!("accepted"), "{replay}");
        assert_eq!(replay["deduplicated"], json!(true), "{replay}");

        let new_key = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
            }),
            Some("par3-kill-2"),
        );
        assert_eq!(server.received.lock().unwrap().len(), frames_before_replay);
        assert_eq!(new_key["code"], json!("kill_already_accepted"), "{new_key}");
        assert_eq!(
            new_key["delivery_state"],
            json!("not_delivered"),
            "{new_key}"
        );
        assert_eq!(state.lock().unwrap().close_calls, 1);

        let status = mp3a_herdr_call(
            &ctx,
            crate::progressive_skills::REQUEST_STATUS_METHOD,
            json!({ "client_request_id": "par3-kill-1" }),
            None,
        );
        assert_eq!(status["state"], json!("accepted"), "{status}");
        assert_eq!(status["delivery_state"], json!("accepted"), "{status}");

        let listed = mp3a_herdr_call(&ctx, TERMINAL_LIST_METHOD, json!({}), None);
        let rex_provider = listed["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["instance"] == json!("rex-work"))
            .unwrap();
        assert_eq!(rex_provider["capabilities"]["kill"], json!("supported"));
        assert_eq!(
            rex_provider["delivery_state_max"]["kill"],
            json!("accepted")
        );

        drop(server);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn r15_par3_rex_kill_failure_path_dropped_close_response_unknown_and_never_reclosed() {
        use std::sync::{Arc, Mutex};

        let _env_guard = crate::test_env::lock();
        let state = Arc::new(Mutex::new(B5MockRexState::new()));
        let server = b5_start_stateful_mock_rex(Arc::clone(&state)).await;
        let (root, admitted, state_dir, work_dir) = b5_setup_env(
            "par3-kill-fail",
            "rex-work",
            &server.socket_path,
            crate::config::RuntimeBackend::Tui,
        );
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        let store = Arc::new(Mutex::new(
            crate::state_store::StateStore::open_in_dir(&state_dir, "state").unwrap(),
        ));
        let client = crate::herdr::HerdrClient::detached();
        let cache = crate::state_cache::EventCache::detached();
        let exec = crate::exec_sessions::ExecRegistry::new(root.join("exec")).unwrap();
        let prompt = crate::prompt::PromptRegistry::with_store_only(Arc::clone(&store));
        let skill = crate::skill::SkillService::default();
        let backend = crate::runtime_adapter::RuntimeBackendSelection {
            backend: crate::runtime_adapter::RuntimeBackend::Tui,
            source: "test",
            herdr_core_socket: None,
        };
        let ctx = mp3a_make_context(
            &admitted,
            &store,
            &client,
            &cache,
            &exec,
            &prompt,
            &skill,
            &backend,
            "dev_par3_kill_fail",
        );

        let created = mp3a_herdr_call(
            &ctx,
            TERMINAL_RUN_METHOD,
            json!({
                "backend_instance": "rex-work",
                "argv": ["/bin/sh", "-c", "sleep 5"],
                "cwd": work_dir.to_string_lossy(),
            }),
            Some("par3-kill-fail-run-1"),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        let terminal_ref = created["terminal_ref"].as_str().unwrap().to_owned();

        state.lock().unwrap().drop_on_close = true;
        let dropped = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
            }),
            Some("par3-kill-drop-1"),
        );
        assert_eq!(dropped["ok"], json!(false), "{dropped}");
        assert_eq!(dropped["delivery_state"], json!("unknown"), "{dropped}");
        assert_eq!(dropped["retryable"], json!(false), "{dropped}");
        assert_eq!(state.lock().unwrap().close_calls, 1);

        let frames_before_replays = server.received.lock().unwrap().len();
        let same_key = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
            }),
            Some("par3-kill-drop-1"),
        );
        assert_eq!(server.received.lock().unwrap().len(), frames_before_replays);
        assert_eq!(same_key["code"], json!("delivery_unknown"), "{same_key}");
        assert_eq!(same_key["state"], json!("unknown"), "{same_key}");

        let new_key = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
            }),
            Some("par3-kill-drop-2"),
        );
        assert_eq!(server.received.lock().unwrap().len(), frames_before_replays);
        assert_eq!(new_key["code"], json!("kill_outcome_unknown"), "{new_key}");
        assert_eq!(new_key["delivery_state"], json!("unknown"), "{new_key}");
        assert_eq!(state.lock().unwrap().close_calls, 1);

        let status = mp3a_herdr_call(
            &ctx,
            crate::progressive_skills::REQUEST_STATUS_METHOD,
            json!({ "client_request_id": "par3-kill-drop-1" }),
            None,
        );
        assert_eq!(status["state"], json!("unknown"), "{status}");
        assert_eq!(
            status["delivery_state"],
            json!("delivery_unknown"),
            "{status}"
        );

        drop(server);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn r15_par3_core_rm_main_path_finished_record_removed_once() {
        use std::sync::{Arc, Mutex};
        let Some(hc_bin) = resolve_hc_binary_for_test() else {
            eprintln!("SKIPPED: hc binary not installed");
            return;
        };
        let _env_guard = crate::test_env::lock();
        let hc = Mp3aIsolatedHcEnv::launch_isolated_hc(hc_bin, "a");
        let work_dir = hc.root.join("work");
        let state_dir = hc.root.join("mcp-state");
        std::fs::create_dir_all(&work_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        let work_canon = std::fs::canonicalize(&work_dir).unwrap();
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_canon);
        let config_path = hc.root.join("config.json");
        let cfg = Config {
            runtime_herdr_core_socket: Some(hc.socket_path.to_string_lossy().into_owned()),
            ..Default::default()
        };
        std::fs::write(&config_path, cfg.render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );
        let state_store = Arc::new(Mutex::new(
            crate::state_store::StateStore::open_in_dir(&state_dir, "state").unwrap(),
        ));
        let client = crate::herdr::HerdrClient::detached();
        let cache = crate::state_cache::EventCache::detached();
        let exec = crate::exec_sessions::ExecRegistry::new(hc.root.join("exec")).unwrap();
        let prompt = crate::prompt::PromptRegistry::with_store_only(Arc::clone(&state_store));
        let skill = crate::skill::SkillService::default();
        let backend = crate::runtime_adapter::RuntimeBackendSelection {
            backend: crate::runtime_adapter::RuntimeBackend::Tui,
            source: "test",
            herdr_core_socket: Some(hc.socket_path.clone()),
        };
        let ctx = mp3a_make_context(
            &admitted,
            &state_store,
            &client,
            &cache,
            &exec,
            &prompt,
            &skill,
            &backend,
            "ws-par3-rm-main",
        );
        let run = mp3a_herdr_call(
            &ctx,
            TERMINAL_RUN_METHOD,
            json!({
                "backend_instance": "core",
                "argv": ["/bin/sh", "-c", "exit 0"],
                "cwd": work_canon.to_string_lossy(),
            }),
            Some("par3-rm-run-1"),
        );
        assert_eq!(run["ok"], json!(true), "{run}");
        let terminal_ref = run["terminal_ref"].as_str().unwrap().to_owned();
        let address = run["address"].as_str().unwrap().to_owned();
        let op_id = run["creation_receipt"]["op_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let get = mp3a_herdr_call(
                &ctx,
                crate::progressive_skills::CORE_TERMINALS_GET_METHOD,
                json!({ "terminal": address }),
                None,
            );
            if get["terminal"]["state"] == json!("finished") {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        let rm = mp3a_herdr_call(
            &ctx,
            TERMINAL_RM_METHOD,
            json!({ "terminal_ref": terminal_ref }),
            Some("par3-rm-1"),
        );
        assert_eq!(rm["ok"], json!(true), "{rm}");
        assert_eq!(rm["delivery_state"], json!("delivered"), "{rm}");
        assert_eq!(rm["removed"], json!(true), "{rm}");
        assert_eq!(rm["verification"]["state"], json!("not_found"), "{rm}");
        let gone = mp3a_herdr_call(
            &ctx,
            crate::progressive_skills::CORE_TERMINALS_GET_METHOD,
            json!({ "terminal": address }),
            None,
        );
        assert_eq!(gone["ok"], json!(false), "{gone}");
        assert_eq!(gone["code"], json!("herdr_core_not_found"), "{gone}");
        {
            let store = state_store.lock().unwrap();
            let row = store
                .operation_ledger(&format!("core_receipt:{op_id}"))
                .unwrap()
                .expect("receipt row");
            assert_eq!(row.phase.as_deref(), Some("rm_delivered"));
        }

        let same = mp3a_herdr_call(
            &ctx,
            TERMINAL_RM_METHOD,
            json!({ "terminal_ref": terminal_ref }),
            Some("par3-rm-1"),
        );
        assert_eq!(same["deduplicated"], json!(true), "{same}");
        let status = mp3a_herdr_call(
            &ctx,
            crate::progressive_skills::REQUEST_STATUS_METHOD,
            json!({ "client_request_id": "par3-rm-1" }),
            None,
        );
        assert_eq!(status["state"], json!("complete"), "{status}");
        let new_key = mp3a_herdr_call(
            &ctx,
            TERMINAL_RM_METHOD,
            json!({ "terminal_ref": terminal_ref }),
            Some("par3-rm-2"),
        );
        assert_eq!(new_key["ok"], json!(false), "{new_key}");
        assert_ne!(new_key["code"], json!("delivery_unknown"), "{new_key}");

        let listed = mp3a_herdr_call(&ctx, TERMINAL_LIST_METHOD, json!({}), None);
        let core_provider = listed["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["kind"] == json!("herdr-core"))
            .unwrap();
        assert_eq!(core_provider["capabilities"]["rm"], json!("supported"));
        assert_eq!(
            core_provider["delivery_state_max"]["rm"],
            json!("delivered")
        );
    }

    #[cfg(unix)]
    #[test]
    fn r15_par3_core_rm_failure_path_live_terminal_never_implicitly_killed() {
        use std::sync::{Arc, Mutex};
        let Some(hc_bin) = resolve_hc_binary_for_test() else {
            eprintln!("SKIPPED: hc binary not installed");
            return;
        };
        let _env_guard = crate::test_env::lock();
        let hc = Mp3aIsolatedHcEnv::launch_isolated_hc(hc_bin, "b");
        let work_dir = hc.root.join("work");
        let state_dir = hc.root.join("mcp-state");
        std::fs::create_dir_all(&work_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        let work_canon = std::fs::canonicalize(&work_dir).unwrap();
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_canon);
        let config_path = hc.root.join("config.json");
        let cfg = Config {
            runtime_herdr_core_socket: Some(hc.socket_path.to_string_lossy().into_owned()),
            ..Default::default()
        };
        std::fs::write(&config_path, cfg.render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );
        let state_store = Arc::new(Mutex::new(
            crate::state_store::StateStore::open_in_dir(&state_dir, "state").unwrap(),
        ));
        let client = crate::herdr::HerdrClient::detached();
        let cache = crate::state_cache::EventCache::detached();
        let exec = crate::exec_sessions::ExecRegistry::new(hc.root.join("exec")).unwrap();
        let prompt = crate::prompt::PromptRegistry::with_store_only(Arc::clone(&state_store));
        let skill = crate::skill::SkillService::default();
        let backend = crate::runtime_adapter::RuntimeBackendSelection {
            backend: crate::runtime_adapter::RuntimeBackend::Tui,
            source: "test",
            herdr_core_socket: Some(hc.socket_path.clone()),
        };
        let ctx = mp3a_make_context(
            &admitted,
            &state_store,
            &client,
            &cache,
            &exec,
            &prompt,
            &skill,
            &backend,
            "ws-par3-rm-fail",
        );
        let run = mp3a_herdr_call(
            &ctx,
            TERMINAL_RUN_METHOD,
            json!({
                "backend_instance": "core",
                "argv": ["/bin/sh", "-c", "sleep 20"],
                "cwd": work_canon.to_string_lossy(),
            }),
            Some("par3-rm-live-run-1"),
        );
        assert_eq!(run["ok"], json!(true), "{run}");
        let terminal_ref = run["terminal_ref"].as_str().unwrap().to_owned();
        let address = run["address"].as_str().unwrap().to_owned();
        let rm = mp3a_herdr_call(
            &ctx,
            TERMINAL_RM_METHOD,
            json!({ "terminal_ref": terminal_ref }),
            Some("par3-rm-live-1"),
        );
        assert_eq!(rm["ok"], json!(false), "{rm}");
        assert_eq!(rm["code"], json!("terminal_not_finished"), "{rm}");
        assert_eq!(rm["delivery_state"], json!("not_delivered"), "{rm}");
        let get = mp3a_herdr_call(
            &ctx,
            crate::progressive_skills::CORE_TERMINALS_GET_METHOD,
            json!({ "terminal": address }),
            None,
        );
        assert_eq!(get["ok"], json!(true), "{get}");
        assert_eq!(get["terminal"]["state"], json!("live"), "{get}");
        let kill = mp3a_herdr_call(
            &ctx,
            TERMINAL_KILL_METHOD,
            json!({ "terminal_ref": terminal_ref }),
            Some("par3-rm-live-cleanup-1"),
        );
        assert_eq!(kill["ok"], json!(true), "{kill}");
    }
    // -----------------------------------------------------------------------
    // R15-Parity slice-6 completion: wait/events/label for Core, TUI, tmux, Rex
    // -----------------------------------------------------------------------

    /// Core: `terminal.run` a real owned terminal on an isolated `hc` server,
    /// then exercise wait (text match), events (baseline -> output_changed ->
    /// label_changed), label projection (get/list), and the key failure path
    /// (`creation_receipt_missing` for a terminal with no runtime receipt).
    #[cfg(unix)]
    #[test]
    fn parity6b_core_wait_events_label_main_and_failure_path() {
        let Some(hc_bin) = resolve_hc_binary_for_test() else {
            eprintln!("SKIPPED: hc binary not installed");
            return;
        };
        let _env_guard = crate::test_env::lock();
        let hc = IsolatedHcServer::start(hc_bin, "p6bc");
        let (admitted, state_dir) = b4_admitted_for_hc(&hc);
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let work_dir = hc.state_dir.join("work");
        std::fs::create_dir_all(&work_dir).unwrap();
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        // Output is sleep-driven: the second marker appears after the events
        // baseline, so output_changed is observed without a write roundtrip.
        let script = "printf 'CORE_P6B_MARK\\n'; sleep 0.8; printf 'CORE_P6B_SECOND\\n'; cat";
        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "core",
                "argv": ["sh", "-c", script],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        assert_eq!(created["delivery_state"], json!("delivered"));
        let terminal_ref = created["terminal_ref"].as_str().unwrap().to_owned();

        // events baseline on the same object.
        let baseline = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EVENTS_METHOD,
            &json!({"terminal_ref": terminal_ref}),
        );
        assert_eq!(baseline["ok"], json!(true), "{baseline}");
        assert_eq!(baseline["backend_kind"], json!("herdr-core"), "{baseline}");
        assert_eq!(
            baseline["events"][0]["kind"],
            json!("baseline"),
            "{baseline}"
        );
        let cursor = baseline["next_cursor"].as_str().unwrap().to_owned();

        // wait matches output text without a truncated snapshot.
        let waited = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_WAIT_METHOD,
            &json!({"terminal_ref": terminal_ref, "text": "CORE_P6B_MARK", "timeout_ms": 3000}),
        );
        assert_eq!(waited["ok"], json!(true), "{waited}");
        assert_eq!(waited["wait"]["outcome"], json!("matched"), "{waited}");
        assert_eq!(waited["wait"]["text_matched"], json!(true), "{waited}");
        // The sleep-driven second print appears after the baseline: wait
        // observes it, and the cursor reports an output_changed event.
        let second_wait = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_WAIT_METHOD,
            &json!({"terminal_ref": terminal_ref, "text": "CORE_P6B_SECOND", "timeout_ms": 5000}),
        );
        assert_eq!(
            second_wait["wait"]["outcome"],
            json!("matched"),
            "{second_wait}"
        );

        // label is receipt-gated managed metadata: delivered, projected into
        // get and list, and produces a label_changed cursor event.
        let labeled = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_LABEL_METHOD,
            &json!({"terminal_ref": terminal_ref, "label": "core-p6b"}),
        );
        assert_eq!(labeled["ok"], json!(true), "{labeled}");
        assert_eq!(labeled["delivery_state"], json!("delivered"), "{labeled}");
        assert_eq!(labeled["label"], json!("core-p6b"), "{labeled}");
        let got = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_GET_METHOD,
            &json!({"terminal_ref": terminal_ref}),
        );
        assert_eq!(got["label"], json!("core-p6b"), "{got}");
        let listed = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_LIST_METHOD,
            &json!({"backend_instance": "core"}),
        );
        let row = listed["terminals"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["terminal_ref"] == json!(terminal_ref))
            .expect("created terminal in list");
        assert_eq!(row["label"], json!("core-p6b"), "{row}");

        let followed = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EVENTS_METHOD,
            &json!({"terminal_ref": terminal_ref, "cursor": cursor}),
        );
        assert_eq!(followed["ok"], json!(true), "{followed}");
        let kinds: Vec<&str> = followed["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["kind"].as_str())
            .collect();
        assert!(kinds.contains(&"output_changed"), "{followed}");
        assert!(kinds.contains(&"label_changed"), "{followed}");

        // Key failure path: a foreign terminal (created by hc itself, no
        // runtime creation receipt) refuses label without touching metadata.
        let foreign = hc.cmd(&["run", "--bg", "--json", "--", "sh", "-c", "sleep 30"]);
        assert!(foreign.status.success(), "hc run failed: {:?}", foreign);
        let foreign_json: Value = serde_json::from_slice(&foreign.stdout).expect("hc run json");
        let foreign_target = format!("core:{}", foreign_json["address"].as_str().unwrap());
        let foreign_label = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_LABEL_METHOD,
            &json!({"target": foreign_target, "label": "must-not-stick"}),
        );
        assert_eq!(foreign_label["ok"], json!(false), "{foreign_label}");
        assert_eq!(
            foreign_label["code"],
            json!("creation_receipt_missing"),
            "{foreign_label}"
        );
        assert_eq!(foreign_label["delivery_state"], json!("not_delivered"));
        let foreign_get = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_GET_METHOD,
            &json!({"target": foreign_target}),
        );
        assert_ne!(
            foreign_get["label"],
            json!("must-not-stick"),
            "{foreign_get}"
        );
    }

    /// TUI: polling observation over the fake TUI endpoint. wait matches text,
    /// events emit output_changed when the upstream read text mutates, and a
    /// cursor for a removed pane yields exactly one `removed` event.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parity6b_tui_wait_events_polling_and_removed() {
        use crate::hm::tests::fake_core::temp_socket_dir;
        use crate::hm::tests::fake_endpoints::{FakeTuiServer, FakeTuiState, sample_tui_pane};
        let _env_guard = crate::test_env::lock();
        let root = temp_socket_dir("p6bt");
        std::fs::create_dir_all(&root).unwrap();
        let tui_sock = root.join("tui.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&tui_sock);
        let state_dir = root.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let tui = FakeTuiServer::start(
            &tui_sock,
            FakeTuiState {
                panes: vec![sample_tui_pane("term_p6b")],
                read_text_by_pane: vec![("w1:p1".to_owned(), "TUI_P6B_FIRST\n".to_owned())],
            },
        );
        let tui_cfg = TuiEndpointConfig::Configured(tui_sock.clone());
        let target = "tui:w1:p1";
        let call = |method: &str, params: Value| {
            terminal_readonly_call_with_access_and_deadline(
                &TerminalsConfig::default(),
                &CoreEndpointConfig::Disabled,
                &tui_cfg,
                TerminalReadAccess::LoopbackUnrestricted,
                method,
                &params,
                Instant::now() + TERMINAL_OVERALL_DEADLINE,
            )
        };
        let baseline = call(TERMINAL_EVENTS_METHOD, json!({"target": target}));
        assert_eq!(baseline["ok"], json!(true), "{baseline}");
        assert_eq!(baseline["backend_kind"], json!("tui"), "{baseline}");
        assert_eq!(
            baseline["events"][0]["kind"],
            json!("baseline"),
            "{baseline}"
        );
        let cursor = baseline["next_cursor"].as_str().unwrap().to_owned();

        let waited = call(
            TERMINAL_WAIT_METHOD,
            json!({"target": target, "text": "TUI_P6B_FIRST", "timeout_ms": 2000}),
        );
        assert_eq!(waited["ok"], json!(true), "{waited}");
        assert_eq!(waited["wait"]["outcome"], json!("matched"), "{waited}");

        // TUI panes carry no process-exit state: `state=exited` can never
        // match, so the wait settles as a bounded checkpoint, not an error.
        let exit_wait = call(
            TERMINAL_WAIT_METHOD,
            json!({"target": target, "state": "exited", "timeout_ms": 120}),
        );
        assert_eq!(exit_wait["ok"], json!(true), "{exit_wait}");
        assert_eq!(
            exit_wait["wait"]["outcome"],
            json!("checkpoint"),
            "{exit_wait}"
        );

        // Mutating the upstream text produces an output_changed cursor event.
        {
            let mut st = tui.state.lock().unwrap();
            st.read_text_by_pane = vec![("w1:p1".to_owned(), "TUI_P6B_SECOND\n".to_owned())];
        }
        let followed = call(
            TERMINAL_EVENTS_METHOD,
            json!({"target": target, "cursor": cursor}),
        );
        assert_eq!(followed["ok"], json!(true), "{followed}");
        let kinds: Vec<&str> = followed["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["kind"].as_str())
            .collect();
        assert!(kinds.contains(&"output_changed"), "{followed}");

        // Removing the pane upstream yields exactly one removed event, then
        // repeat polls never fabricate a second one.
        {
            let mut st = tui.state.lock().unwrap();
            st.panes = vec![];
            st.read_text_by_pane = vec![];
        }
        let cursor2 = followed["next_cursor"].as_str().unwrap().to_owned();
        let removed = call(
            TERMINAL_EVENTS_METHOD,
            json!({"target": target, "cursor": cursor2}),
        );
        assert_eq!(removed["ok"], json!(true), "{removed}");
        assert_eq!(removed["events"][0]["kind"], json!("removed"), "{removed}");
        let cursor3 = removed["next_cursor"].as_str().unwrap().to_owned();
        let repeat = call(
            TERMINAL_EVENTS_METHOD,
            json!({"target": target, "cursor": cursor3}),
        );
        assert_eq!(repeat["ok"], json!(true), "{repeat}");
        assert!(
            !repeat["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["kind"] == json!("removed")),
            "repeat poll must not fabricate a second removal: {repeat}"
        );
    }

    /// tmux: on an isolated `-S` server, wait/events/label over a
    /// runtime-created managed pane, plus the key failure path (foreign user
    /// pane refuses label with `creation_receipt_missing`).
    #[cfg(unix)]
    #[test]
    fn parity6b_tmux_wait_events_label_main_and_failure_path() {
        let Some(tmux_bin) = b7_tmux_binary_or_skip() else {
            return;
        };
        let _env_guard = crate::test_env::lock();
        let (root, state_dir, work_dir) = b7_setup_dir("p6bx");
        let sock_path = root.join("p6b.sock");
        let sock = B7TmuxSocketFixture::new(&tmux_bin, sock_path.clone());
        sock.start_user_pane("userp6b");
        let admitted = b7_write_config(&root, &[("p6b", &sock_path)]);
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);

        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "p6b",
                "argv": ["/bin/sh", "-c", "exec cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        let terminal_ref = created["terminal_ref"].as_str().unwrap().to_owned();

        let baseline = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EVENTS_METHOD,
            &json!({"terminal_ref": terminal_ref}),
        );
        assert_eq!(baseline["ok"], json!(true), "{baseline}");
        assert_eq!(baseline["backend_kind"], json!("tmux"), "{baseline}");
        assert_eq!(
            baseline["events"][0]["kind"],
            json!("baseline"),
            "{baseline}"
        );
        let cursor = baseline["next_cursor"].as_str().unwrap().to_owned();

        let literal = "TMUX_P6B_MARK";
        let sent = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({"terminal_ref": terminal_ref, "text": literal}),
        );
        assert_eq!(sent["ok"], json!(true), "{sent}");

        let waited = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_WAIT_METHOD,
            &json!({"terminal_ref": terminal_ref, "text": literal, "timeout_ms": 3000}),
        );
        assert_eq!(waited["ok"], json!(true), "{waited}");
        assert_eq!(waited["wait"]["outcome"], json!("matched"), "{waited}");

        let labeled = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_LABEL_METHOD,
            &json!({"terminal_ref": terminal_ref, "label": "tmux-p6b"}),
        );
        assert_eq!(labeled["ok"], json!(true), "{labeled}");
        assert_eq!(labeled["delivery_state"], json!("delivered"), "{labeled}");
        let got = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_GET_METHOD,
            &json!({"terminal_ref": terminal_ref}),
        );
        assert_eq!(got["label"], json!("tmux-p6b"), "{got}");
        let listed = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_LIST_METHOD,
            &json!({"backend_instance": "p6b"}),
        );
        let row = listed["terminals"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["terminal_ref"] == json!(terminal_ref))
            .expect("created pane in list");
        assert_eq!(row["label"], json!("tmux-p6b"), "{row}");

        let followed = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EVENTS_METHOD,
            &json!({"terminal_ref": terminal_ref, "cursor": cursor}),
        );
        assert_eq!(followed["ok"], json!(true), "{followed}");
        let kinds: Vec<&str> = followed["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["kind"].as_str())
            .collect();
        assert!(kinds.contains(&"output_changed"), "{followed}");
        assert!(kinds.contains(&"label_changed"), "{followed}");

        // Key failure path: the pre-existing user pane on the same server has
        // no creation receipt, so label is refused before any state write.
        let foreign_label = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_LABEL_METHOD,
            &json!({"backend_instance": "p6b", "target": "tmux:%0", "label": "must-not-stick"}),
        );
        assert_eq!(foreign_label["ok"], json!(false), "{foreign_label}");
        assert_eq!(
            foreign_label["code"],
            json!("creation_receipt_missing"),
            "{foreign_label}"
        );

        // Cleanup: kill the managed pane so no fixture processes linger.
        let killed = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KILL_METHOD,
            &json!({"terminal_ref": terminal_ref}),
        );
        assert_eq!(killed["ok"], json!(true), "{killed}");
        drop(sock);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Rex: over the stateful write-capable mock server, `terminal.run` creates
    /// a receipt-owned block; wait matches text written through the receipt
    /// path, events track output and label changes, and the foreign
    /// pre-existing block refuses label with `creation_receipt_missing`.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parity6b_rex_wait_events_label_main_and_failure_path() {
        let _env_guard = crate::test_env::lock();
        let state = std::sync::Arc::new(std::sync::Mutex::new(B5MockRexState::new()));
        let server = b5_start_stateful_mock_rex(std::sync::Arc::clone(&state)).await;
        let endpoint = server.endpoint();
        let (root, admitted, state_dir, work_dir) = b5_setup_env(
            "p6br",
            "rex-work",
            &endpoint.socket_path,
            crate::config::RuntimeBackend::Tui,
        );
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);

        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
                "label": "p6b-owned",
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        let terminal_ref = created["terminal_ref"].as_str().unwrap().to_owned();

        let baseline = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EVENTS_METHOD,
            &json!({"terminal_ref": terminal_ref}),
        );
        assert_eq!(baseline["ok"], json!(true), "{baseline}");
        assert_eq!(baseline["backend_kind"], json!("rex"), "{baseline}");
        assert_eq!(
            baseline["events"][0]["kind"],
            json!("baseline"),
            "{baseline}"
        );
        let cursor = baseline["next_cursor"].as_str().unwrap().to_owned();

        // Writing text through the receipt path makes the mock `format` method
        // return it, so wait observes it and events report output_changed.
        let sent = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_SEND_METHOD,
            &json!({"backend_instance": "rex-work", "terminal_ref": terminal_ref, "text": "REX_P6B_MARK\n"}),
        );
        assert_eq!(sent["ok"], json!(true), "{sent}");
        let waited = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_WAIT_METHOD,
            &json!({"backend_instance": "rex-work", "terminal_ref": terminal_ref, "text": "REX_P6B_MARK", "timeout_ms": 3000}),
        );
        assert_eq!(waited["ok"], json!(true), "{waited}");
        assert_eq!(waited["wait"]["outcome"], json!("matched"), "{waited}");

        let labeled = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_LABEL_METHOD,
            &json!({"backend_instance": "rex-work", "terminal_ref": terminal_ref, "label": "rex-p6b"}),
        );
        assert_eq!(labeled["ok"], json!(true), "{labeled}");
        assert_eq!(labeled["delivery_state"], json!("delivered"), "{labeled}");
        let got = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_GET_METHOD,
            &json!({"backend_instance": "rex-work", "terminal_ref": terminal_ref}),
        );
        assert_eq!(got["label"], json!("rex-p6b"), "{got}");

        let followed = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EVENTS_METHOD,
            &json!({"backend_instance": "rex-work", "terminal_ref": terminal_ref, "cursor": cursor}),
        );
        assert_eq!(followed["ok"], json!(true), "{followed}");
        let kinds: Vec<&str> = followed["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["kind"].as_str())
            .collect();
        assert!(kinds.contains(&"output_changed"), "{followed}");
        assert!(kinds.contains(&"label_changed"), "{followed}");

        // Key failure path: the pre-existing user block (no runtime creation
        // receipt) refuses label with zero state mutation.
        let user_canonical = format!(
            "rex:session:{}/block:{}",
            crate::rex_terminal::mock::SESSION_ID,
            crate::rex_terminal::mock::BLOCK_ID
        );
        let foreign_label = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_LABEL_METHOD,
            &json!({"backend_instance": "rex-work", "target": user_canonical, "label": "must-not-stick"}),
        );
        assert_eq!(foreign_label["ok"], json!(false), "{foreign_label}");
        assert_eq!(
            foreign_label["code"],
            json!("creation_receipt_missing"),
            "{foreign_label}"
        );

        drop(server);
        drop(root);
    }

    /// Cancellation plumbing is provider-independent in the wait loop: a
    /// pre-set cancellation token refuses before any backend contact for every
    /// provider route, and a mid-poll cancellation releases a Core wait within
    /// one poll interval instead of running the full timeout.
    #[cfg(unix)]
    #[test]
    fn parity6b_wait_cancellation_is_bounded_per_provider() {
        let _env_guard = crate::test_env::lock();
        let cancelled = AtomicBool::new(true);
        let mut terminals = TerminalsConfig::default();
        terminals
            .tmux
            .insert("tm1".to_owned(), "/tmp/nonexistent-tm.sock".to_owned());
        terminals
            .rex
            .insert("rx1".to_owned(), "/tmp/nonexistent-rx.sock".to_owned());
        let core_cfg = CoreEndpointConfig::Configured("/tmp/nonexistent-core.sock".into());
        let tui_cfg = TuiEndpointConfig::Configured("/tmp/nonexistent-tui.sock".into());
        for target in ["core:t1", "tui:w1:p1", "tmux:%0", "rex:session:s/block:b"] {
            let params = json!({"target": target, "text": "x", "timeout_ms": 2000});
            let before = Instant::now();
            let resp = terminal_readonly_call_with_access_and_options(
                &terminals,
                &core_cfg,
                &tui_cfg,
                TerminalReadAccess::LoopbackUnrestricted,
                TERMINAL_WAIT_METHOD,
                &params,
                Instant::now() + TERMINAL_OVERALL_DEADLINE,
                None,
                Some(&cancelled),
            );
            assert_eq!(resp["ok"], json!(false), "{target}: {resp}");
            assert_eq!(resp["code"], json!("request_cancelled"), "{target}: {resp}");
            assert!(
                before.elapsed() < Duration::from_millis(500),
                "pre-cancelled wait must not contact endpoints: {target}"
            );
        }

        // Mid-poll cancellation: a slow-to-match Core wait over the fake core
        // endpoint exits within one poll interval once the token flips,
        // instead of running the full 2000ms timeout.
        use crate::hm::tests::fake_core::{
            FakeCoreServer, FakeCoreState, full_readonly_methods, sample_t7_terminal,
            temp_socket_dir,
        };
        let root = temp_socket_dir("p6bcancel");
        std::fs::create_dir_all(&root).unwrap();
        let core_sock = root.join("core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&core_sock);
        let state_dir = root.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _core = FakeCoreServer::start(
            &core_sock,
            FakeCoreState {
                core_id: "0123456789abcdef0123456789abcdef".to_owned(),
                methods: full_readonly_methods(),
                terminals: vec![sample_t7_terminal(1_796_354_951_470)],
                hidden_finished: 0,
                screen_by_addr: vec![("t7".to_owned(), "nothing matching\n".to_owned())],
            },
        );
        let core_cfg = CoreEndpointConfig::Configured(core_sock);
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let flag_bg = std::sync::Arc::clone(&flag);
        let handle = std::thread::spawn(move || {
            terminal_readonly_call_with_access_and_options(
                &TerminalsConfig::default(),
                &core_cfg,
                &TuiEndpointConfig::Disabled,
                TerminalReadAccess::LoopbackUnrestricted,
                TERMINAL_WAIT_METHOD,
                &json!({"target": "core:t7", "text": "never-present", "timeout_ms": 2000}),
                Instant::now() + TERMINAL_OVERALL_DEADLINE,
                None,
                Some(flag_bg.as_ref()),
            )
        });
        std::thread::sleep(Duration::from_millis(120));
        flag.store(true, Ordering::SeqCst);
        let resp = handle.join().expect("wait thread joins promptly");
        assert_eq!(resp["code"], json!("request_cancelled"), "{resp}");
    }

    #[cfg(unix)]
    #[test]
    fn tmux_human_selector_cursor_tracks_the_same_object() {
        // A human selector such as `tmux:human:0.0` is accepted for read/
        // events baselines, so the follow-up call with the identical selector
        // and the cursor from that baseline must bind to the same object;
        // the provider-resolved canonical pane id is the object identity, not
        // the selector text.
        let Some(tmux_bin) = b7_tmux_binary_or_skip() else {
            return;
        };
        let _env_guard = crate::test_env::lock();
        let (root, state_dir, work_dir) = b7_setup_dir("hselcur");
        let sock_path = root.join("hselcur.sock");
        let sock = B7TmuxSocketFixture::new(&tmux_bin, sock_path.clone());
        // A second keeper session must outlive `human`: tmux servers exit when
        // their last session dies, so deleting the only session would surface
        // as an endpoint outage (observation gap) instead of positive absence.
        sock.start_user_pane("holder");
        sock.start_user_pane("human");
        let admitted = b7_write_config(&root, &[("hselcur", &sock_path)]);
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        let target = "tmux:human:0.0";
        let baseline = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EVENTS_METHOD,
            &json!({"backend_instance": "hselcur", "target": target}),
        );
        assert_eq!(baseline["ok"], json!(true), "{baseline}");
        let cursor = baseline["next_cursor"].as_str().unwrap().to_owned();
        let followed = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EVENTS_METHOD,
            &json!({"backend_instance": "hselcur", "target": target, "cursor": cursor}),
        );
        assert_eq!(
            followed["ok"],
            json!(true),
            "human selector follow-up must not be a false stale_cursor: {followed}"
        );

        // Canonical identity table: the same canonical object continues, a
        // different canonical object fails closed before any observation.
        let prior = terminal_decode_cursor(TERMINAL_EVENTS_METHOD, &cursor).unwrap();
        let pane_id = prior["object_id"].as_str().unwrap().to_owned();
        let canonical_target = format!("tmux:{pane_id}");
        let same_canonical = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EVENTS_METHOD,
            &json!({"backend_instance": "hselcur", "target": canonical_target, "cursor": cursor}),
        );
        assert_eq!(
            same_canonical["ok"],
            json!(true),
            "canonical target + its own cursor must continue: {same_canonical}"
        );
        let wrong_canonical = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EVENTS_METHOD,
            &json!({"backend_instance": "hselcur", "target": "tmux:%999999", "cursor": cursor}),
        );
        assert_eq!(wrong_canonical["ok"], json!(false), "{wrong_canonical}");
        assert_eq!(
            wrong_canonical["code"],
            json!("stale_cursor"),
            "{wrong_canonical}"
        );

        // Positive absence on terminal_ref: after the pane is killed, events
        // must report exactly one removal — never a stale_target failure.
        let terminal_ref = baseline["terminal_ref"].as_str().unwrap().to_owned();
        sock.run_setup(&["kill-session", "-t", "human"]);
        let removed = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EVENTS_METHOD,
            &json!({"backend_instance": "hselcur", "terminal_ref": terminal_ref, "cursor": cursor}),
        );
        assert_eq!(removed["ok"], json!(true), "{removed}");
        assert_eq!(removed["observation_gap"], json!(false), "{removed}");
        assert_eq!(removed["events"][0]["kind"], json!("removed"), "{removed}");
        drop(sock);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rex_generation_mismatch_without_absence_proof_is_gap_not_removed() {
        // A generation-bound terminal_ref whose endpoint generation drifted
        // proves nothing about the object: while the provider still lists the
        // block, events must report an observation gap and keep the cursor,
        // never a confirmed removal.
        let _env_guard = crate::test_env::lock();
        let state = std::sync::Arc::new(std::sync::Mutex::new(B5MockRexState::new()));
        let server = b5_start_stateful_mock_rex(std::sync::Arc::clone(&state)).await;
        let endpoint = server.endpoint();
        let (root, admitted, state_dir, work_dir) = b5_setup_env(
            "rexgenmm",
            "rex-work",
            &endpoint.socket_path,
            crate::config::RuntimeBackend::Tui,
        );
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        let canonical = crate::rex_terminal::canonical_address(
            crate::rex_terminal::mock::SESSION_ID,
            crate::rex_terminal::mock::BLOCK_ID,
        );
        let baseline = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EVENTS_METHOD,
            &json!({"backend_instance": "rex-work", "target": canonical}),
        );
        assert_eq!(baseline["ok"], json!(true), "{baseline}");
        let terminal_ref = baseline["terminal_ref"].as_str().unwrap().to_owned();
        let cursor = baseline["next_cursor"].as_str().unwrap().to_owned();
        state.lock().unwrap().started_at = "2026-12-08T00:00:00Z".to_owned();
        let followed = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EVENTS_METHOD,
            &json!({"backend_instance": "rex-work", "terminal_ref": terminal_ref, "cursor": cursor}),
        );
        assert_eq!(followed["ok"], json!(true), "{followed}");
        assert_eq!(followed["observation_gap"], json!(true), "{followed}");
        assert_eq!(
            followed["next_cursor"].as_str().unwrap(),
            cursor,
            "the gap must keep the caller's cursor byte-identical: {followed}"
        );
        let has_removed = followed
            .get("events")
            .and_then(Value::as_array)
            .is_some_and(|events| events.iter().any(|event| event["kind"] == json!("removed")));
        assert!(
            !has_removed,
            "endpoint generation mismatch must not be reported as object removal while the block is still listed: {followed}"
        );
        drop(server);
        drop(root);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rex_canonical_target_cursor_continues_and_deletion_removes_exactly_once() {
        // Cursor binding on a canonical rex target: the same object keeps
        // tracking (the static extraction must produce the provider's full
        // `block:<id>` object id), and a terminal_ref followed into a real
        // deletion yields exactly one positive `removed` event — after the
        // removal marker is bound into the cursor, no further removal events.
        let _env_guard = crate::test_env::lock();
        let state = std::sync::Arc::new(std::sync::Mutex::new(B5MockRexState::new()));
        let server = b5_start_stateful_mock_rex(std::sync::Arc::clone(&state)).await;
        let endpoint = server.endpoint();
        let (root, admitted, state_dir, work_dir) = b5_setup_env(
            "rexcanoncur",
            "rex-work",
            &endpoint.socket_path,
            crate::config::RuntimeBackend::Tui,
        );
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        let canonical = crate::rex_terminal::canonical_address(
            crate::rex_terminal::mock::SESSION_ID,
            crate::rex_terminal::mock::BLOCK_ID,
        );
        let baseline = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EVENTS_METHOD,
            &json!({"backend_instance": "rex-work", "target": canonical}),
        );
        assert_eq!(baseline["ok"], json!(true), "{baseline}");
        let terminal_ref = baseline["terminal_ref"].as_str().unwrap().to_owned();
        let cursor = baseline["next_cursor"].as_str().unwrap().to_owned();

        // Same canonical target + own cursor: continuity, not stale_cursor.
        let continued = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EVENTS_METHOD,
            &json!({"backend_instance": "rex-work", "target": canonical, "cursor": cursor}),
        );
        assert_eq!(
            continued["ok"],
            json!(true),
            "canonical target + its own cursor must continue the same object: {continued}"
        );

        // A cursor on a different canonical object is stale before any observation.
        let other = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EVENTS_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "target": canonical.replace(
                    crate::rex_terminal::mock::BLOCK_ID,
                    "block:01b50000-0000-7000-8000-00000000ffff"
                ),
                "cursor": cursor,
            }),
        );
        assert_eq!(other["ok"], json!(false), "{other}");
        assert_eq!(other["code"], json!("stale_cursor"), "{other}");

        // Real deletion: the user block id rotates, so the ref's block is
        // positively absent within the unchanged endpoint generation.
        state.lock().unwrap().user_block_id =
            "block:01b50000-0000-7000-8000-00000000ffff".to_owned();
        let removed = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EVENTS_METHOD,
            &json!({"backend_instance": "rex-work", "terminal_ref": terminal_ref, "cursor": cursor}),
        );
        assert_eq!(removed["ok"], json!(true), "{removed}");
        assert_eq!(removed["observation_gap"], json!(false), "{removed}");
        assert_eq!(removed["events"][0]["kind"], json!("removed"), "{removed}");
        assert_eq!(removed["event_count"], json!(1), "{removed}");
        let removed_cursor = terminal_decode_cursor(
            TERMINAL_EVENTS_METHOD,
            removed["next_cursor"].as_str().unwrap(),
        )
        .unwrap();
        assert_eq!(removed_cursor["removed"], json!(true), "{removed}");

        // The removal is reported exactly once: the cursor carrying the
        // removal marker must not emit it again.
        let after = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EVENTS_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "terminal_ref": terminal_ref,
                "cursor": removed["next_cursor"].as_str().unwrap(),
            }),
        );
        assert_eq!(after["ok"], json!(true), "{after}");
        assert!(
            after["events"]
                .as_array()
                .unwrap()
                .iter()
                .all(|event| event["kind"] != json!("removed")),
            "removal must be reported exactly once: {after}"
        );
        drop(server);
        drop(root);
    }

    /// Cross-provider cursor-binding identity table: for every cheaply
    /// fixturable provider, a canonical target followed with its own cursor
    /// continues the same object, while a different canonical object is
    /// rejected as `stale_cursor` before any observation.
    #[cfg(unix)]
    #[test]
    fn cross_provider_canonical_cursor_identity_table() {
        use crate::hm::tests::fake_core::{
            FakeCoreServer, FakeCoreState, full_readonly_methods, sample_t7_terminal,
            temp_socket_dir,
        };
        use crate::hm::tests::fake_endpoints::{FakeTuiServer, FakeTuiState, sample_tui_pane};
        let _env_guard = crate::test_env::lock();
        let root = temp_socket_dir("xidtable");
        std::fs::create_dir_all(&root).unwrap();
        let core_sock = root.join("core.sock");
        let _core_guard = crate::test_env::TempUnixSocketGuard::file(&core_sock);
        let tui_sock = root.join("tui.sock");
        let _tui_guard = crate::test_env::TempUnixSocketGuard::file(&tui_sock);
        let state_dir = root.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _core = FakeCoreServer::start(
            &core_sock,
            FakeCoreState {
                core_id: "0123456789abcdef0123456789abcdef".to_owned(),
                methods: full_readonly_methods(),
                terminals: vec![sample_t7_terminal(1_796_354_951_470)],
                hidden_finished: 0,
                screen_by_addr: vec![("t7".to_owned(), "XID_CORE\n".to_owned())],
            },
        );
        let _tui = FakeTuiServer::start(
            &tui_sock,
            FakeTuiState {
                panes: vec![sample_tui_pane("term_xid")],
                read_text_by_pane: vec![("w1:p1".to_owned(), "XID_TUI\n".to_owned())],
            },
        );
        let core_cfg = CoreEndpointConfig::Configured(core_sock);
        let tui_cfg = TuiEndpointConfig::Configured(tui_sock);
        let call = |params: Value| {
            terminal_readonly_call_with_access_and_deadline(
                &TerminalsConfig::default(),
                &core_cfg,
                &tui_cfg,
                TerminalReadAccess::LoopbackUnrestricted,
                TERMINAL_EVENTS_METHOD,
                &params,
                Instant::now() + TERMINAL_OVERALL_DEADLINE,
            )
        };
        for (target, wrong_target) in [("core:t7", "core:t99"), ("tui:w1:p1", "tui:w1:p99")] {
            let baseline = call(json!({"target": target}));
            assert_eq!(baseline["ok"], json!(true), "{target}: {baseline}");
            let cursor = baseline["next_cursor"].as_str().unwrap().to_owned();
            let continued = call(json!({"target": target, "cursor": cursor}));
            assert_eq!(
                continued["ok"],
                json!(true),
                "{target}: canonical target + its own cursor must continue: {continued}"
            );
            let wrong = call(json!({"target": wrong_target, "cursor": cursor}));
            assert_eq!(wrong["ok"], json!(false), "{target}: {wrong}");
            assert_eq!(
                wrong["code"],
                json!("stale_cursor"),
                "{target}: a different canonical object must be stale_cursor: {wrong}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(all(unix, any(target_os = "linux", target_os = "macos")))]
    #[test]
    fn parity7_put_pty_main_and_failure_paths() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let _env_guard = crate::test_env::lock();
        let root = crate::hm::tests::fake_core::temp_socket_dir("p7putpty");
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        let src_dir = root.join("src");
        let ro_dir = root.join("ro_work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&ro_dir).unwrap();
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &root);

        let config_path = root.join("config.json");
        std::fs::write(&config_path, Config::default().render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );

        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "pty",
                "argv": ["/bin/sh", "-c", "sleep 30"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        let pty_ref = created["terminal_ref"].as_str().unwrap().to_owned();

        // Main path 1: source_path
        let src_file = src_dir.join("payload.txt");
        let payload_bytes = b"PAR7_PTY_BYTES\n";
        std::fs::write(&src_file, payload_bytes).unwrap();
        let put1 = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_PUT_METHOD,
            &json!({
                "terminal_ref": pty_ref,
                "source_path": src_file.to_string_lossy(),
            }),
        );
        assert_eq!(put1["ok"], json!(true), "{put1}");
        assert_eq!(put1["delivery_state"], json!("delivered"), "{put1}");
        assert_eq!(put1["bytes"], json!(payload_bytes.len()), "{put1}");
        let dest1 = std::path::PathBuf::from(put1["path"].as_str().unwrap());
        assert_eq!(std::fs::read(&dest1).unwrap(), payload_bytes);

        // Failure 1: no-overwrite on existing destination
        let overwrite = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_PUT_METHOD,
            &json!({
                "terminal_ref": pty_ref,
                "content_base64": "T1ZFUldSSVRF",
                "name": "payload.txt",
            }),
        );
        assert_eq!(overwrite["ok"], json!(false), "{overwrite}");
        assert_eq!(overwrite["code"], json!("path_exists"), "{overwrite}");
        assert_eq!(overwrite["delivery_state"], json!("not_delivered"));
        assert_eq!(std::fs::read(&dest1).unwrap(), payload_bytes);

        // Failure 2: symlink source refused
        let link_src = src_dir.join("link.txt");
        symlink(&src_file, &link_src).unwrap();
        let sym_put = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_PUT_METHOD,
            &json!({
                "terminal_ref": pty_ref,
                "source_path": link_src.to_string_lossy(),
            }),
        );
        assert_eq!(sym_put["ok"], json!(false), "{sym_put}");
        assert_eq!(sym_put["code"], json!("symlink_not_allowed"), "{sym_put}");
        assert_eq!(sym_put["delivery_state"], json!("not_delivered"));

        // Main path 2: content_base64 + explicit name
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"B64_OK");
        let put2 = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_PUT_METHOD,
            &json!({
                "terminal_ref": pty_ref,
                "content_base64": b64,
                "name": "inline.bin",
            }),
        );
        assert_eq!(put2["ok"], json!(true), "{put2}");
        assert_eq!(
            std::fs::read(put2["path"].as_str().unwrap()).unwrap(),
            b"B64_OK"
        );

        // Failure 3: symlink replacing inbox dir refused
        let ro_pty = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "pty",
                "argv": ["/bin/sh", "-c", "sleep 30"],
                "cwd": ro_dir.to_string_lossy(),
            }),
        );
        assert_eq!(ro_pty["ok"], json!(true), "{ro_pty}");
        let ro_ref = ro_pty["terminal_ref"].as_str().unwrap().to_owned();
        let escaped = root.join("escaped");
        std::fs::create_dir_all(&escaped).unwrap();
        let ro_inbox = ro_dir.join(".herdr-mcp-inbox");
        symlink(&escaped, &ro_inbox).unwrap();
        let sym_inbox = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_PUT_METHOD,
            &json!({
                "terminal_ref": ro_ref,
                "content_base64": b64,
                "name": "escape.txt",
            }),
        );
        assert_eq!(sym_inbox["ok"], json!(false), "{sym_inbox}");
        assert_eq!(
            sym_inbox["code"],
            json!("symlink_not_allowed"),
            "{sym_inbox}"
        );
        std::fs::remove_file(&ro_inbox).unwrap();

        // Failure 4: P1 permission insufficient -> explicit permission_denied
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let perm_err = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_PUT_METHOD,
            &json!({
                "terminal_ref": ro_ref,
                "content_base64": b64,
                "name": "blocked.txt",
            }),
        );
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(perm_err["ok"], json!(false), "{perm_err}");
        assert_eq!(perm_err["code"], json!("permission_denied"), "{perm_err}");
        assert_eq!(perm_err["delivery_state"], json!("not_delivered"));

        for r in [pty_ref, ro_ref] {
            let _ = terminal_namespace_call(
                Some(&admitted),
                TERMINAL_KILL_METHOD,
                &json!({"terminal_ref": r}),
            );
            let _ = terminal_namespace_call(
                Some(&admitted),
                TERMINAL_RM_METHOD,
                &json!({"terminal_ref": r}),
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn parity7_put_core_main_and_failure_paths() {
        use crate::hm::tests::fake_core::{
            FakeCoreServer, FakeCoreState, sample_t7_terminal, temp_socket_dir,
        };
        let _env_guard = crate::test_env::lock();
        let root = temp_socket_dir("p7putcore");
        let core_sock = root.join("core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&core_sock);
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &root);
        let _sock_env = RestoreEnvVar::set("HC_SOCKET", &core_sock);

        let fake = FakeCoreServer::start(
            &core_sock,
            FakeCoreState {
                core_id: "0123456789abcdef0123456789abcdef".to_owned(),
                methods: vec![
                    "server.status".to_owned(),
                    "terminal.list".to_owned(),
                    "terminal.get".to_owned(),
                    "terminal.read".to_owned(),
                    "terminal.run".to_owned(),
                    "terminal.put".to_owned(),
                ],
                terminals: vec![sample_t7_terminal(1_796_354_951_470)],
                hidden_finished: 0,
                screen_by_addr: vec![],
            },
        );
        let config_path = root.join("config.json");
        let config = Config {
            runtime_backend: crate::config::RuntimeBackend::HerdrCore,
            ..Default::default()
        };
        std::fs::write(&config_path, config.render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );

        // Failure 1: unreceipted Core terminal -> creation_receipt_missing, zero terminal.put RPCs
        let unreceipted = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_PUT_METHOD,
            &json!({
                "backend_instance": "core",
                "target": "core:t7",
                "content_base64": "SEVMTE8=",
                "name": "a.txt",
            }),
        );
        assert_eq!(unreceipted["ok"], json!(false), "{unreceipted}");
        assert_eq!(
            unreceipted["code"],
            json!("creation_receipt_missing"),
            "{unreceipted}"
        );
        assert_eq!(fake.write.lock().unwrap().recorded_puts.len(), 0);

        // Create receipt-owned Core terminal
        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "core",
                "argv": ["/bin/sh", "-c", "sleep 10"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        let core_ref = created["terminal_ref"].as_str().unwrap().to_owned();

        // Main path: matching path + bytes -> delivered
        let src_file = work_dir.join("core_put.txt");
        std::fs::write(&src_file, b"CORE_PUT_OK").unwrap();
        let delivered = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_PUT_METHOD,
            &json!({
                "terminal_ref": core_ref,
                "source_path": src_file.to_string_lossy(),
            }),
        );
        assert_eq!(delivered["ok"], json!(true), "{delivered}");
        assert_eq!(
            delivered["delivery_state"],
            json!("delivered"),
            "{delivered}"
        );
        assert_eq!(delivered["bytes"], json!(11), "{delivered}");
        assert_eq!(fake.write.lock().unwrap().recorded_puts.len(), 1);

        // Failure 2: Core omits bytes -> settled honestly as accepted (ok=false)
        fake.write.lock().unwrap().put_omit_bytes = true;
        let accepted = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_PUT_METHOD,
            &json!({
                "terminal_ref": core_ref,
                "content_base64": "SEVMTE8=",
                "name": "omit.txt",
            }),
        );
        fake.write.lock().unwrap().put_omit_bytes = false;
        assert_eq!(accepted["ok"], json!(false), "{accepted}");
        assert_eq!(accepted["code"], json!("delivery_accepted"), "{accepted}");
        assert_eq!(accepted["delivery_state"], json!("accepted"), "{accepted}");

        // Failure 3: Core mismatches bytes -> settled honestly as unknown
        fake.write.lock().unwrap().put_wrong_bytes = Some(999);
        let mismatch = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_PUT_METHOD,
            &json!({
                "terminal_ref": core_ref,
                "content_base64": "SEVMTE8=",
                "name": "bad.txt",
            }),
        );
        fake.write.lock().unwrap().put_wrong_bytes = None;
        assert_eq!(mismatch["ok"], json!(false), "{mismatch}");
        assert_eq!(
            mismatch["code"],
            json!("put_receipt_mismatch"),
            "{mismatch}"
        );
        assert_eq!(mismatch["delivery_state"], json!("unknown"), "{mismatch}");

        drop(fake);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn parity7_put_tui_main_and_failure_paths() {
        use crate::hm::tests::fake_core::temp_socket_dir;
        use crate::hm::tests::fake_endpoints::{FakeTuiServer, FakeTuiState, sample_tui_pane};
        let _env_guard = crate::test_env::lock();
        let root = temp_socket_dir("p7puttui");
        let tui_sock = root.join("tui.sock");
        let staging_sock = root.join("tui.sock.next");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&tui_sock);
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &root);
        let _sock_env = RestoreEnvVar::set("HERDR_SOCKET_PATH", &tui_sock);

        let fake = FakeTuiServer::start(
            &tui_sock,
            FakeTuiState {
                panes: vec![sample_tui_pane("term_p7tui")],
                read_text_by_pane: vec![],
            },
        );
        let config_path = root.join("config.json");
        std::fs::write(&config_path, Config::default().render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );

        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "tui",
                "workspace_id": "w1",
                "argv": ["/bin/echo", "hi"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["delivery_state"], json!("accepted"), "{created}");
        let resolved = tui_terminal::resolve_single_pane(
            &tui_sock,
            &serde_json::from_value(json!({"target": "tui:w1:p1"})).unwrap(),
            Instant::now() + TERMINAL_OVERALL_DEADLINE,
        )
        .unwrap();
        let tui_ref = resolved.record.terminal_ref(&resolved.info);

        let src_file = work_dir.join("tui_put.txt");
        std::fs::write(&src_file, b"TUI_PUT_OK").unwrap();
        let put_ok = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_PUT_METHOD,
            &json!({
                "terminal_ref": tui_ref,
                "source_path": src_file.to_string_lossy(),
            }),
        );
        assert_eq!(put_ok["ok"], json!(true), "{put_ok}");
        assert_eq!(put_ok["delivery_state"], json!("delivered"), "{put_ok}");
        assert_eq!(
            std::fs::read(put_ok["path"].as_str().unwrap()).unwrap(),
            b"TUI_PUT_OK"
        );

        // Key failure path: replaced pane identity -> creation_receipt_missing, zero files staged
        drop(fake);
        let replacement = FakeTuiServer::start_replacing(
            &tui_sock,
            &staging_sock,
            FakeTuiState {
                panes: vec![sample_tui_pane("term_replaced")],
                read_text_by_pane: vec![],
            },
        );
        let refused = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_PUT_METHOD,
            &json!({
                "terminal_ref": tui_ref,
                "content_base64": "RkFJTA==",
                "name": "must_not_land.txt",
            }),
        );
        assert_eq!(refused["ok"], json!(false), "{refused}");
        assert_eq!(
            refused["code"],
            json!("creation_receipt_missing"),
            "{refused}"
        );
        assert_eq!(refused["delivery_state"], json!("not_delivered"));
        drop(replacement);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn parity7_put_tmux_main_and_failure_paths() {
        let Some(tmux_bin) = b7_tmux_binary_or_skip() else {
            return;
        };
        let _env_guard = crate::test_env::lock();
        let (root, state_dir, work_dir) = b7_setup_dir("p7puttm");
        let sock_path = root.join("p7put.sock");
        let sock = B7TmuxSocketFixture::new(&tmux_bin, sock_path.clone());
        sock.start_user_pane("userp7put");
        let admitted = b7_write_config(&root, &[("p7tm", &sock_path)]);
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);

        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "p7tm",
                "argv": ["/bin/sh", "-c", "sleep 30"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        let tm_ref = created["terminal_ref"].as_str().unwrap().to_owned();

        let src_file = work_dir.join("tm_put.txt");
        std::fs::write(&src_file, b"TMUX_PUT_OK").unwrap();
        let put_ok = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_PUT_METHOD,
            &json!({
                "terminal_ref": tm_ref,
                "source_path": src_file.to_string_lossy(),
            }),
        );
        assert_eq!(put_ok["ok"], json!(true), "{put_ok}");
        assert_eq!(put_ok["delivery_state"], json!("delivered"), "{put_ok}");
        assert_eq!(
            std::fs::read(put_ok["path"].as_str().unwrap()).unwrap(),
            b"TMUX_PUT_OK"
        );

        // Failure 1: foreign user pane %0 -> creation_receipt_missing
        let foreign = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_PUT_METHOD,
            &json!({
                "backend_instance": "p7tm",
                "target": "tmux:%0",
                "content_base64": "RkFJTA==",
                "name": "bad.txt",
            }),
        );
        assert_eq!(foreign["ok"], json!(false), "{foreign}");
        assert_eq!(
            foreign["code"],
            json!("creation_receipt_missing"),
            "{foreign}"
        );

        // Failure 2: unopted tmux endpoint -> write_opt_in_required
        let mut unopted_cfg = Config::default();
        unopted_cfg
            .terminals
            .tmux
            .insert("p7tm".to_owned(), sock_path.to_string_lossy().into_owned());
        let unopted_path = root.join("unopted.json");
        std::fs::write(&unopted_path, unopted_cfg.render()).unwrap();
        let unopted = AdmittedBackendConfig::from_parts(
            unopted_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );
        let refused = terminal_namespace_call(
            Some(&unopted),
            TERMINAL_PUT_METHOD,
            &json!({
                "terminal_ref": tm_ref,
                "content_base64": "RkFJTA==",
                "name": "bad2.txt",
            }),
        );
        assert_eq!(refused["ok"], json!(false), "{refused}");
        assert_eq!(refused["code"], json!("write_opt_in_required"), "{refused}");

        let _ = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KILL_METHOD,
            &json!({"terminal_ref": tm_ref}),
        );
        drop(sock);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parity7_put_rex_main_and_failure_paths() {
        let _env_guard = crate::test_env::lock();
        let state = std::sync::Arc::new(std::sync::Mutex::new(B5MockRexState::new()));
        let server = b5_start_stateful_mock_rex(std::sync::Arc::clone(&state)).await;
        let endpoint = server.endpoint();
        let (root, admitted, state_dir, work_dir) = b5_setup_env(
            "p7putrex",
            "rex-work",
            &endpoint.socket_path,
            crate::config::RuntimeBackend::Tui,
        );
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);

        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        let rex_ref = created["terminal_ref"].as_str().unwrap().to_owned();

        let src_file = work_dir.join("rex_put.txt");
        std::fs::write(&src_file, b"REX_PUT_OK").unwrap();
        let put_ok = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_PUT_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "terminal_ref": rex_ref,
                "source_path": src_file.to_string_lossy(),
            }),
        );
        assert_eq!(put_ok["ok"], json!(true), "{put_ok}");
        assert_eq!(put_ok["delivery_state"], json!("delivered"), "{put_ok}");
        assert_eq!(
            std::fs::read(put_ok["path"].as_str().unwrap()).unwrap(),
            b"REX_PUT_OK"
        );

        // Failure 1: foreign user block -> creation_receipt_missing
        let user_canonical = crate::rex_terminal::canonical_address(
            crate::rex_terminal::mock::SESSION_ID,
            crate::rex_terminal::mock::BLOCK_ID,
        );
        let foreign = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_PUT_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "target": user_canonical,
                "content_base64": "RkFJTA==",
                "name": "bad.txt",
            }),
        );
        assert_eq!(foreign["ok"], json!(false), "{foreign}");
        assert_eq!(
            foreign["code"],
            json!("creation_receipt_missing"),
            "{foreign}"
        );

        // Failure 2: missing explicit backend_instance -> invalid_params
        let missing_alias = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_PUT_METHOD,
            &json!({
                "terminal_ref": rex_ref,
                "content_base64": "RkFJTA==",
                "name": "bad2.txt",
            }),
        );
        assert_eq!(missing_alias["ok"], json!(false), "{missing_alias}");
        assert_eq!(
            missing_alias["code"],
            json!("invalid_params"),
            "{missing_alias}"
        );

        drop(server);
        drop(root);
    }

    #[cfg(unix)]
    fn load_managed_shell_record_for_test(
        state_dir: &std::path::Path,
        receipt_op_id: &str,
    ) -> crate::terminal_ops::ManagedShellRecord {
        let store = crate::state_store::StateStore::open_in_dir(state_dir, "state").unwrap();
        let row = store
            .operation_ledger(&crate::terminal_ops::managed_shell_ledger_id(receipt_op_id))
            .unwrap()
            .expect("managed shell ledger row");
        serde_json::from_str(row.result_json.as_deref().unwrap()).unwrap()
    }

    #[cfg(unix)]
    fn load_agent_binding_for_test(
        state_dir: &std::path::Path,
        receipt_op_id: &str,
    ) -> crate::terminal_ops::AgentBindingRecord {
        let store = crate::state_store::StateStore::open_in_dir(state_dir, "state").unwrap();
        let row = store
            .operation_ledger(&crate::terminal_ops::agent_binding_ledger_id(receipt_op_id))
            .unwrap()
            .expect("agent binding ledger row");
        serde_json::from_str(row.result_json.as_deref().unwrap()).unwrap()
    }

    /// Test harness that runs the REAL managed shell (`shell.sh`) as a child
    /// process with a piped stdin. Delivery evidence (`.started`) can then only
    /// come from the shell itself executing a forwarded launch line, matching
    /// the production trust model: a same-uid writer that is not the verified
    /// shell cannot satisfy the pid binding. Tests that need a genuine
    /// `delivered` grade must use this harness instead of writing proof files
    /// out of band.
    #[cfg(all(unix, any(target_os = "linux", target_os = "macos")))]
    struct RealManagedShellHarness {
        child: std::process::Child,
        jobs_dir: std::path::PathBuf,
        shell_token: String,
        forwarder_stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        forwarder_handle: Option<std::thread::JoinHandle<()>>,
    }

    #[cfg(all(unix, any(target_os = "linux", target_os = "macos")))]
    impl RealManagedShellHarness {
        fn start(shell_rec: &crate::terminal_ops::ManagedShellRecord) -> Self {
            let ctrl = std::path::PathBuf::from(&shell_rec.ctrl_dir);
            let script = ctrl.join("shell.sh");
            let child = std::process::Command::new("/bin/sh")
                .arg(&script)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn real managed shell");
            let harness = Self {
                child,
                jobs_dir: ctrl.join("jobs"),
                shell_token: shell_rec.shell_token.clone(),
                forwarder_stop: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                forwarder_handle: None,
            };
            // The real shell must reach its first ready state carrying its own
            // pid; anything else means the launcher never started.
            let state_file = ctrl.join("state");
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Ok(raw) = std::fs::read_to_string(&state_file) {
                    let trimmed = raw.trim().to_owned();
                    let expected_prefix = format!("ready:{}:", harness.shell_token);
                    let expected_suffix = format!(":{}", harness.child.id());
                    if trimmed.starts_with(&expected_prefix) && trimmed.ends_with(&expected_suffix)
                    {
                        break;
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "real managed shell never reached ready state with pid {}",
                    harness.child.id()
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            harness
        }

        /// Wait until the shell has provably completed job `token` and returned
        /// to `ready`: `.started` and `.exit` prove the job ran to completion,
        /// and checking `ready:<token>:...:<pid>` afterward guarantees the next
        /// loop iteration has rewritten `state` before a follow-up `exec`.
        fn wait_job_exit(&self, token: &str, timeout_ms: u64) {
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            let started = self.jobs_dir.join(format!("{token}.started"));
            let exit = self.jobs_dir.join(format!("{token}.exit"));
            while !started.exists() {
                assert!(
                    Instant::now() < deadline,
                    "real managed shell never started job {token}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            while !exit.exists() {
                assert!(
                    Instant::now() < deadline,
                    "real managed shell never finished job {token}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            let state_file = self.jobs_dir.parent().unwrap().join("state");
            let expected_prefix = format!("ready:{}:", self.shell_token);
            let expected_suffix = format!(":{}", self.child.id());
            loop {
                if let Ok(raw) = std::fs::read_to_string(&state_file) {
                    let trimmed = raw.trim();
                    if trimmed.starts_with(&expected_prefix) && trimmed.ends_with(&expected_suffix)
                    {
                        break;
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "real managed shell never returned to ready after job {token}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        /// Start forwarding staged `jobs/<token>.sh` files as launch lines into
        /// the real shell's stdin. Only call this after any assertions that
        /// rely on the shell NOT having started a job (the honest `accepted`
        /// grade when no start evidence exists yet).
        fn start_forwarder(&mut self) {
            if self.forwarder_handle.is_some() {
                return;
            }
            let Some(mut stdin) = self.child.stdin.take() else {
                panic!("forwarder requires the shell stdin pipe");
            };
            let jobs = self.jobs_dir.clone();
            let stop = std::sync::Arc::clone(&self.forwarder_stop);
            let handle = std::thread::spawn(move || {
                use std::io::Write as _;
                let mut forwarded = std::collections::BTreeSet::new();
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    if let Ok(entries) = std::fs::read_dir(&jobs) {
                        for entry in entries.flatten() {
                            let name = entry.file_name();
                            let name_text = name.to_string_lossy().into_owned();
                            let Some(tok) = name_text.strip_suffix(".sh").map(str::to_owned) else {
                                continue;
                            };
                            if forwarded.contains(&tok) {
                                continue;
                            }
                            let line = format!("HERDR_EXEC {tok} {}\n", entry.path().display());
                            if stdin.write_all(line.as_bytes()).is_err() {
                                return;
                            }
                            forwarded.insert(tok);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            self.forwarder_handle = Some(handle);
        }
    }

    #[cfg(all(unix, any(target_os = "linux", target_os = "macos")))]
    impl Drop for RealManagedShellHarness {
        fn drop(&mut self) {
            self.forwarder_stop
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = self.child.kill();
            let _ = self.child.wait();
            if let Some(handle) = self.forwarder_handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[cfg(unix)]
    fn wait_for_file_prefix_for_test(path: &std::path::Path, prefix: &str, timeout_ms: u64) {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(path)
                && text.trim().starts_with(prefix)
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!(
            "timed out waiting for '{}' to start with '{prefix}', current={:?}",
            path.display(),
            std::fs::read_to_string(path)
        );
    }

    #[cfg(all(unix, any(target_os = "linux", target_os = "macos")))]
    #[test]
    fn parity7_exec_pty_main_and_failure_paths() {
        let _env_guard = crate::test_env::lock();
        let root = crate::hm::tests::fake_core::temp_socket_dir("p7expty");
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &root);

        let config_path = root.join("config.json");
        std::fs::write(&config_path, Config::default().render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );

        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "pty",
                "managed_shell": true,
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        assert_eq!(created["managed_shell"], json!(true), "{created}");
        let pty_ref = created["terminal_ref"].as_str().unwrap().to_owned();
        let pty_id = created["pane_id"].as_str().unwrap().to_owned();
        let shell_rec =
            load_managed_shell_record_for_test(&state_dir, &format!("pty_receipt:{pty_id}"));
        let state_file = std::path::PathBuf::from(&shell_rec.ctrl_dir).join("state");
        wait_for_file_prefix_for_test(
            &state_file,
            &format!("ready:{}:1:", shell_rec.shell_token),
            3000,
        );

        // Main path 1: execute command in verified managed shell
        let exec1 = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "terminal_ref": pty_ref,
                "argv": ["/bin/echo", "PTY_EXEC_OK"],
                "confirm_timeout_ms": 3000,
            }),
        );
        assert_eq!(exec1["ok"], json!(false), "{exec1}");
        assert_eq!(exec1["code"], json!("delivery_accepted"), "{exec1}");
        assert_eq!(exec1["delivery_state"], json!("accepted"), "{exec1}");
        assert_eq!(exec1["exec_state"], json!("unconfirmed"), "{exec1}");
        wait_for_file_prefix_for_test(
            &state_file,
            &format!("ready:{}:2:", shell_rec.shell_token),
            4000,
        );
        let exit1 = std::fs::read_to_string(
            std::path::PathBuf::from(&shell_rec.ctrl_dir)
                .join("jobs")
                .join(format!("{}.exit", exec1["exec_token"].as_str().unwrap())),
        )
        .unwrap();
        assert_eq!(exit1.trim(), "0");
        let stdout1 = std::fs::read_to_string(exec1["stdout_path"].as_str().unwrap()).unwrap();
        assert!(stdout1.contains("PTY_EXEC_OK"), "stdout={stdout1}");

        // Main path 2: second exec in the SAME verified shell after it returns ready
        let exec2 = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "terminal_ref": pty_ref,
                "argv": ["/bin/sh", "-c", "printf SAME_SHELL"],
                "confirm_timeout_ms": 3000,
            }),
        );
        assert_eq!(exec2["ok"], json!(false), "{exec2}");
        assert_eq!(exec2["delivery_state"], json!("accepted"), "{exec2}");
        wait_for_file_prefix_for_test(
            &state_file,
            &format!("ready:{}:3:", shell_rec.shell_token),
            4000,
        );
        let stdout2 = std::fs::read_to_string(exec2["stdout_path"].as_str().unwrap()).unwrap();
        assert_eq!(stdout2, "SAME_SHELL");

        // Failure 1: busy shell refuses new exec with zero input
        wait_for_file_prefix_for_test(
            &state_file,
            &format!("ready:{}:3:", shell_rec.shell_token),
            3000,
        );
        let sleep_exec = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "terminal_ref": pty_ref,
                "argv": ["/bin/sleep", "2"],
                "confirm_timeout_ms": 3000,
            }),
        );
        assert_eq!(sleep_exec["ok"], json!(false), "{sleep_exec}");
        wait_for_file_prefix_for_test(&state_file, "busy:", 2000);
        let busy = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "terminal_ref": pty_ref,
                "argv": ["/bin/echo", "MUST_NOT_RUN"],
            }),
        );
        assert_eq!(busy["ok"], json!(false), "{busy}");
        assert_eq!(busy["code"], json!("shell_busy"), "{busy}");
        assert_eq!(busy["delivery_state"], json!("not_delivered"), "{busy}");

        // Failure 2: unknown/missing state refuses exec
        let _ = std::fs::remove_file(&state_file);
        let unknown_state = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "terminal_ref": pty_ref,
                "argv": ["/bin/echo", "NO_STATE"],
            }),
        );
        assert_eq!(unknown_state["ok"], json!(false), "{unknown_state}");
        assert_eq!(
            unknown_state["code"],
            json!("shell_state_unknown"),
            "{unknown_state}"
        );

        // Failure 3: non-managed PTY refuses exec
        let plain_pty = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "pty",
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(plain_pty["ok"], json!(true), "{plain_pty}");
        let plain_ref = plain_pty["terminal_ref"].as_str().unwrap().to_owned();
        let non_managed = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "terminal_ref": plain_ref,
                "argv": ["/bin/echo", "NO"],
            }),
        );
        assert_eq!(non_managed["ok"], json!(false), "{non_managed}");
        assert_eq!(
            non_managed["code"],
            json!("shell_not_managed"),
            "{non_managed}"
        );

        for r in [pty_ref, plain_ref] {
            let _ = terminal_namespace_call(
                Some(&admitted),
                TERMINAL_KILL_METHOD,
                &json!({"terminal_ref": r}),
            );
            let _ = terminal_namespace_call(
                Some(&admitted),
                TERMINAL_RM_METHOD,
                &json!({"terminal_ref": r}),
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn parity7_exec_tmux_main_and_failure_paths() {
        let Some(tmux_bin) = b7_tmux_binary_or_skip() else {
            return;
        };
        let _env_guard = crate::test_env::lock();
        let (root, state_dir, work_dir) = b7_setup_dir("p7extm");
        let sock_path = root.join("p7ex.sock");
        let sock = B7TmuxSocketFixture::new(&tmux_bin, sock_path.clone());
        sock.start_user_pane("userp7ex");
        let admitted = b7_write_config(&root, &[("p7extm", &sock_path)]);
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);

        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "p7extm",
                "managed_shell": true,
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        let tm_ref = created["terminal_ref"].as_str().unwrap().to_owned();
        let op_id = created["op_id"].as_str().unwrap().to_owned();
        let shell_rec = load_managed_shell_record_for_test(&state_dir, &op_id);
        let state_file = std::path::PathBuf::from(&shell_rec.ctrl_dir).join("state");
        wait_for_file_prefix_for_test(
            &state_file,
            &format!("ready:{}:1:", shell_rec.shell_token),
            4000,
        );

        let exec_ok = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "terminal_ref": tm_ref,
                "argv": ["/bin/echo", "TMUX_EXEC_OK"],
                "confirm_timeout_ms": 4000,
            }),
        );
        assert_eq!(exec_ok["ok"], json!(false), "{exec_ok}");
        assert_eq!(exec_ok["code"], json!("delivery_accepted"), "{exec_ok}");
        assert_eq!(exec_ok["delivery_state"], json!("accepted"), "{exec_ok}");
        assert_eq!(exec_ok["exec_state"], json!("unconfirmed"), "{exec_ok}");

        // Failure 1: busy state refuses without sending keys
        wait_for_file_prefix_for_test(
            &state_file,
            &format!("ready:{}:2:", shell_rec.shell_token),
            4000,
        );
        let exit1 = std::fs::read_to_string(
            std::path::PathBuf::from(&shell_rec.ctrl_dir)
                .join("jobs")
                .join(format!("{}.exit", exec_ok["exec_token"].as_str().unwrap())),
        )
        .unwrap();
        assert_eq!(exit1.trim(), "0");
        let stdout = std::fs::read_to_string(exec_ok["stdout_path"].as_str().unwrap()).unwrap();
        assert!(stdout.contains("TMUX_EXEC_OK"), "stdout={stdout}");
        std::fs::write(&state_file, "busy:fake:999\n").unwrap();
        let busy = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "terminal_ref": tm_ref,
                "argv": ["/bin/echo", "NEVER"],
            }),
        );
        assert_eq!(busy["ok"], json!(false), "{busy}");
        assert_eq!(busy["code"], json!("shell_busy"), "{busy}");

        // Failure 2: foreign pane %0 refuses with creation_receipt_missing
        let foreign = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "backend_instance": "p7extm",
                "target": "tmux:%0",
                "argv": ["/bin/echo", "NEVER"],
            }),
        );
        assert_eq!(foreign["ok"], json!(false), "{foreign}");
        assert_eq!(
            foreign["code"],
            json!("creation_receipt_missing"),
            "{foreign}"
        );

        let _ = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KILL_METHOD,
            &json!({"terminal_ref": tm_ref}),
        );
        drop(sock);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn parity7_exec_core_main_and_failure_paths() {
        use crate::hm::tests::fake_core::{
            FakeCoreServer, FakeCoreState, sample_t7_terminal, temp_socket_dir,
        };
        let _env_guard = crate::test_env::lock();
        let root = temp_socket_dir("p7excore");
        let core_sock = root.join("core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&core_sock);
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &root);
        let _sock_env = RestoreEnvVar::set("HC_SOCKET", &core_sock);

        let fake = FakeCoreServer::start(
            &core_sock,
            FakeCoreState {
                core_id: "0123456789abcdef0123456789abcdef".to_owned(),
                methods: vec![
                    "server.status".to_owned(),
                    "terminal.list".to_owned(),
                    "terminal.get".to_owned(),
                    "terminal.read".to_owned(),
                    "terminal.run".to_owned(),
                    "terminal.send".to_owned(),
                ],
                terminals: vec![sample_t7_terminal(1_796_354_951_470)],
                hidden_finished: 0,
                screen_by_addr: vec![],
            },
        );
        let config_path = root.join("config.json");
        let config = Config {
            runtime_backend: crate::config::RuntimeBackend::HerdrCore,
            ..Default::default()
        };
        std::fs::write(&config_path, config.render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );

        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "core",
                "managed_shell": true,
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        let core_ref = created["terminal_ref"].as_str().unwrap().to_owned();
        let addr = created["address"].as_str().unwrap().to_owned();
        let op_id = created["op_id"].as_str().unwrap().to_owned();
        let shell_rec = load_managed_shell_record_for_test(&state_dir, &op_id);
        let mut harness = RealManagedShellHarness::start(&shell_rec);

        // Main path 1: RPC ACK without any start evidence -> settles honestly
        // as accepted. The forwarder is deliberately not running yet, so the
        // real shell cannot have executed the job inside the confirm window.
        let accepted = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "terminal_ref": core_ref,
                "argv": ["/bin/echo", "CORE_ACK_ONLY"],
                "confirm_timeout_ms": 40,
            }),
        );
        assert_eq!(accepted["ok"], json!(false), "{accepted}");
        assert_eq!(accepted["code"], json!("delivery_accepted"), "{accepted}");
        assert_eq!(accepted["delivery_state"], json!("accepted"), "{accepted}");
        assert_eq!(accepted["exec_state"], json!("unconfirmed"), "{accepted}");

        // Main path 2: even when the REAL managed shell executes the forwarded
        // launch line and writes .started itself with its own live pid, the
        // proof is same-UID forgeable, so the grade stays accepted.
        harness.start_forwarder();
        harness.wait_job_exit(accepted["exec_token"].as_str().unwrap(), 5000);
        let delivered = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "terminal_ref": core_ref,
                "argv": ["/bin/echo", "CORE_CONFIRMED"],
                "confirm_timeout_ms": 500,
            }),
        );
        assert_eq!(delivered["ok"], json!(false), "{delivered}");
        assert_eq!(
            delivered["delivery_state"],
            json!("accepted"),
            "{delivered}"
        );

        // Failure 1: Core status=working -> shell_busy with zero additional terminal.send RPCs
        let sends_before = fake.write.lock().unwrap().recorded_sends.len();
        {
            let mut st = fake.state.lock().unwrap();
            let term = st
                .terminals
                .iter_mut()
                .find(|t| t["address"] == json!(addr))
                .unwrap();
            term["status"] = json!({"state": "working"});
        }
        let busy = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "terminal_ref": core_ref,
                "argv": ["/bin/echo", "BUSY"],
            }),
        );
        assert_eq!(busy["ok"], json!(false), "{busy}");
        assert_eq!(busy["code"], json!("shell_busy"), "{busy}");
        assert_eq!(
            fake.write.lock().unwrap().recorded_sends.len(),
            sends_before
        );

        // Failure 2: Core reported=false -> shell_state_unknown with zero additional sends
        {
            let mut st = fake.state.lock().unwrap();
            let term = st
                .terminals
                .iter_mut()
                .find(|t| t["address"] == json!(addr))
                .unwrap();
            term["reported"] = json!(false);
            term["status"] = json!({"state": "idle"});
        }
        let unknown_st = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "terminal_ref": core_ref,
                "argv": ["/bin/echo", "UNREPORTED"],
            }),
        );
        assert_eq!(unknown_st["ok"], json!(false), "{unknown_st}");
        assert_eq!(
            unknown_st["code"],
            json!("shell_state_unknown"),
            "{unknown_st}"
        );
        assert_eq!(
            fake.write.lock().unwrap().recorded_sends.len(),
            sends_before
        );

        drop(fake);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn parity7_exec_tui_main_and_failure_paths() {
        use crate::hm::tests::fake_core::temp_socket_dir;
        use crate::hm::tests::fake_endpoints::{FakeTuiServer, FakeTuiState, sample_tui_pane};
        let _env_guard = crate::test_env::lock();
        let root = temp_socket_dir("p7extui");
        let tui_sock = root.join("tui.sock");
        let staging_sock = root.join("tui.sock.next");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&tui_sock);
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &root);
        let _sock_env = RestoreEnvVar::set("HERDR_SOCKET_PATH", &tui_sock);

        let fake = FakeTuiServer::start(
            &tui_sock,
            FakeTuiState {
                panes: vec![sample_tui_pane("term_p7extui")],
                read_text_by_pane: vec![],
            },
        );
        let config_path = root.join("config.json");
        std::fs::write(&config_path, Config::default().render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );

        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "tui",
                "workspace_id": "w1",
                "managed_shell": true,
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["delivery_state"], json!("accepted"), "{created}");
        let op_id = created["creation_receipt_op_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let resolved = tui_terminal::resolve_single_pane(
            &tui_sock,
            &serde_json::from_value(json!({"target": "tui:w1:p1"})).unwrap(),
            Instant::now() + TERMINAL_OVERALL_DEADLINE,
        )
        .unwrap();
        let tui_ref = resolved.record.terminal_ref(&resolved.info);

        let shell_rec = load_managed_shell_record_for_test(&state_dir, &op_id);
        let state_file = std::path::PathBuf::from(&shell_rec.ctrl_dir).join("state");
        let mut harness = RealManagedShellHarness::start(&shell_rec);

        // Main path 1: ACK without any start evidence -> accepted. The
        // forwarder is not running yet, so the real shell cannot start the job
        // inside the confirm window.
        let accepted = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "terminal_ref": tui_ref,
                "argv": ["/bin/echo", "TUI_ACK"],
                "confirm_timeout_ms": 40,
            }),
        );
        assert_eq!(accepted["ok"], json!(false), "{accepted}");
        assert_eq!(accepted["code"], json!("delivery_accepted"), "{accepted}");

        // Main path 2: even when the REAL managed shell writes .started itself,
        // the proof is same-UID forgeable, so the grade stays accepted.
        harness.start_forwarder();
        harness.wait_job_exit(accepted["exec_token"].as_str().unwrap(), 5000);
        let delivered = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "terminal_ref": tui_ref,
                "argv": ["/bin/echo", "TUI_OK"],
                "confirm_timeout_ms": 500,
            }),
        );
        assert_eq!(delivered["ok"], json!(false), "{delivered}");
        assert_eq!(
            delivered["delivery_state"],
            json!("accepted"),
            "{delivered}"
        );

        // Failure 1: busy state -> shell_busy with zero write RPCs. Wait for
        // the shell's final post-exit ready write first: the `.exit` file is
        // written one loop step before `ready`, so without this wait the shell
        // can still overwrite the injected busy line.
        wait_for_file_prefix_for_test(
            &state_file,
            &format!("ready:{}:3:", shell_rec.shell_token),
            4000,
        );
        let writes_before = fake.write_rpc_count();
        std::fs::write(&state_file, "busy:exec_x:999\n").unwrap();
        let busy = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "terminal_ref": tui_ref,
                "argv": ["/bin/echo", "NEVER"],
            }),
        );
        assert_eq!(busy["ok"], json!(false), "{busy}");
        assert_eq!(busy["code"], json!("shell_busy"), "{busy}");
        assert_eq!(fake.write_rpc_count(), writes_before);

        // Failure 2: replaced TUI pane -> creation_receipt_missing with zero RPCs
        drop(fake);
        let replacement = FakeTuiServer::start_replacing(
            &tui_sock,
            &staging_sock,
            FakeTuiState {
                panes: vec![sample_tui_pane("term_replaced")],
                read_text_by_pane: vec![],
            },
        );
        let replaced = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "terminal_ref": tui_ref,
                "argv": ["/bin/echo", "NEVER"],
            }),
        );
        assert_eq!(replaced["ok"], json!(false), "{replaced}");
        assert_eq!(
            replaced["code"],
            json!("creation_receipt_missing"),
            "{replaced}"
        );
        assert_eq!(replacement.write_rpc_count(), 0);
        drop(replacement);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parity7_exec_rex_main_and_failure_paths() {
        let _env_guard = crate::test_env::lock();
        let state = std::sync::Arc::new(std::sync::Mutex::new(B5MockRexState::new()));
        let server = b5_start_stateful_mock_rex(std::sync::Arc::clone(&state)).await;
        let endpoint = server.endpoint();
        let (root, admitted, state_dir, work_dir) = b5_setup_env(
            "p7exrex",
            "rex-work",
            &endpoint.socket_path,
            crate::config::RuntimeBackend::Tui,
        );
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);

        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "managed_shell": true,
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        let rex_ref = created["terminal_ref"].as_str().unwrap().to_owned();
        let op_id = created["op_id"].as_str().unwrap().to_owned();
        let shell_rec = load_managed_shell_record_for_test(&state_dir, &op_id);
        let state_file = std::path::PathBuf::from(&shell_rec.ctrl_dir).join("state");
        let mut harness = RealManagedShellHarness::start(&shell_rec);

        // Main path 1: ACK without any start evidence -> accepted. The
        // forwarder is not running yet, so the real shell cannot start the job
        // inside the confirm window.
        let accepted = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "terminal_ref": rex_ref,
                "argv": ["/bin/echo", "REX_ACK"],
                "confirm_timeout_ms": 40,
            }),
        );
        assert_eq!(accepted["ok"], json!(false), "{accepted}");
        assert_eq!(accepted["code"], json!("delivery_accepted"), "{accepted}");

        // Main path 2: even when the REAL managed shell writes .started itself,
        // the proof is same-UID forgeable, so the grade stays accepted.
        harness.start_forwarder();
        harness.wait_job_exit(accepted["exec_token"].as_str().unwrap(), 5000);
        let delivered = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "terminal_ref": rex_ref,
                "argv": ["/bin/echo", "REX_OK"],
                "confirm_timeout_ms": 500,
            }),
        );
        assert_eq!(delivered["ok"], json!(false), "{delivered}");
        assert_eq!(
            delivered["delivery_state"],
            json!("accepted"),
            "{delivered}"
        );

        // Failure 1: busy state -> shell_busy, zero write calls. Same post-exit
        // ready race as the TUI case: wait for the shell's final write first.
        wait_for_file_prefix_for_test(
            &state_file,
            &format!("ready:{}:3:", shell_rec.shell_token),
            4000,
        );
        let writes_before = state.lock().unwrap().write_calls;
        std::fs::write(&state_file, "busy:exec_x:999\n").unwrap();
        let busy = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "terminal_ref": rex_ref,
                "argv": ["/bin/echo", "NEVER"],
            }),
        );
        assert_eq!(busy["ok"], json!(false), "{busy}");
        assert_eq!(busy["code"], json!("shell_busy"), "{busy}");
        assert_eq!(state.lock().unwrap().write_calls, writes_before);

        // Failure 2: foreign block -> creation_receipt_missing
        let user_canonical = crate::rex_terminal::canonical_address(
            crate::rex_terminal::mock::SESSION_ID,
            crate::rex_terminal::mock::BLOCK_ID,
        );
        let foreign = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_EXEC_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "target": user_canonical,
                "argv": ["/bin/echo", "NEVER"],
            }),
        );
        assert_eq!(foreign["ok"], json!(false), "{foreign}");
        assert_eq!(
            foreign["code"],
            json!("creation_receipt_missing"),
            "{foreign}"
        );

        drop(server);
        drop(root);
    }

    #[cfg(all(unix, any(target_os = "linux", target_os = "macos")))]
    #[test]
    fn parity7_dispatch_agent_pty_main_and_failure_paths() {
        let _env_guard = crate::test_env::lock();
        let root = crate::hm::tests::fake_core::temp_socket_dir("p7dagpty");
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &root);

        let config_path = root.join("config.json");
        std::fs::write(&config_path, Config::default().render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );

        // Even a fully bound PTY (agent_kind accepted at run time) must refuse
        // dispatch: /bin/cat proves that the declared kind is a caller label,
        // and no OS fact binds the live process to a supported agent identity.
        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "pty",
                "agent_kind": "codex",
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        assert_eq!(created["agent_kind"], json!("codex"), "{created}");
        let pty_ref = created["terminal_ref"].as_str().unwrap().to_owned();
        let pty_id = created["pane_id"].as_str().unwrap().to_owned();
        let binding = load_agent_binding_for_test(&state_dir, &format!("pty_receipt:{pty_id}"));
        std::fs::write(
            &binding.state_file,
            format!("idle:{}:{}\n", binding.token, std::process::id()),
        )
        .unwrap();

        // Main path: refused before any write with agent_identity_unverifiable.
        let refused = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_DISPATCH_AGENT_METHOD,
            &json!({
                "terminal_ref": pty_ref,
                "prompt": "PTY_DISPATCH_PROMPT",
                "parent_session_ref": "parent_sess_pty_1",
            }),
        );
        assert_eq!(refused["ok"], json!(false), "{refused}");
        assert_eq!(
            refused["code"],
            json!("agent_identity_unverifiable"),
            "{refused}"
        );
        assert_eq!(
            refused["delivery_state"],
            json!("not_delivered"),
            "{refused}"
        );
        assert_eq!(refused["retryable"], json!(false), "{refused}");

        // The refusal is uniform: state file contents (idle or blocked) never
        // re-open the verb, because the state channel is forgeable by the child.
        std::fs::write(
            &binding.state_file,
            format!("blocked:{}:{}\n", binding.token, std::process::id()),
        )
        .unwrap();
        let still_refused = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_DISPATCH_AGENT_METHOD,
            &json!({
                "terminal_ref": pty_ref,
                "prompt": "NEVER_SEND_BLOCKED",
            }),
        );
        assert_eq!(
            still_refused["code"],
            json!("agent_identity_unverifiable"),
            "{still_refused}"
        );

        // Unsupported agent kinds are still refused at run time.
        let bad_kind = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "pty",
                "agent_kind": "unsupported_custom_bot",
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(bad_kind["ok"], json!(false), "{bad_kind}");
        assert_eq!(
            bad_kind["code"],
            json!("unsupported_agent_kind"),
            "{bad_kind}"
        );

        // PTY dispatch is unsupported in the provider capability projection.
        let listed = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_LIST_METHOD,
            &json!({"backend_instance": "pty"}),
        );
        let providers = listed["providers"].as_array().expect("providers array");
        let pty_row = providers
            .iter()
            .find(|p| p["instance"] == json!(crate::pty_terminal::ALIAS))
            .expect("pty row");
        assert_eq!(
            pty_row["capabilities"]["dispatch_agent"],
            json!("unsupported"),
            "{pty_row}"
        );

        let _ = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KILL_METHOD,
            &json!({"terminal_ref": pty_ref}),
        );
        let _ = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RM_METHOD,
            &json!({"terminal_ref": pty_ref}),
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn parity7_dispatch_agent_core_main_and_failure_paths() {
        use crate::hm::tests::fake_core::{
            FakeCoreServer, FakeCoreState, sample_t7_terminal, temp_socket_dir,
        };
        let _env_guard = crate::test_env::lock();
        let root = temp_socket_dir("p7dagcore");
        let core_sock = root.join("core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&core_sock);
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &root);
        let _sock_env = RestoreEnvVar::set("HC_SOCKET", &core_sock);

        let fake = FakeCoreServer::start(
            &core_sock,
            FakeCoreState {
                core_id: "0123456789abcdef0123456789abcdef".to_owned(),
                methods: vec![
                    "server.status".to_owned(),
                    "terminal.list".to_owned(),
                    "terminal.get".to_owned(),
                    "terminal.read".to_owned(),
                    "terminal.run".to_owned(),
                    "terminal.send".to_owned(),
                ],
                terminals: vec![sample_t7_terminal(1_796_354_951_470)],
                hidden_finished: 0,
                screen_by_addr: vec![],
            },
        );
        let config_path = root.join("config.json");
        let config = Config {
            runtime_backend: crate::config::RuntimeBackend::HerdrCore,
            ..Default::default()
        };
        std::fs::write(&config_path, config.render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );

        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "core",
                "agent_kind": "claude",
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        assert_eq!(created["agent_kind"], json!("claude"), "{created}");
        let core_ref = created["terminal_ref"].as_str().unwrap().to_owned();
        let addr = created["address"].as_str().unwrap().to_owned();

        // Main path: refused before any write. Core provides no authoritative
        // live agent identity, so `/bin/cat` declared `claude` must never receive
        // a dispatch prompt even when status reports idle.
        let sends_before = fake.write.lock().unwrap().recorded_sends.len();
        let refused = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_DISPATCH_AGENT_METHOD,
            &json!({
                "terminal_ref": core_ref,
                "prompt": "CORE_AGENT_TASK",
                "parent_session_ref": "parent_core_1",
            }),
        );
        assert_eq!(refused["ok"], json!(false), "{refused}");
        assert_eq!(
            refused["code"],
            json!("agent_identity_unverifiable"),
            "{refused}"
        );
        assert_eq!(
            refused["delivery_state"],
            json!("not_delivered"),
            "{refused}"
        );
        assert_eq!(refused["fallback_allowed"], json!(false), "{refused}");
        assert_eq!(fake.send_rpc_count(), 0);
        assert_eq!(
            fake.write.lock().unwrap().recorded_sends.len(),
            sends_before
        );

        // Failure 1: Core human-approval/blocked state also refuses before any write
        {
            let mut st = fake.state.lock().unwrap();
            let term = st
                .terminals
                .iter_mut()
                .find(|t| t["address"] == json!(addr))
                .unwrap();
            term["status"] = json!({"state": "waiting_approval"});
        }
        let blocked = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_DISPATCH_AGENT_METHOD,
            &json!({
                "terminal_ref": core_ref,
                "prompt": "NEVER_APPROVAL",
            }),
        );
        assert_eq!(blocked["ok"], json!(false), "{blocked}");
        assert_eq!(
            blocked["code"],
            json!("agent_identity_unverifiable"),
            "{blocked}"
        );
        assert_eq!(
            blocked["delivery_state"],
            json!("not_delivered"),
            "{blocked}"
        );
        assert_eq!(fake.send_rpc_count(), 0);
        assert_eq!(
            fake.write.lock().unwrap().recorded_sends.len(),
            sends_before
        );

        // Failure 2: Core foreign terminal t7 also refuses with zero writes
        let foreign = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_DISPATCH_AGENT_METHOD,
            &json!({
                "backend_instance": "core",
                "target": "core:t7",
                "prompt": "NEVER_FOREIGN",
            }),
        );
        assert_eq!(foreign["ok"], json!(false), "{foreign}");
        assert_eq!(
            foreign["code"],
            json!("agent_identity_unverifiable"),
            "{foreign}"
        );
        assert_eq!(
            foreign["delivery_state"],
            json!("not_delivered"),
            "{foreign}"
        );
        assert_eq!(fake.send_rpc_count(), 0);
        assert_eq!(
            fake.write.lock().unwrap().recorded_sends.len(),
            sends_before
        );

        // Core dispatch_agent is unsupported in provider capability projection.
        let listed = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_LIST_METHOD,
            &json!({"backend_instance": "core"}),
        );
        let providers = listed["providers"].as_array().expect("providers array");
        let core_row = providers
            .iter()
            .find(|p| p["kind"] == json!("herdr-core"))
            .expect("core row");
        assert_eq!(
            core_row["capabilities"]["dispatch_agent"],
            json!("unsupported"),
            "{core_row}"
        );

        {
            let _ro = crate::test_env::readonly(true);
            let ro_resp = terminal_namespace_call(
                Some(&admitted),
                TERMINAL_DISPATCH_AGENT_METHOD,
                &json!({"terminal_ref": core_ref, "prompt": "NEVER_READONLY"}),
            );
            assert_eq!(ro_resp["ok"], json!(false), "{ro_resp}");
            assert_eq!(ro_resp["code"], json!("readonly_mode"), "{ro_resp}");
            assert_eq!(
                ro_resp["delivery_state"],
                json!("not_delivered"),
                "{ro_resp}"
            );
            assert_eq!(fake.send_rpc_count(), 0);
        }

        drop(fake);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn parity7_dispatch_agent_tui_main_and_failure_paths() {
        use crate::hm::tests::fake_core::temp_socket_dir;
        use crate::hm::tests::fake_endpoints::{FakeTuiServer, FakeTuiState, sample_tui_pane};
        let _env_guard = crate::test_env::lock();
        let root = temp_socket_dir("p7dagtui");
        let tui_sock = root.join("tui.sock");
        let staging_sock = root.join("tui.sock.next");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&tui_sock);
        let _staging_guard = crate::test_env::TempUnixSocketGuard::file(&staging_sock);
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &root);
        let _sock_env = RestoreEnvVar::set("HERDR_SOCKET_PATH", &tui_sock);

        let mut pane = sample_tui_pane("term_tui_ag");
        pane["agent"] = json!({"kind": "codex", "name": "codex", "status": "idle"});
        let fake = FakeTuiServer::start(
            &tui_sock,
            FakeTuiState {
                panes: vec![pane],
                read_text_by_pane: vec![],
            },
        );
        let config_path = root.join("config.json");
        std::fs::write(&config_path, Config::default().render()).unwrap();
        let admitted = AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );

        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "tui",
                "workspace_id": "w1",
                "agent_kind": "codex",
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["delivery_state"], json!("accepted"), "{created}");
        assert_eq!(created["agent_kind"], json!("codex"), "{created}");
        let resolved = tui_terminal::resolve_single_pane(
            &tui_sock,
            &serde_json::from_value(json!({"target": "tui:w1:p1"})).unwrap(),
            Instant::now() + TERMINAL_OVERALL_DEADLINE,
        )
        .unwrap();
        let tui_ref = resolved.record.terminal_ref(&resolved.info);

        // Main path 1: correlated prompt receipt -> delivered + submitted, task_terminal_state null
        let delivered = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_DISPATCH_AGENT_METHOD,
            &json!({
                "terminal_ref": tui_ref,
                "prompt": "TUI_AGENT_TASK",
                "parent_session_ref": "parent_tui_1",
            }),
        );
        assert_eq!(delivered["ok"], json!(true), "{delivered}");
        assert_eq!(
            delivered["delivery_state"],
            json!("delivered"),
            "{delivered}"
        );
        assert_eq!(delivered["task_state"], json!("submitted"), "{delivered}");
        assert!(delivered["task_terminal_state"].is_null(), "{delivered}");
        assert_eq!(delivered["task_completed"], json!(false), "{delivered}");
        assert_eq!(
            delivered["prompt"]["prompt_id"],
            json!("fake_prompt_1"),
            "{delivered}"
        );

        // Main path 2: plain ACK without prompt receipt -> settles honestly as accepted
        {
            let mut st = fake.state.lock().unwrap();
            st.panes[0]["prompt_ack_only"] = json!(true);
        }
        let accepted = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_DISPATCH_AGENT_METHOD,
            &json!({
                "terminal_ref": tui_ref,
                "prompt": "TUI_ACK_ONLY",
            }),
        );
        assert_eq!(accepted["ok"], json!(false), "{accepted}");
        assert_eq!(accepted["code"], json!("delivery_accepted"), "{accepted}");
        assert_eq!(accepted["delivery_state"], json!("accepted"), "{accepted}");
        assert_eq!(accepted["task_state"], json!("accepted"), "{accepted}");
        assert!(accepted["task_terminal_state"].is_null(), "{accepted}");

        // Failure 0: live agent omits kind identity -> agent_state_unknown with
        // zero write RPCs (the creation-time binding must never fill in for a
        // live identity the backend cannot verify).
        let writes_before_missing = fake.write_rpc_count();
        {
            let mut st = fake.state.lock().unwrap();
            st.panes[0]["agent"] = json!({"name": "unknown-or-foreign", "status": "idle"});
        }
        let missing_kind = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_DISPATCH_AGENT_METHOD,
            &json!({
                "terminal_ref": tui_ref,
                "prompt": "NEVER_MISSING_KIND",
            }),
        );
        assert_eq!(missing_kind["ok"], json!(false), "{missing_kind}");
        assert_eq!(
            missing_kind["code"],
            json!("agent_state_unknown"),
            "{missing_kind}"
        );
        assert_eq!(
            missing_kind["delivery_state"],
            json!("not_delivered"),
            "{missing_kind}"
        );
        assert_eq!(fake.write_rpc_count(), writes_before_missing);
        {
            let mut st = fake.state.lock().unwrap();
            st.panes[0]["agent"] = json!({"kind": "codex", "name": "codex", "status": "idle"});
        }

        // Failure 1: human-approval / blocked state -> human_boundary_blocked with zero write RPCs
        let writes_before = fake.write_rpc_count();
        {
            let mut st = fake.state.lock().unwrap();
            st.panes[0]["agent"]["status"] = json!("blocked");
        }
        let blocked = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_DISPATCH_AGENT_METHOD,
            &json!({
                "terminal_ref": tui_ref,
                "prompt": "NEVER_BLOCKED",
            }),
        );
        assert_eq!(blocked["ok"], json!(false), "{blocked}");
        assert_eq!(
            blocked["code"],
            json!("human_boundary_blocked"),
            "{blocked}"
        );
        assert_eq!(fake.write_rpc_count(), writes_before);

        // Failure 2: replaced pane -> creation_receipt_missing with zero write RPCs
        drop(fake);
        let mut rep_pane = sample_tui_pane("term_tui_replaced");
        rep_pane["agent"] = json!({"kind": "codex", "name": "codex", "status": "idle"});
        let replacement = FakeTuiServer::start_replacing(
            &tui_sock,
            &staging_sock,
            FakeTuiState {
                panes: vec![rep_pane],
                read_text_by_pane: vec![],
            },
        );
        let replaced = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_DISPATCH_AGENT_METHOD,
            &json!({
                "terminal_ref": tui_ref,
                "prompt": "NEVER_REPLACED",
            }),
        );
        assert_eq!(replaced["ok"], json!(false), "{replaced}");
        assert_eq!(
            replaced["code"],
            json!("creation_receipt_missing"),
            "{replaced}"
        );
        assert_eq!(replacement.write_rpc_count(), 0);
        drop(replacement);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn parity7_dispatch_agent_tmux_main_and_failure_paths() {
        let Some(tmux_bin) = b7_tmux_binary_or_skip() else {
            return;
        };
        let _env_guard = crate::test_env::lock();
        let (root, state_dir, work_dir) = b7_setup_dir("p7dagtm");
        let sock_path = root.join("p7dag.sock");
        let sock = B7TmuxSocketFixture::new(&tmux_bin, sock_path.clone());
        sock.start_user_pane("userp7dag");
        let admitted = b7_write_config(&root, &[("p7dagtm", &sock_path)]);
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);

        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "p7dagtm",
                "agent_kind": "claude",
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        assert_eq!(created["agent_kind"], json!("claude"), "{created}");
        let tm_ref = created["terminal_ref"].as_str().unwrap().to_owned();
        let op_id = created["op_id"].as_str().unwrap().to_owned();
        let binding = load_agent_binding_for_test(&state_dir, &op_id);
        std::fs::write(
            &binding.state_file,
            format!("idle:{}:{}\n", binding.token, std::process::id()),
        )
        .unwrap();

        // Main path: refused before any tmux write. A tmux pane is arbitrary
        // caller-controlled code and the state file is forgeable by that same
        // process, so no verifiable supported-agent identity exists here.
        let refused = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_DISPATCH_AGENT_METHOD,
            &json!({
                "terminal_ref": tm_ref,
                "prompt": "TMUX_DISPATCH_PROMPT",
                "parent_session_ref": "parent_tmux_1",
            }),
        );
        assert_eq!(refused["ok"], json!(false), "{refused}");
        assert_eq!(
            refused["code"],
            json!("agent_identity_unverifiable"),
            "{refused}"
        );
        assert_eq!(
            refused["delivery_state"],
            json!("not_delivered"),
            "{refused}"
        );

        // Blocked or foreign selectors change nothing: the refusal happens
        // before target resolution, so zero tmux write commands can ever run.
        std::fs::write(
            &binding.state_file,
            format!(
                "waiting_approval:{}:{}\n",
                binding.token,
                std::process::id()
            ),
        )
        .unwrap();
        let still_refused = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_DISPATCH_AGENT_METHOD,
            &json!({
                "terminal_ref": tm_ref,
                "prompt": "NEVER_BLOCKED",
            }),
        );
        assert_eq!(
            still_refused["code"],
            json!("agent_identity_unverifiable"),
            "{still_refused}"
        );
        let foreign = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_DISPATCH_AGENT_METHOD,
            &json!({
                "backend_instance": "p7dagtm",
                "target": "tmux:%0",
                "prompt": "NEVER_FOREIGN",
            }),
        );
        assert_eq!(
            foreign["code"],
            json!("agent_identity_unverifiable"),
            "{foreign}"
        );

        let _ = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_KILL_METHOD,
            &json!({"terminal_ref": tm_ref}),
        );
        drop(sock);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parity7_dispatch_agent_rex_main_and_failure_paths() {
        let _env_guard = crate::test_env::lock();
        let state = std::sync::Arc::new(std::sync::Mutex::new(B5MockRexState::new()));
        let server = b5_start_stateful_mock_rex(std::sync::Arc::clone(&state)).await;
        let endpoint = server.endpoint();
        let (root, admitted, state_dir, work_dir) = b5_setup_env(
            "p7dagrex",
            "rex-work",
            &endpoint.socket_path,
            crate::config::RuntimeBackend::Tui,
        );
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);

        let created = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "agent_kind": "codex",
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        assert_eq!(created["agent_kind"], json!("codex"), "{created}");
        let rex_ref = created["terminal_ref"].as_str().unwrap().to_owned();
        let op_id = created["op_id"].as_str().unwrap().to_owned();
        let binding = load_agent_binding_for_test(&state_dir, &op_id);
        std::fs::write(
            &binding.state_file,
            format!("idle:{}:{}\n", binding.token, std::process::id()),
        )
        .unwrap();

        // Main path: refused before any write with zero block.method calls.
        let writes_before = state.lock().unwrap().write_calls;
        let refused = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_DISPATCH_AGENT_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "terminal_ref": rex_ref,
                "prompt": "REX_DISPATCH_PROMPT",
                "parent_session_ref": "parent_rex_1",
            }),
        );
        assert_eq!(refused["ok"], json!(false), "{refused}");
        assert_eq!(
            refused["code"],
            json!("agent_identity_unverifiable"),
            "{refused}"
        );
        assert_eq!(state.lock().unwrap().write_calls, writes_before);

        // State file contents and target shape never re-open the verb.
        std::fs::write(
            &binding.state_file,
            format!("blocked:{}:{}\n", binding.token, std::process::id()),
        )
        .unwrap();
        let still_refused = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_DISPATCH_AGENT_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "terminal_ref": rex_ref,
                "prompt": "NEVER_BLOCKED",
            }),
        );
        assert_eq!(
            still_refused["code"],
            json!("agent_identity_unverifiable"),
            "{still_refused}"
        );
        let user_canonical = crate::rex_terminal::canonical_address(
            crate::rex_terminal::mock::SESSION_ID,
            crate::rex_terminal::mock::BLOCK_ID,
        );
        let foreign = terminal_namespace_call(
            Some(&admitted),
            TERMINAL_DISPATCH_AGENT_METHOD,
            &json!({
                "backend_instance": "rex-work",
                "target": user_canonical,
                "prompt": "NEVER_FOREIGN",
            }),
        );
        assert_eq!(
            foreign["code"],
            json!("agent_identity_unverifiable"),
            "{foreign}"
        );
        assert_eq!(state.lock().unwrap().write_calls, writes_before);

        drop(server);
        drop(root);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parity7_reconcile_verb_set_inspect_methods_and_delivery_grades() {
        let fx = Mp1Providers::launch_mp1("p7rec").await;
        let _env = fx.inspect_env();
        fx.core
            .state
            .lock()
            .unwrap()
            .methods
            .push("terminal.put".to_owned());
        let terminals = fx.terminals();
        let (_, admitted) = mp2_config(
            &fx.root,
            crate::config::RuntimeBackend::HerdrCore,
            Some(&fx.root.join("core.sock")),
            &terminals,
        );

        // 1. project_terminal_providers_summary vs TERMINAL_VERB_DESCRIPTORS across all 5 providers.
        let summary = project_terminal_providers_summary(
            Some(&admitted),
            crate::config::RuntimeBackend::HerdrCore,
            None,
        );
        assert_eq!(fx.core.business_rpc_count(), 1);
        let listed = handle_list_with_builtins_and_resolver(
            &terminals,
            &fx.core_cfg,
            &fx.tui_cfg,
            TerminalReadAccess::LoopbackUnrestricted,
            &json!({}),
            Instant::now() + TERMINAL_OVERALL_DEADLINE,
            resolve_tmux_binary,
        );
        assert_eq!(fx.core.business_rpc_count(), 2);
        let rows = summary.as_array().expect("provider summary array");
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0]["capabilities"]["rm"], "unsupported");
        assert_eq!(rows[0]["probe_reason"]["rm"], "core_method_missing");
        assert_eq!(listed["partial_failures"], 0, "{listed}");
        assert_eq!(listed["providers"].as_array().unwrap().len(), rows.len());
        assert_eq!(listed["endpoints"].as_array().unwrap().len(), rows.len());
        for endpoint in listed["endpoints"].as_array().unwrap() {
            let provider = rows
                .iter()
                .find(|p| p["instance"] == endpoint["backend_instance"])
                .unwrap();
            for (verb, state) in endpoint["capabilities"].as_object().unwrap() {
                assert!(endpoint["probe_reason"][verb].is_string());
                if let Some(expected) = provider["capabilities"].get(verb) {
                    assert_eq!(state, expected);
                    assert_eq!(
                        endpoint["probe_reason"][verb],
                        provider["probe_reason"][verb]
                    );
                }
            }
        }
        for (row, provider) in rows.iter().zip(listed["providers"].as_array().unwrap()) {
            for key in [
                "kind",
                "instance",
                "capabilities",
                "probe_reason",
                "delivery_state_max",
            ] {
                assert_eq!(row[key], provider[key]);
            }
        }
        let find_kind = |kind: &str| {
            rows.iter()
                .find(|r| r["kind"] == json!(kind))
                .unwrap_or_else(|| panic!("missing provider '{kind}' in {summary}"))
        };
        for kind in ["herdr-core", "tui", "tmux", "rex", "pty"] {
            let row = find_kind(kind);
            assert_eq!(row["available"], true, "{row}");
            for verb in ["put", "exec"] {
                assert_eq!(
                    row["capabilities"][verb],
                    json!("supported"),
                    "{kind} capability mismatch for {verb}: {row}"
                );
            }
            let identity_backed = kind == "tui";
            assert_eq!(
                row["capabilities"]["dispatch_agent"],
                json!(if identity_backed {
                    "supported"
                } else {
                    "unsupported"
                }),
                "{kind} dispatch_agent capability mismatch: {row}"
            );
            assert_eq!(
                row["delivery_state_max"]["put"],
                json!("delivered"),
                "{row}"
            );
            assert_eq!(
                row["delivery_state_max"]["exec"],
                json!("accepted"),
                "{row}"
            );
            if identity_backed {
                assert_eq!(
                    row["delivery_state_max"]["dispatch_agent"],
                    json!("delivered"),
                    "{kind} dispatch_agent delivery_state_max mismatch: {row}"
                );
            } else {
                assert!(
                    row["delivery_state_max"].get("dispatch_agent").is_none(),
                    "{kind} unsupported dispatch_agent must carry no delivery grade: {row}"
                );
            }
        }

        // 2. progressive_skills::local_method_schemas projects put/exec/dispatch_agent + delivery_state_max.
        for (method, expected_core, expected_tui, expected_tmux, expected_rex, expected_pty) in [
            (
                TERMINAL_PUT_METHOD,
                "delivered",
                "delivered",
                "delivered",
                "delivered",
                "delivered",
            ),
            (
                TERMINAL_EXEC_METHOD,
                "accepted",
                "accepted",
                "accepted",
                "accepted",
                "accepted",
            ),
            (TERMINAL_DISPATCH_AGENT_METHOD, "", "delivered", "", "", ""),
        ] {
            let schemas = crate::progressive_skills::local_method_schemas(method);
            let schema = schemas
                .iter()
                .find(|s| s["method"] == json!(method))
                .unwrap_or_else(|| panic!("missing schema for {method}"));
            assert_eq!(schema["access"], json!("write"), "{schema}");
            assert_eq!(
                schema["delivery_state_max"]["tui"],
                json!(expected_tui),
                "{schema}"
            );
            for (provider, expected) in [
                ("herdr-core", expected_core),
                ("tmux", expected_tmux),
                ("rex", expected_rex),
                ("pty", expected_pty),
            ] {
                if expected.is_empty() {
                    assert!(
                        schema["delivery_state_max"].get(provider).is_none(),
                        "unsupported provider must project no delivery grade: {schema}"
                    );
                } else {
                    assert_eq!(
                        schema["delivery_state_max"][provider],
                        json!(expected),
                        "{schema}"
                    );
                }
            }
        }
        let run_schema = crate::progressive_skills::local_method_schemas(TERMINAL_RUN_METHOD)
            .into_iter()
            .find(|s| s["method"] == json!(TERMINAL_RUN_METHOD))
            .expect("terminal.run schema");
        assert!(
            run_schema["params"]["properties"]
                .get("managed_shell")
                .is_some(),
            "{run_schema}"
        );
        assert!(
            run_schema["params"]["properties"]
                .get("agent_kind")
                .is_some(),
            "{run_schema}"
        );

        // 3. Remote / Edge caller admission refuses put/exec/dispatch_agent before any backend contact.
        for method in [
            TERMINAL_PUT_METHOD,
            TERMINAL_EXEC_METHOD,
            TERMINAL_DISPATCH_AGENT_METHOD,
        ] {
            let refused = terminal_namespace_call_for_caller(
                Some(&admitted),
                method,
                &json!({"terminal_ref": "core:t1", "prompt": "REMOTE_SHOULD_FAIL"}),
                true,
            );
            assert_eq!(refused["ok"], json!(false), "{method}: {refused}");
            assert_eq!(
                refused["code"],
                json!("local_loopback_required"),
                "{method}: {refused}"
            );
            assert_eq!(
                refused["delivery_state"],
                json!("not_delivered"),
                "{method}: {refused}"
            );
        }

        assert_eq!(fx.core.business_rpc_count(), 2);
    }

    #[test]
    fn r16_caps2_namespace_capabilities_refusal_and_pty_get() {
        // Item 1 (main path): empty-endpoint `terminal.list` projects top-level
        // capabilities derived from TERMINAL_VERB_DESCRIPTORS.
        let listed = terminal_readonly_list_for_cli(
            &TerminalsConfig::default(),
            &CoreEndpointConfig::Disabled,
            &TuiEndpointConfig::Disabled,
            &json!({}),
            None,
            Instant::now() + TERMINAL_OVERALL_DEADLINE,
            None,
        );
        assert_eq!(listed["ok"], json!(true), "{listed}");
        let expected_caps = json!({
            "list": "supported",
            "read": "supported",
            "search": "supported",
            "run": "supported",
            "send": "supported",
            "keys": "supported",
            "kill": "supported",
            "wait": "supported",
            "events": "supported",
            "label": "supported",
            "rm": "supported",
            "get": "supported",
            "put": "supported",
            "exec": "supported",
            "dispatch_agent": "supported",
            "send_keys": "unsupported",
            "send_text": "unsupported",
        });
        assert_eq!(listed["capabilities"], expected_caps, "{listed}");

        // Item 1 (failure path) & Item 2: `terminal_write_refusal` projects the
        // exact same capabilities and matches descriptor write verbs per backend.
        let refusal = terminal_write_refusal("herdr_mcp.terminal.write");
        assert_eq!(refusal["ok"], json!(false), "{refusal}");
        assert_eq!(refusal["code"], json!("write_refused"), "{refusal}");
        assert_eq!(refusal["capabilities"], expected_caps, "{refusal}");
        let msg = refusal["message"].as_str().expect("refusal message");
        for expected_clause in [
            "Core terminals (terminal.run/send/keys/kill/label/rm/put/exec)",
            "Herdr TUI panes (terminal.run/send/keys/kill/put/exec/dispatch_agent)",
            "Rex blocks (terminal.run/send/keys/kill/label/put/exec)",
            "tmux panes (terminal.run/send/keys/kill/label/put/exec)",
            "built-in PTY terminals (terminal.run/send/keys/kill/label/rm/put/exec)",
        ] {
            assert!(
                msg.contains(expected_clause),
                "missing '{expected_clause}' in refusal message: {msg}"
            );
        }

        // Item 4 (PTY `terminal.get` main + failure path).
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let _env_guard = crate::test_env::lock();
            let root = crate::hm::tests::fake_core::temp_socket_dir("r16c2pty");
            let state_dir = root.join("state");
            let work_dir = root.join("work");
            std::fs::create_dir_all(&state_dir).unwrap();
            std::fs::create_dir_all(&work_dir).unwrap();
            let _state = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
            let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &root);

            let config_path = root.join("config.json");
            std::fs::write(&config_path, Config::default().render()).unwrap();
            let admitted = AdmittedBackendConfig::from_parts(
                config_path,
                crate::instance::InstanceId::default_instance(),
                EnvOverrides::default(),
            );

            let created = terminal_namespace_call(
                Some(&admitted),
                TERMINAL_RUN_METHOD,
                &json!({
                    "backend_instance": "pty",
                    "argv": ["/bin/sh", "-c", "sleep 30"],
                    "cwd": work_dir.to_string_lossy(),
                }),
            );
            assert_eq!(created["ok"], json!(true), "{created}");
            let pty_ref = created["terminal_ref"].as_str().unwrap().to_owned();

            let expected_pty_caps =
                provider_capabilities_json(TerminalBackendKind::Pty, true, true);
            let got_ns = terminal_namespace_call(
                Some(&admitted),
                TERMINAL_GET_METHOD,
                &json!({"terminal_ref": pty_ref}),
            );
            assert_eq!(got_ns["ok"], json!(true), "{got_ns}");
            assert_eq!(got_ns["capabilities"], expected_pty_caps, "{got_ns}");

            let got_ro = terminal_readonly_call_with_config(
                &TerminalsConfig::default(),
                TERMINAL_GET_METHOD,
                &json!({"terminal_ref": pty_ref}),
            );
            assert_eq!(got_ro["ok"], json!(true), "{got_ro}");
            assert_eq!(got_ro["capabilities"], expected_pty_caps, "{got_ro}");

            let got_missing = terminal_readonly_call_with_config(
                &TerminalsConfig::default(),
                TERMINAL_GET_METHOD,
                &json!({"target": "pty:nonexistent"}),
            );
            assert_eq!(got_missing["ok"], json!(false), "{got_missing}");
            assert!(
                got_missing.get("capabilities").is_none(),
                "failed pty get must not project capabilities: {got_missing}"
            );

            {
                let _ro = crate::test_env::readonly(true);
                let got_readonly = terminal_namespace_call(
                    Some(&admitted),
                    TERMINAL_GET_METHOD,
                    &json!({"terminal_ref": pty_ref}),
                );
                assert_eq!(got_readonly["ok"], json!(true), "{got_readonly}");
                for desc in TERMINAL_VERB_DESCRIPTORS {
                    if matches!(
                        desc.support(TerminalBackendKind::Pty),
                        VerbSupport::Write(_)
                    ) {
                        assert_ne!(
                            got_readonly["capabilities"][desc.verb],
                            json!("supported"),
                            "readonly get must not report write verb '{}' supported: {got_readonly}",
                            desc.verb
                        );
                        assert_eq!(
                            got_readonly["capabilities"][desc.verb],
                            json!("unavailable"),
                            "{got_readonly}"
                        );
                    }
                }
                assert_eq!(
                    got_readonly["capabilities"]["read"],
                    json!("supported"),
                    "{got_readonly}"
                );
                assert_eq!(
                    got_readonly["capabilities"]["dispatch_agent"],
                    json!("unsupported"),
                    "{got_readonly}"
                );
            }

            let killed = terminal_namespace_call(
                Some(&admitted),
                TERMINAL_KILL_METHOD,
                &json!({"terminal_ref": pty_ref}),
            );
            assert_eq!(killed["ok"], json!(true), "{killed}");
            let removed = terminal_namespace_call(
                Some(&admitted),
                TERMINAL_RM_METHOD,
                &json!({"terminal_ref": pty_ref}),
            );
            assert_eq!(removed["ok"], json!(true), "{removed}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[cfg(unix)]
    mod r16_core_cap {
        use super::*;
        use crate::hm::tests::fake_core::{
            FakeCoreServer, FakeCoreState, full_readonly_methods, sample_t7_terminal,
            temp_socket_dir,
        };
        use std::path::PathBuf;

        pub(super) const DR: &[&str] = &["list", "get", "read"];
        pub(super) const DW: &[&str] = &["run", "send", "keys", "kill", "rm", "put"];
        pub(super) const NO_RM: &[&str] =
            &["list", "get", "read", "run", "send", "keys", "kill", "put"];
        pub(super) const CR: &[&str] = &["search", "wait", "events"];
        pub(super) const CW: &[&str] = &["label", "exec"];
        pub(super) const CA: &[&str] = &["search", "wait", "events", "label", "exec"];
        pub(super) const LOOP: TerminalReadAccess<'static> =
            TerminalReadAccess::LoopbackUnrestricted;

        pub(super) struct Fx {
            pub fake: Option<FakeCoreServer>,
            sock_guard: Option<crate::test_env::TempUnixSocketGuard>,
            state_env: Option<RestoreEnvVar>,
            _env_guard: crate::test_env::TestEnvGuard,
            pub root: PathBuf,
            pub core_cfg: CoreEndpointConfig,
        }

        impl Drop for Fx {
            fn drop(&mut self) {
                self.fake.take();
                self.sock_guard.take();
                self.state_env.take();
                let _ = std::fs::remove_dir_all(&self.root);
            }
        }

        fn methods_omitting(omit: &[&str]) -> Vec<String> {
            let mut m = full_readonly_methods();
            m.extend(DW.iter().map(|v| format!("terminal.{v}")));
            m.retain(|x| !omit.contains(&x.as_str()));
            m
        }

        impl Fx {
            pub(super) fn start(prefix: &str, omit: &[&str]) -> Self {
                let env_guard = crate::test_env::lock();
                let root = temp_socket_dir(prefix);
                let core_sock = root.join("core.sock");
                let state_dir = root.join("state");
                std::fs::create_dir_all(&state_dir).unwrap();
                let st = FakeCoreState {
                    core_id: "0123456789abcdef0123456789abcdef".to_owned(),
                    methods: methods_omitting(omit),
                    terminals: vec![sample_t7_terminal(1_796_354_951_470)],
                    hidden_finished: 0,
                    screen_by_addr: vec![],
                };
                Self {
                    fake: Some(FakeCoreServer::start(&core_sock, st)),
                    sock_guard: Some(crate::test_env::TempUnixSocketGuard::file(&core_sock)),
                    state_env: Some(RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir)),
                    _env_guard: env_guard,
                    root,
                    core_cfg: CoreEndpointConfig::Configured(core_sock),
                }
            }

            pub(super) fn rpcs(&self) -> usize {
                self.fake.as_ref().unwrap().business_rpc_count()
            }

            pub(super) fn set_methods(&self, methods: &[&str]) {
                let list = methods.iter().map(|s| (*s).to_owned()).collect();
                self.fake.as_ref().unwrap().state.lock().unwrap().methods = list;
            }

            pub(super) fn set_omitting(&self, omit: &[&str]) {
                self.fake.as_ref().unwrap().state.lock().unwrap().methods = methods_omitting(omit);
            }

            pub(super) fn set_timeout(&self, method: Option<&str>) {
                let mut w = self.fake.as_ref().unwrap().write.lock().unwrap();
                w.timeout_on_method = method.map(str::to_owned);
            }

            pub(super) fn list(&self, params: Value, exp: bool) -> Value {
                list_core(&self.core_cfg, params, dl(exp))
            }

            pub(super) fn call(
                &self,
                cfg: &TerminalsConfig,
                access: TerminalReadAccess<'_>,
                method: &str,
                exp: bool,
            ) -> Value {
                let params = if method == TERMINAL_GET_METHOD {
                    json!({"target": "core:t7"})
                } else {
                    cp()
                };
                terminal_readonly_call_with_access_and_deadline(
                    cfg,
                    &self.core_cfg,
                    &TuiEndpointConfig::Disabled,
                    access,
                    method,
                    &params,
                    dl(exp),
                )
            }
        }

        pub(super) fn dl(exp: bool) -> Instant {
            let d = Duration::from_secs(1);
            if exp {
                Instant::now() - d
            } else {
                Instant::now() + TERMINAL_OVERALL_DEADLINE
            }
        }

        pub(super) fn cp() -> Value {
            json!({"backend_instance": "core"})
        }

        pub(super) fn list_core(cfg: &CoreEndpointConfig, params: Value, dl: Instant) -> Value {
            let t = TerminalsConfig::default();
            terminal_readonly_list_for_cli(
                &t,
                cfg,
                &TuiEndpointConfig::Disabled,
                &params,
                None,
                dl,
                None,
            )
        }

        pub(super) fn ck_caps(lbl: &str, caps: &Value, exp: &[(&[&str], &str)], legacy: bool) {
            for (verbs, state) in exp {
                for v in *verbs {
                    assert_eq!(caps[*v], json!(*state), "{lbl}.{v}: {caps}");
                }
            }
            assert_eq!(
                caps["dispatch_agent"],
                json!("unsupported"),
                "{lbl}: {caps}"
            );
            for k in ["send_keys", "send_text"] {
                if legacy {
                    assert_eq!(caps[k], json!("unsupported"), "{lbl}.{k}: {caps}");
                } else {
                    assert!(caps.get(k).is_none(), "{lbl}.{k}: {caps}");
                }
            }
        }

        pub(super) fn ck_surf(lbl: &str, listed: &Value, exp: &[(&[&str], &str)]) {
            for (k, legacy) in [
                ("providers", false),
                ("endpoints", true),
                ("terminals", true),
            ] {
                ck_caps(
                    &format!("{lbl}.{k}[]"),
                    &listed[k][0]["capabilities"],
                    exp,
                    legacy,
                );
            }
        }

        pub(super) fn ck_err(lbl: &str, resp: &Value, reason: &str, dir: &[(&[&str], &str)]) {
            let row = resp["providers"]
                .as_array()
                .and_then(|r| r.iter().find(|x| x["kind"] == json!("herdr-core")))
                .unwrap();
            assert_eq!(
                (&row["available"], &row["reason"]),
                (&json!(false), &json!(reason)),
                "{lbl}: {row}"
            );
            let mut exp = dir.to_vec();
            exp.push((CA, "unavailable"));
            ck_caps(lbl, &row["capabilities"], &exp, false);
        }

        pub(super) fn ck_unavail(lbl: &str, resp: &Value, reason: &str, r: &str, w: &str) {
            ck_err(lbl, resp, reason, &[(DR, r), (DW, w)]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn r16_core_capability_evidence_live_list_get_and_timeout_unknown() {
        use r16_core_cap::*;
        let fx = Fx::start("r16corecap1", &["terminal.rm"]);
        let terminals = TerminalsConfig::default();

        // 1. Live terminal.list omitting terminal.rm => rm="unsupported", zero extra probes.
        let listed = fx.list(cp(), false);
        assert_eq!((&listed["ok"], fx.rpcs()), (&json!(true), 1), "{listed}");
        for key in ["providers", "endpoints", "terminals"] {
            assert_eq!(listed[key][0]["probe_reason"]["rm"], "core_method_missing");
        }
        ck_surf(
            "no_rm",
            &listed,
            &[
                (&["rm"], "unsupported"),
                (NO_RM, "supported"),
                (CA, "supported"),
            ],
        );

        // 2. Live terminal.get reuses same-connection hello.methods.
        let got = fx.call(&terminals, LOOP, TERMINAL_GET_METHOD, false);
        assert_eq!((&got["ok"], fx.rpcs()), (&json!(true), 2), "{got}");
        ck_caps(
            "get",
            &got["capabilities"],
            &[
                (&["rm"], "unsupported"),
                (&["kill", "list", "get"], "supported"),
            ],
            true,
        );

        // 3. Missing terminal.get precondition marks get-dependent direct verbs "unsupported".
        fx.set_methods(&["terminal.list", "terminal.rm", "terminal.run"]);
        let no_get = fx.list(cp(), false);
        assert_eq!((&no_get["ok"], fx.rpcs()), (&json!(true), 3), "{no_get}");
        let need_get = &["get", "read", "send", "keys", "kill", "rm", "put"];
        ck_surf(
            "no_get",
            &no_get,
            &[
                (need_get, "unsupported"),
                (&["list", "run"], "supported"),
                (CA, "supported"),
            ],
        );

        // 4. Deterministic expired deadline => zero new RPCs, direct="unknown", composite="unavailable".
        for (lbl, params, bare) in [
            ("expired.explicit", cp(), false),
            ("expired.bare", json!({}), true),
        ] {
            let exp = fx.list(params, true);
            assert_eq!(fx.rpcs(), 3);
            assert_eq!(
                (&exp["ok"], &exp["deadline_exceeded"], &exp["incomplete"]),
                (&json!(bare), &json!(true), &json!(true)),
                "{lbl}: {exp}"
            );
            if bare {
                assert_eq!(exp["partial_failures"], json!(1));
            } else {
                assert_eq!(
                    (&exp["code"], &exp["endpoints"][0]["code"]),
                    (&json!("deadline_exceeded"), &json!("deadline_exceeded"))
                );
            }
            ck_unavail(lbl, &exp, "deadline_exceeded", "unknown", "unknown");
        }

        // 5. Confirmed offline, unconfigured, and disabled Core stay "unavailable".
        let off = CoreEndpointConfig::Configured(fx.root.join("missing-core.sock"));
        let uncfg = CoreEndpointConfig::Unconfigured("no core".to_owned());
        for (lbl, cfg, params, reason) in [
            ("offline", off, cp(), "herdr_core_unreachable"),
            (
                "unconfigured",
                uncfg,
                json!({}),
                "herdr_core_socket_unconfigured",
            ),
            (
                "disabled",
                CoreEndpointConfig::Disabled,
                json!({}),
                "provider_disabled",
            ),
        ] {
            let resp = list_core(&cfg, params, dl(false));
            if lbl == "offline" {
                assert_eq!(
                    (&resp["ok"], &resp["code"]),
                    (&json!(false), &json!("herdr_core_unreachable"))
                );
            }
            ck_unavail(lbl, &resp, reason, "unavailable", "unavailable");
        }

        // 6. Standalone static summaries remain unchanged.
        for (lbl, avail, st) in [
            ("static.up", true, "supported"),
            ("static.down", false, "unavailable"),
        ] {
            let caps = provider_capabilities_json(TerminalBackendKind::Core, avail, true);
            ck_caps(lbl, &caps, &[(DR, st), (DW, st), (CA, st)], false);
        }
        let st = core_terminal::capabilities_json();
        assert_eq!(
            (&st["rm"], &st["dispatch_agent"]),
            (&json!("supported"), &json!("unsupported"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn r16_core_capability_evidence_policy_and_readonly() {
        use r16_core_cap::*;
        let fx = Fx::start("r16corecap2", &[]);
        let mut terminals = TerminalsConfig::default();
        let ro_caps = &[
            (DR, "supported"),
            (CR, "supported"),
            (DW, "unavailable"),
            (CW, "unavailable"),
        ];
        let check_ro =
            |lbl: &str, cfg: &TerminalsConfig, access: TerminalReadAccess<'_>, base: usize| {
                let listed = fx.call(cfg, access, TERMINAL_LIST_METHOD, false);
                let got = fx.call(cfg, access, TERMINAL_GET_METHOD, false);
                assert_eq!(
                    (&listed["ok"], &got["ok"], fx.rpcs()),
                    (&json!(true), &json!(true), base + 2)
                );
                ck_surf(lbl, &listed, ro_caps);
                ck_caps(&format!("{lbl}.get"), &got["capabilities"], ro_caps, true);
            };

        // 1. HERDR_MCP_READONLY=1 suppresses writes; timeout leaves only read direct verbs "unknown".
        {
            let _ro = crate::test_env::readonly(true);
            check_ro("ro", &terminals, LOOP, 0);
            fx.set_omitting(&["terminal.read"]);
            let got_no_read = fx.call(&terminals, LOOP, TERMINAL_GET_METHOD, false);
            assert_eq!((&got_no_read["ok"], fx.rpcs()), (&json!(true), 3));
            let ro_no_read = &[
                (&["list", "get"][..], "supported"),
                (&["read"], "unsupported"),
                (CR, "supported"),
                (DW, "unavailable"),
                (CW, "unavailable"),
            ];
            ck_caps("ro.no_read", &got_no_read["capabilities"], ro_no_read, true);
            let exp_ro = fx.list(cp(), true);
            assert_eq!(fx.rpcs(), 3);
            ck_unavail(
                "ro.expired",
                &exp_ro,
                "deadline_exceeded",
                "unknown",
                "unavailable",
            );
        }

        // 2. RemoteAllowlist suppresses writes even with full Core hello.methods and on timeout.
        fx.set_omitting(&[]);
        let grant = crate::config::TerminalRemoteReadGrant {
            objects: vec!["t7".to_owned()],
        };
        terminals
            .remote_read_allowlist
            .insert("core".to_owned(), grant);
        let allowlist = RemoteTerminalAllowlist::from_config(&terminals).unwrap();
        let access = TerminalReadAccess::RemoteAllowlist(&allowlist);
        check_ro("remote", &terminals, access, 3);
        let exp_remote = fx.call(&terminals, access, TERMINAL_LIST_METHOD, true);
        assert_eq!(fx.rpcs(), 5);
        ck_unavail(
            "remote.expired",
            &exp_remote,
            "deadline_exceeded",
            "unknown",
            "unavailable",
        );
    }

    #[cfg(unix)]
    #[test]
    fn r16_core_capability_evidence_post_hello_list_timeout() {
        use r16_core_cap::*;
        let fx = Fx::start("r16corecap3", &["terminal.rm"]);
        fx.set_timeout(Some("terminal.list"));

        // 1. Successful hello followed by timed-out terminal.list preserves missing terminal.rm
        //    as "unsupported" on that exact connection, while advertised direct verbs are "unknown".
        let no_rm = [(&["rm"][..], "unsupported"), (NO_RM, "unknown")];
        for (lbl, params, bare, rpcs) in [
            ("post_hello.explicit", cp(), false, 1),
            ("post_hello.bare", json!({}), true, 2),
        ] {
            let resp = fx.list(params, false);
            assert_eq!(
                (&resp["ok"], fx.rpcs()),
                (&json!(bare), rpcs),
                "{lbl}: {resp}"
            );
            if bare {
                assert_eq!(
                    (&resp["partial_failures"], &resp["incomplete"]),
                    (&json!(1), &json!(true))
                );
            } else {
                assert_eq!(resp["code"], json!("core_timeout"), "{resp}");
            }
            ck_err(lbl, &resp, "core_timeout", &no_rm);
        }

        // 2. Readonly restriction takes precedence over missing terminal.rm; missing terminal.read stays "unsupported".
        fx.set_omitting(&["terminal.read", "terminal.rm"]);
        {
            let _ro = crate::test_env::readonly(true);
            let ro = fx.list(cp(), false);
            assert_eq!(
                (&ro["ok"], &ro["code"], fx.rpcs()),
                (&json!(false), &json!("core_timeout"), 3),
                "{ro}"
            );
            ck_err(
                "post_hello.ro",
                &ro,
                "core_timeout",
                &[
                    (&["read"], "unsupported"),
                    (&["list", "get"], "unknown"),
                    (DW, "unavailable"),
                ],
            );
        }

        // 3. Pre-hello timeout on the next call (same fixture, zero cross-call caching) stays "unknown".
        fx.set_timeout(Some("hello"));
        let pre = fx.list(cp(), false);
        assert_eq!(
            (&pre["ok"], &pre["code"], fx.rpcs()),
            (&json!(false), &json!("core_timeout"), 3),
            "{pre}"
        );
        ck_unavail(
            "pre_hello.no_cache",
            &pre,
            "core_timeout",
            "unknown",
            "unknown",
        );
    }

    #[cfg(unix)]
    #[test]
    fn tui_endpoint_capabilities_honor_writes_allowed() {
        use crate::hm::tests::fake_endpoints::{FakeTuiServer, FakeTuiState, sample_tui_pane};
        let _env = crate::test_env::lock();
        let root = crate::hm::tests::fake_core::temp_socket_dir("tui-cap-ro");
        let sock = root.join("tui.sock");
        let _sg = crate::test_env::TempUnixSocketGuard::file(&sock);
        let _st = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &root);
        let st = FakeTuiState {
            panes: vec![sample_tui_pane("t1")],
            read_text_by_pane: vec![],
        };
        let fake = FakeTuiServer::start(&sock, st);
        let tui = TuiEndpointConfig::Configured(sock);
        let grant = json!({"remote_read_allowlist": {"tui": {"objects": ["w1:p1"]}}});
        let cfg: TerminalsConfig = serde_json::from_value(grant).unwrap();
        let allow = RemoteTerminalAllowlist::from_config(&cfg).unwrap();
        let mut rw = tui_terminal::capabilities_json();
        rw["run"] = json!("supported");
        let mut ro = rw.clone();
        ro["run"] = json!("unavailable");
        (ro["exec"], ro["dispatch_agent"]) = (json!("unavailable"), json!("unavailable"));
        let f = terminal_readonly_call_with_access_and_deadline;
        let dl = r16_core_cap::dl(false);
        use TerminalReadAccess::*;
        for (lbl, is_ro, acc, want) in [
            ("rw", false, LoopbackUnrestricted, &rw),
            ("ro", true, LoopbackUnrestricted, &ro),
            ("remote", false, RemoteAllowlist(&allow), &ro),
        ] {
            let _ro = is_ro.then(|| crate::test_env::readonly(true));
            let c = |m, p| f(&cfg, &CoreEndpointConfig::Disabled, &tui, acc, m, &p, dl);
            let l = c(TERMINAL_LIST_METHOD, json!({"backend_instance": "tui"}));
            let g = c(TERMINAL_GET_METHOD, json!({"target": "tui:w1:p1"}));
            for s in [&l["endpoints"][0], &l["terminals"][0], &g] {
                assert_eq!(&s["capabilities"], want, "{lbl}: {s}");
            }
        }
        drop(fake);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn r16_tui_rex_tmux_provider_timeout_capabilities_unknown() {
        use crate::config::TerminalRemoteReadGrant as Grant;
        use TerminalBackendKind as K;
        use r16_core_cap::{LOOP, ck_unavail, dl};

        let fx = Mp1Providers::launch_mp1("r16-provider-timeout").await;
        let mut t = fx.terminals();
        let sock = fx.tmux_sock.to_string_lossy().into_owned();
        t.tmux.insert("tm_ro".into(), sock);
        let before = fx.counts();
        let (d, u, n) = ("deadline_exceeded", "unknown", "unavailable");

        fn ck(resp: &Value, k: K, inst: &str, rsn: &str, r: &str, w: &str) {
            let row = resp["providers"]
                .as_array()
                .and_then(|rows| rows.iter().find(|x| x["instance"] == inst))
                .unwrap_or_else(|| panic!("missing '{inst}' in {resp}"));
            assert_eq!(row["kind"], provider_kind_str(k));
            assert_eq!(row["available"], false);
            assert_eq!(row["reason"], rsn);
            for desc in TERMINAL_VERB_DESCRIPTORS {
                let want = match desc.support(k) {
                    VerbSupport::Undeclared => continue,
                    VerbSupport::Unsupported => "unsupported",
                    VerbSupport::Read => r,
                    VerbSupport::Write(_) => w,
                };
                assert_eq!(row["capabilities"][desc.verb], want, "{inst}.{}", desc.verb);
            }
        }

        let call = |cfg: &TerminalsConfig, core: &CoreEndpointConfig, access, params: Value| {
            let resp = handle_list_with_builtins_and_options(
                cfg,
                core,
                &fx.tui_cfg,
                access,
                &params,
                None,
                dl(true),
                resolve_tmux_binary,
                Some(&fx.tmux_wrapper),
                ListOutput::Cli,
            );
            assert_eq!(fx.counts(), before);
            resp
        };

        let rows = [
            (K::Tui, "tui", u),
            (K::Rex, "rx1", u),
            (K::Tmux, "tm1", u),
            (K::Tmux, "tm_ro", n),
        ];
        // Bare & explicit-instance expired deadlines (tui/rex/core + opposing tmux opt-in).
        let bare = call(&t, &fx.core_cfg, LOOP, json!({}));
        assert!(
            bare["ok"] == true && bare["incomplete"] == true && bare["deadline_exceeded"] == true
        );
        assert_eq!(bare["partial_failures"], 5);
        ck_unavail("core", &bare, d, u, u);
        for (k, inst, w) in rows {
            ck(&bare, k, inst, d, u, w);
            let exp = call(&t, &fx.core_cfg, LOOP, json!({"backend_instance": inst}));
            assert!(exp["ok"] == false && exp["code"] == d);
            assert!(exp["incomplete"] == true && exp["deadline_exceeded"] == true);
            ck(&exp, k, inst, d, u, w);
            assert_eq!(exp["endpoints"][0]["capabilities"]["read"], u);
            assert_eq!(exp["endpoints"][0]["probe_reason"]["read"], d);
        }

        // Readonly env and RemoteAllowlist keep writes "unavailable" across all four providers.
        let ro = {
            let _ro = crate::test_env::readonly(true);
            call(&t, &fx.core_cfg, LOOP, json!({}))
        };
        let mut rt = t.clone();
        for (a, o) in [
            ("tui", "w1:p1"),
            ("rx1", "session:s1/block:b1"),
            ("tm1", "%0"),
            ("tm_ro", "%0"),
        ] {
            let objects = vec![o.into()];
            rt.remote_read_allowlist.insert(a.into(), Grant { objects });
        }
        let allow = RemoteTerminalAllowlist::from_config(&rt).unwrap();
        let (dis_c, dis_t) = (CoreEndpointConfig::Disabled, TuiEndpointConfig::Disabled);
        let rem = call(
            &allow.project_terminals(&rt),
            &dis_c,
            TerminalReadAccess::RemoteAllowlist(&allow),
            json!({}),
        );
        for resp in [ro, rem] {
            for (k, inst, _) in rows {
                ck(&resp, k, inst, d, u, n);
            }
        }

        // Probe-error timeouts, offline/PTY non-reclassification, static unsupported, disabled tui.
        let cfg = TerminalsConfig {
            tmux_write_opt_in: ["tm_opt".into(), "tm_off".into()].into(),
            ..Default::default()
        };
        let cases = [
            (K::Tmux, "tm_opt", "tmux_timeout", u, u),
            (K::Tmux, "tm_no", "tmux_timeout", u, n),
            (K::Tui, "tui", "tui_timeout", u, u),
            (K::Rex, "rx_lost", "connection_lost", u, u),
            (K::Rex, "rx_timeout", "request_timeout", u, u),
            (K::Tmux, "tm_off", "socket_not_found", n, n),
            (K::Rex, "rx_off", "endpoint_unavailable", n, n),
            (K::Pty, "pty", d, n, n),
        ];
        let mut pv = ProviderInventory::new(cases.len());
        for (k, inst, reason, _, _) in cases {
            pv.err(k, inst, None, None, reason);
        }
        let pv_json = |p: ProviderInventory| json!({"providers": p.into_json(&cfg, &dis_c, &dis_t, LOOP, None)});
        let probe = pv_json(pv);
        for (k, inst, reason, r, w) in cases {
            ck(&probe, k, inst, reason, r, w);
        }
        let off = pv_json(ProviderInventory::new(0));
        ck(&off, K::Tui, "tui", "provider_disabled", n, n);
    }

    #[cfg(unix)]
    fn s2_rex_write_count(server: &crate::rex_terminal::mock::MockServer) -> usize {
        let frames = server.received.lock().unwrap();
        b5_frame_kinds(&frames)
            .into_iter()
            .filter(|kind| {
                matches!(
                    kind.as_str(),
                    "session.create" | "session.new_window" | "block.close" | "block.event"
                ) || (kind.starts_with("block.method:")
                    && !matches!(
                        kind.as_str(),
                        "block.method:format"
                            | "block.method:blob_read"
                            | "block.method:process"
                            | "block.method:program_status"
                            | "block.method:clipboard_read"
                    ))
            })
            .count()
    }

    #[cfg(unix)]
    fn s2_full_core_methods() -> Vec<String> {
        vec![
            "server.status".to_owned(),
            "terminal.list".to_owned(),
            "terminal.get".to_owned(),
            "terminal.read".to_owned(),
            "terminal.run".to_owned(),
            "terminal.send".to_owned(),
            "terminal.keys".to_owned(),
            "terminal.kill".to_owned(),
            "terminal.rm".to_owned(),
            "terminal.put".to_owned(),
        ]
    }

    #[cfg(unix)]
    fn s2_admitted_config(
        root: &std::path::Path,
        backend: crate::config::RuntimeBackend,
        core_socket: Option<&std::path::Path>,
        rex: &[(&str, &std::path::Path)],
        default_run_backend: Option<&str>,
    ) -> AdmittedBackendConfig {
        let config_path = root.join("config.json");
        let backend_str = match backend {
            crate::config::RuntimeBackend::None => "none",
            crate::config::RuntimeBackend::Tui => "tui",
            crate::config::RuntimeBackend::HerdrCore => "herdr-core",
        };
        let mut rex_map = serde_json::Map::new();
        for (alias, sock) in rex {
            rex_map.insert((*alias).to_owned(), json!(sock.to_string_lossy()));
        }
        let mut terminals_obj = serde_json::Map::new();
        if !rex_map.is_empty() {
            terminals_obj.insert("rex".to_owned(), Value::Object(rex_map));
        }
        if let Some(pref) = default_run_backend {
            terminals_obj.insert("default_run_backend".to_owned(), json!(pref));
        }
        let mut runtime_obj = serde_json::Map::new();
        runtime_obj.insert("backend".to_owned(), json!(backend_str));
        if let Some(sock) = core_socket {
            runtime_obj.insert(
                "herdr_core_socket".to_owned(),
                json!(sock.to_string_lossy()),
            );
        }
        let raw_cfg = json!({
            "runtime": Value::Object(runtime_obj),
            "terminals": Value::Object(terminals_obj),
        });
        std::fs::write(
            &config_path,
            serde_json::to_string_pretty(&raw_cfg).unwrap(),
        )
        .unwrap();
        AdmittedBackendConfig::from_parts(
            config_path,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn s2_none_core_only_auto_unique_and_explicit_echo() {
        use crate::hm::tests::fake_core::{FakeCoreServer, FakeCoreState, temp_socket_dir};
        let _env_guard = crate::test_env::lock();
        let root = temp_socket_dir("s2-none-core");
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        let _tui_sock = RestoreEnvVar::set("HERDR_SOCKET_PATH", root.join("absent-tui.sock"));

        let core_sock = root.join("core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&core_sock);
        let fake_core = FakeCoreServer::start(
            &core_sock,
            FakeCoreState {
                core_id: "0123456789abcdef0123456789abcdef".to_owned(),
                methods: s2_full_core_methods(),
                terminals: vec![],
                hidden_finished: 0,
                screen_by_addr: vec![],
            },
        );
        let admitted = s2_admitted_config(
            &root,
            crate::config::RuntimeBackend::None,
            Some(&core_sock),
            &[],
            None,
        );
        let terminals = admitted.read_only_config().unwrap().terminals;

        // 1. None admission allows bare terminal.run, explicit core, and terminal.list.
        assert!(
            crate::runtime_adapter::check_none_herdr_call_method(
                TERMINAL_RUN_METHOD,
                &json!({"argv": ["/bin/sh", "-c", "echo s2"], "cwd": work_dir.to_string_lossy()}),
                Some(&terminals),
            )
            .is_ok()
        );
        assert!(
            crate::runtime_adapter::check_none_herdr_call_method(
                TERMINAL_LIST_METHOD,
                &json!({}),
                Some(&terminals),
            )
            .is_ok()
        );

        // 2. terminal.list and inspect summary under `none` both probe Core as supported.
        let listed = terminal_namespace_call_for_caller_with_backend(
            Some(&admitted),
            Some(crate::config::RuntimeBackend::None),
            TERMINAL_LIST_METHOD,
            &json!({}),
            false,
        );
        assert_eq!(listed["ok"], json!(true), "{listed}");
        let core_provider = listed["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["kind"] == json!("herdr-core"))
            .expect("core provider row");
        assert_eq!(core_provider["available"], json!(true), "{core_provider}");
        assert_eq!(
            core_provider["capabilities"]["run"],
            json!("supported"),
            "{core_provider}"
        );
        let summary = project_terminal_providers_summary(
            Some(&admitted),
            crate::config::RuntimeBackend::None,
            None,
        );
        let summary_core = summary
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["kind"] == json!("herdr-core"))
            .expect("summary core provider");
        assert_eq!(summary_core["available"], json!(true), "{summary_core}");

        // 3. Bare terminal.run under `none` selects Core via auto_unique.
        let auto_run = terminal_namespace_call_for_caller_with_backend(
            Some(&admitted),
            Some(crate::config::RuntimeBackend::None),
            TERMINAL_RUN_METHOD,
            &json!({
                "argv": ["/bin/sh", "-c", "echo s2-auto"],
                "cwd": work_dir.to_string_lossy(),
            }),
            false,
        );
        assert_eq!(auto_run["ok"], json!(true), "{auto_run}");
        assert_eq!(fake_core.run_rpc_count(), 1);
        assert_eq!(
            auto_run["selected_backend"],
            json!({"kind": "core", "instance": "core"}),
            "{auto_run}"
        );
        assert_eq!(
            auto_run["selection_mode"],
            json!("auto_unique"),
            "{auto_run}"
        );
        assert!(
            auto_run["selection_why"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "{auto_run}"
        );

        // 4. Explicit backend_instance=core under `none` echoes explicit.
        let explicit_run = terminal_namespace_call_for_caller_with_backend(
            Some(&admitted),
            Some(crate::config::RuntimeBackend::None),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "core",
                "argv": ["/bin/sh", "-c", "echo s2-explicit"],
                "cwd": work_dir.to_string_lossy(),
            }),
            false,
        );
        assert_eq!(explicit_run["ok"], json!(true), "{explicit_run}");
        assert_eq!(fake_core.run_rpc_count(), 2);
        assert_eq!(
            explicit_run["selected_backend"],
            json!({"kind": "core", "instance": "core"}),
            "{explicit_run}"
        );
        assert_eq!(
            explicit_run["selection_mode"],
            json!("explicit"),
            "{explicit_run}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn s2_none_no_external_unix_falls_back_to_pty() {
        use crate::hm::tests::fake_core::temp_socket_dir;
        let _env_guard = crate::test_env::lock();
        let root = temp_socket_dir("s2-none-pty");
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        let _tui_sock = RestoreEnvVar::set("HERDR_SOCKET_PATH", root.join("absent-tui.sock"));

        let absent_core = root.join("absent-core.sock");
        let admitted = s2_admitted_config(
            &root,
            crate::config::RuntimeBackend::None,
            Some(&absent_core),
            &[],
            None,
        );
        let state_store = std::sync::Arc::new(std::sync::Mutex::new(
            crate::state_store::StateStore::open_in_dir(&state_dir, "state").unwrap(),
        ));
        let client = crate::herdr::HerdrClient::detached();
        let cache = crate::state_cache::EventCache::detached();
        let exec = crate::exec_sessions::ExecRegistry::new(root.join("exec")).unwrap();
        let prompt =
            crate::prompt::PromptRegistry::with_store_only(std::sync::Arc::clone(&state_store));
        let skill = crate::skill::SkillService::default();
        let backend = crate::runtime_adapter::RuntimeBackendSelection {
            backend: crate::config::RuntimeBackend::None,
            source: "test",
            herdr_core_socket: None,
        };
        let ctx = crate::mcp::RuntimeContext {
            client: &client,
            cache: &cache,
            exec: &exec,
            prompt: &prompt,
            skill: &skill,
            state_store: &state_store,
            caller_webchat_control_grants: &[],
            caller_webchat_authorization: None,
            caller_browser_session: None,
            caller_page_assist_grants: &[],
            caller_browser_on_other_device: false,
            caller_relayed_source_turn: None,
            caller_lease_holder_id: None,
            caller_lease_epoch: None,
            caller_lease_token: None,
            local_device_id: Some("ws-none-pty"),
            caller_tailnet_device_id: None,
            browser_actuator: None,
            browser_mutation_gate: None,
            browser_mutation_admission: None,
            runtime_backend: &backend,
            admitted_config: Some(&admitted),
            trusted_local_ipc: true,
            caller_transport_is_relay: false,
            wire_request_id: None,
            request_cancellation: None,
        };
        let call_mcp = |id: u64, arguments: Value| -> Value {
            let request = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {"name": "herdr_call", "arguments": arguments},
            });
            let resp = crate::mcp::handle(&request, &ctx).expect("mcp response");
            let text = resp["result"]["content"][0]["text"]
                .as_str()
                .expect("tool text");
            serde_json::from_str(text).expect("tool json")
        };

        // 1. Missing top-level client_request_id must fail closed before creating any PTY.
        let missing_id = call_mcp(
            1,
            json!({
                "method": TERMINAL_RUN_METHOD,
                "params": {
                    "argv": ["/bin/sh", "-c", "echo s2-pty-ok; sleep 5"],
                    "cwd": work_dir.to_string_lossy(),
                },
            }),
        );
        assert_eq!(missing_id["ok"], json!(false), "{missing_id}");
        assert_eq!(missing_id["code"], json!("invalid_params"), "{missing_id}");
        let list_before = call_mcp(2, json!({"method": TERMINAL_LIST_METHOD, "params": {}}));
        assert_eq!(list_before["ok"], json!(true), "{list_before}");
        let count_pty_rows = |listed: &Value| -> usize {
            listed["terminals"]
                .as_array()
                .expect("terminals array")
                .iter()
                .filter(|t| {
                    t["backend_kind"] == json!("pty")
                        || t["terminal_ref"]
                            .as_str()
                            .is_some_and(|r| r.starts_with("pty_ref_v1|"))
                })
                .count()
        };
        let pty_count_before = count_pty_rows(&list_before);
        assert_eq!(
            pty_count_before, 0,
            "no PTY may be created without client_request_id: {list_before}"
        );

        // 2. With client_request_id, bare terminal.run falls back to PTY and echoes fallback.
        let created = call_mcp(
            3,
            json!({
                "method": TERMINAL_RUN_METHOD,
                "client_request_id": "s2-pty-fb-1",
                "params": {
                    "argv": ["/bin/sh", "-c", "echo s2-pty-ok; sleep 5"],
                    "cwd": work_dir.to_string_lossy(),
                },
            }),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        assert_eq!(
            created["selected_backend"],
            json!({"kind": "pty", "instance": "pty"}),
            "{created}"
        );
        assert_eq!(created["selection_mode"], json!("fallback"), "{created}");
        assert_eq!(
            created["selection_why"],
            json!("no_external_terminal_available_using_builtin_pty"),
            "{created}"
        );
        let pty_ref = created["terminal_ref"].as_str().unwrap().to_owned();

        // 3. Replaying the same client_request_id deduplicates without creating a second PTY.
        let replay = call_mcp(
            4,
            json!({
                "method": TERMINAL_RUN_METHOD,
                "client_request_id": "s2-pty-fb-1",
                "params": {
                    "argv": ["/bin/sh", "-c", "echo s2-pty-ok; sleep 5"],
                    "cwd": work_dir.to_string_lossy(),
                },
            }),
        );
        assert_eq!(replay["ok"], json!(true), "{replay}");
        assert_eq!(replay["deduplicated"], json!(true), "{replay}");
        assert_eq!(replay["idempotency_persisted"], json!(true), "{replay}");
        let list_after = call_mcp(5, json!({"method": TERMINAL_LIST_METHOD, "params": {}}));
        assert_eq!(list_after["ok"], json!(true), "{list_after}");
        let pty_count_after = count_pty_rows(&list_after);
        assert_eq!(
            pty_count_after, 1,
            "replay must not create a second PTY: {list_after}"
        );

        let killed = call_mcp(
            6,
            json!({
                "method": TERMINAL_KILL_METHOD,
                "client_request_id": "s2-pty-fb-kill-1",
                "params": {"terminal_ref": pty_ref},
            }),
        );
        assert_eq!(killed["ok"], json!(true), "{killed}");
        let removed = call_mcp(
            7,
            json!({
                "method": TERMINAL_RM_METHOD,
                "client_request_id": "s2-pty-fb-rm-1",
                "params": {"terminal_ref": pty_ref},
            }),
        );
        assert_eq!(removed["ok"], json!(true), "{removed}");
        assert_eq!(removed["removed"], json!(true), "{removed}");
        let list_cleaned = call_mcp(8, json!({"method": TERMINAL_LIST_METHOD, "params": {}}));
        assert_eq!(list_cleaned["ok"], json!(true), "{list_cleaned}");
        assert_eq!(
            count_pty_rows(&list_cleaned),
            0,
            "rm must clear exited PTY from process-global host: {list_cleaned}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn s2_multi_external_ambiguous_zero_writes_and_policy_default() {
        use crate::hm::tests::fake_core::{FakeCoreServer, FakeCoreState, temp_socket_dir};
        let _env_guard = crate::test_env::lock();
        let root = temp_socket_dir("s2-ambig");
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        let _tui_sock = RestoreEnvVar::set("HERDR_SOCKET_PATH", root.join("absent-tui.sock"));

        let core_sock = root.join("core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&core_sock);
        let fake_core = FakeCoreServer::start(
            &core_sock,
            FakeCoreState {
                core_id: "0123456789abcdef0123456789abcdef".to_owned(),
                methods: s2_full_core_methods(),
                terminals: vec![],
                hidden_finished: 0,
                screen_by_addr: vec![],
            },
        );
        let rex_state = std::sync::Arc::new(std::sync::Mutex::new(B5MockRexState::new()));
        let rex_server = b5_start_stateful_mock_rex(std::sync::Arc::clone(&rex_state)).await;
        let rex_creations = |server: &crate::rex_terminal::mock::MockServer| -> usize {
            let frames = server.received.lock().unwrap();
            b5_frame_kinds(&frames)
                .into_iter()
                .filter(|kind| matches!(kind.as_str(), "session.create" | "session.new_window"))
                .count()
        };

        // 1. No default_run_backend -> ambiguous_backend with 0 writes on Core & Rex.
        let admitted_ambig = s2_admitted_config(
            &root,
            crate::config::RuntimeBackend::HerdrCore,
            Some(&core_sock),
            &[("rex-main", &rex_server.socket_path)],
            None,
        );
        let ambig = terminal_namespace_call_for_caller_with_backend(
            Some(&admitted_ambig),
            Some(crate::config::RuntimeBackend::HerdrCore),
            TERMINAL_RUN_METHOD,
            &json!({
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
            false,
        );
        assert_eq!(ambig["ok"], json!(false), "{ambig}");
        assert_eq!(ambig["code"], json!("ambiguous_backend"), "{ambig}");
        assert_eq!(ambig["delivery_state"], json!("not_delivered"), "{ambig}");
        assert_eq!(ambig["retryable"], json!(false), "{ambig}");
        assert_eq!(ambig["fallback_allowed"], json!(false), "{ambig}");
        assert_eq!(ambig["requested_verb"], json!("run"), "{ambig}");
        assert!(ambig.get("selected_backend").is_none(), "{ambig}");
        let candidates = ambig["candidates"].as_array().expect("candidates array");
        assert!(
            candidates.iter().any(|c| c["kind"] == json!("core")
                && c["instance"] == json!("core")
                && c["eligible"] == json!(true)),
            "{ambig}"
        );
        assert!(
            candidates.iter().any(|c| c["kind"] == json!("rex")
                && c["instance"] == json!("rex-main")
                && c["eligible"] == json!(true)),
            "{ambig}"
        );
        assert_eq!(fake_core.run_rpc_count(), 0);
        assert_eq!(fake_core.send_rpc_count(), 0);
        assert_eq!(fake_core.keys_rpc_count(), 0);
        assert_eq!(s2_rex_write_count(&rex_server), 0);

        // 2. Unmatched default_run_backend -> still ambiguous_backend, 0 writes.
        let admitted_miss = s2_admitted_config(
            &root,
            crate::config::RuntimeBackend::HerdrCore,
            Some(&core_sock),
            &[("rex-main", &rex_server.socket_path)],
            Some("rex:missing"),
        );
        let miss = terminal_namespace_call_for_caller_with_backend(
            Some(&admitted_miss),
            Some(crate::config::RuntimeBackend::HerdrCore),
            TERMINAL_RUN_METHOD,
            &json!({
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
            false,
        );
        assert_eq!(miss["code"], json!("ambiguous_backend"), "{miss}");
        assert_eq!(fake_core.run_rpc_count(), 0);
        assert_eq!(fake_core.send_rpc_count(), 0);
        assert_eq!(fake_core.keys_rpc_count(), 0);
        assert_eq!(s2_rex_write_count(&rex_server), 0);

        // 3. default_run_backend="rex:rex-main" -> policy_default + configured_default, Rex write == 1, Core write == 0.
        let admitted_pref = s2_admitted_config(
            &root,
            crate::config::RuntimeBackend::HerdrCore,
            Some(&core_sock),
            &[("rex-main", &rex_server.socket_path)],
            Some("rex:rex-main"),
        );
        let chosen = terminal_namespace_call_for_caller_with_backend(
            Some(&admitted_pref),
            Some(crate::config::RuntimeBackend::HerdrCore),
            TERMINAL_RUN_METHOD,
            &json!({
                "argv": ["/bin/cat"],
                "cwd": work_dir.to_string_lossy(),
            }),
            false,
        );
        assert_eq!(chosen["ok"], json!(true), "{chosen}");
        assert_eq!(
            chosen["selected_backend"],
            json!({"kind": "rex", "instance": "rex-main"}),
            "{chosen}"
        );
        assert_eq!(
            chosen["selection_mode"],
            json!("policy_default"),
            "{chosen}"
        );
        assert_eq!(
            chosen["selection_why"],
            json!("configured_default"),
            "{chosen}"
        );
        assert_eq!(fake_core.run_rpc_count(), 0);
        assert_eq!(fake_core.send_rpc_count(), 0);
        assert_eq!(fake_core.keys_rpc_count(), 0);
        assert_eq!(rex_creations(&rex_server), 1);

        drop(rex_server);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn s2_explicit_unsupported_target_never_falls_back_zero_writes() {
        use crate::hm::tests::fake_core::{
            FakeCoreServer, FakeCoreState, full_readonly_methods, temp_socket_dir,
        };
        let _env_guard = crate::test_env::lock();
        let root = temp_socket_dir("s2-no-fb");
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        let _tui_sock = RestoreEnvVar::set("HERDR_SOCKET_PATH", root.join("absent-tui.sock"));

        let core_sock = root.join("core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&core_sock);
        // Core lacks terminal.run while Rex supports it.
        let fake_core = FakeCoreServer::start(
            &core_sock,
            FakeCoreState {
                core_id: "0123456789abcdef0123456789abcdef".to_owned(),
                methods: full_readonly_methods(),
                terminals: vec![],
                hidden_finished: 0,
                screen_by_addr: vec![],
            },
        );
        let rex_state = std::sync::Arc::new(std::sync::Mutex::new(B5MockRexState::new()));
        let rex_server = b5_start_stateful_mock_rex(std::sync::Arc::clone(&rex_state)).await;
        let rex_frames_before = rex_server.received.lock().unwrap().len();

        let admitted = s2_admitted_config(
            &root,
            crate::config::RuntimeBackend::HerdrCore,
            Some(&core_sock),
            &[("rex-main", &rex_server.socket_path)],
            None,
        );

        // Explicit core: run is refused without falling back to Rex.
        let refused_core = terminal_namespace_call_for_caller_with_backend(
            Some(&admitted),
            Some(crate::config::RuntimeBackend::HerdrCore),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "core",
                "argv": ["/bin/sh", "-c", "echo nope"],
                "cwd": work_dir.to_string_lossy(),
            }),
            false,
        );
        assert_eq!(refused_core["ok"], json!(false), "{refused_core}");
        assert_eq!(
            refused_core["code"],
            json!("runtime_capability_unsupported"),
            "{refused_core}"
        );
        assert_eq!(
            refused_core["delivery_state"],
            json!("not_delivered"),
            "{refused_core}"
        );
        assert_eq!(
            refused_core["fallback_allowed"],
            json!(false),
            "{refused_core}"
        );
        assert_eq!(fake_core.run_rpc_count(), 0);
        assert_eq!(rex_server.received.lock().unwrap().len(), rex_frames_before);

        // Explicit rex: terminal.rm is refused with 0 writes.
        let refused_rex_rm = terminal_namespace_call_for_caller_with_backend(
            Some(&admitted),
            Some(crate::config::RuntimeBackend::HerdrCore),
            TERMINAL_RM_METHOD,
            &json!({
                "backend_instance": "rex-main",
                "target": "rex:session:s1/block:b1",
            }),
            false,
        );
        assert_eq!(refused_rex_rm["ok"], json!(false), "{refused_rex_rm}");
        assert_eq!(
            refused_rex_rm["code"],
            json!("write_refused"),
            "{refused_rex_rm}"
        );
        assert_eq!(rex_server.received.lock().unwrap().len(), rex_frames_before);

        // Bare terminal.run with stray expected_generation fails closed with invalid_params and 0 writes.
        let stray = terminal_namespace_call_for_caller_with_backend(
            Some(&admitted),
            Some(crate::config::RuntimeBackend::HerdrCore),
            TERMINAL_RUN_METHOD,
            &json!({
                "expected_generation": "coregen_v1_stale",
                "argv": ["/bin/sh", "-c", "echo nope"],
                "cwd": work_dir.to_string_lossy(),
            }),
            false,
        );
        assert_eq!(stray["ok"], json!(false), "{stray}");
        assert_eq!(stray["code"], json!("invalid_params"), "{stray}");
        assert_eq!(fake_core.run_rpc_count(), 0);
        assert_eq!(rex_server.received.lock().unwrap().len(), rex_frames_before);

        // Reserved alias collision: registering Rex under alias "core" alongside
        // built-in Core must refuse both explicit and policy_default runs with 0 writes.
        let collided_explicit_cfg = s2_admitted_config(
            &root,
            crate::config::RuntimeBackend::HerdrCore,
            Some(&core_sock),
            &[("core", &rex_server.socket_path)],
            None,
        );
        let collided_explicit = terminal_namespace_call_for_caller_with_backend(
            Some(&collided_explicit_cfg),
            Some(crate::config::RuntimeBackend::HerdrCore),
            TERMINAL_RUN_METHOD,
            &json!({
                "backend_instance": "core",
                "argv": ["/bin/sh", "-c", "echo collide"],
                "cwd": work_dir.to_string_lossy(),
            }),
            false,
        );
        assert_eq!(collided_explicit["ok"], json!(false), "{collided_explicit}");
        assert_eq!(
            collided_explicit["code"],
            json!("ambiguous_endpoint"),
            "{collided_explicit}"
        );
        assert_eq!(fake_core.run_rpc_count(), 0);
        assert_eq!(rex_server.received.lock().unwrap().len(), rex_frames_before);

        let collided_pref_cfg = s2_admitted_config(
            &root,
            crate::config::RuntimeBackend::HerdrCore,
            Some(&core_sock),
            &[
                ("core", &rex_server.socket_path),
                ("rex-a", &rex_server.socket_path),
                ("rex-b", &rex_server.socket_path),
            ],
            Some("rex:core"),
        );
        let collided_pref = terminal_namespace_call_for_caller_with_backend(
            Some(&collided_pref_cfg),
            Some(crate::config::RuntimeBackend::HerdrCore),
            TERMINAL_RUN_METHOD,
            &json!({
                "argv": ["/bin/sh", "-c", "echo collide-pref"],
                "cwd": work_dir.to_string_lossy(),
            }),
            false,
        );
        assert_eq!(collided_pref["ok"], json!(false), "{collided_pref}");
        assert_eq!(
            collided_pref["code"],
            json!("ambiguous_backend"),
            "{collided_pref}"
        );
        assert_eq!(fake_core.run_rpc_count(), 0);
        assert_eq!(fake_core.send_rpc_count(), 0);
        assert_eq!(fake_core.keys_rpc_count(), 0);
        assert_eq!(s2_rex_write_count(&rex_server), 0);

        drop(rex_server);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn s2_zero_eligible_candidates_capability_unavailable_zero_writes() {
        use crate::hm::tests::fake_core::{FakeCoreServer, FakeCoreState, temp_socket_dir};
        let _env_guard = crate::test_env::lock();
        let root = temp_socket_dir("s2-cap-unavail");
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let _state_env = RestoreEnvVar::set("HERDR_MCP_STATE_DIR", &state_dir);
        let _roots = RestoreEnvVar::set("HERDR_MCP_WRITE_ROOTS", &work_dir);
        let _tui_sock = RestoreEnvVar::set("HERDR_SOCKET_PATH", root.join("absent-tui.sock"));

        let core_sock = root.join("core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&core_sock);
        let fake_core = FakeCoreServer::start(
            &core_sock,
            FakeCoreState {
                core_id: "0123456789abcdef0123456789abcdef".to_owned(),
                methods: s2_full_core_methods(),
                terminals: vec![],
                hidden_finished: 0,
                screen_by_addr: vec![],
            },
        );
        let admitted = s2_admitted_config(
            &root,
            crate::config::RuntimeBackend::None,
            Some(&core_sock),
            &[],
            None,
        );

        // Remote caller cannot use PTY or probe unauthorized endpoints -> capability_unavailable, 0 live frames.
        let unavail = terminal_namespace_call_for_caller_with_backend(
            Some(&admitted),
            Some(crate::config::RuntimeBackend::None),
            TERMINAL_RUN_METHOD,
            &json!({
                "argv": ["/bin/sh", "-c", "echo nope"],
                "cwd": work_dir.to_string_lossy(),
            }),
            true,
        );
        assert_eq!(unavail["ok"], json!(false), "{unavail}");
        assert_eq!(
            unavail["code"],
            json!("capability_unavailable"),
            "{unavail}"
        );
        assert_eq!(
            unavail["delivery_state"],
            json!("not_delivered"),
            "{unavail}"
        );
        assert_eq!(unavail["retryable"], json!(false), "{unavail}");
        assert_eq!(unavail["fallback_allowed"], json!(false), "{unavail}");
        assert_eq!(unavail["requested_verb"], json!("run"), "{unavail}");
        assert!(unavail.get("selected_backend").is_none(), "{unavail}");
        assert_eq!(unavail["candidates"], json!([]), "{unavail}");
        assert_eq!(fake_core.business_rpc_count(), 0);
        assert_eq!(fake_core.run_rpc_count(), 0);

        // Readonly mode refuses bare terminal.run before probing or writing.
        let _ro = crate::test_env::readonly(true);
        let ro = terminal_namespace_call_for_caller_with_backend(
            Some(&admitted),
            Some(crate::config::RuntimeBackend::None),
            TERMINAL_RUN_METHOD,
            &json!({
                "argv": ["/bin/sh", "-c", "echo nope"],
                "cwd": work_dir.to_string_lossy(),
            }),
            false,
        );
        assert_eq!(ro["ok"], json!(false), "{ro}");
        assert_eq!(ro["reason"], json!("readonly_mode"), "{ro}");

        let _ = std::fs::remove_dir_all(&root);
    }
}
