use crate::instance::InstanceId;
use semver::Version;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use url::Url;

pub const DEFAULT_RUNTIME_PORT: u16 = 8772;
pub const DEFAULT_TAILNET_PORT: u16 = 8773;
pub const DEFAULT_DEV_PORT: u16 = 8872;

/// Runtime loopback port shared by the managed runtime (`candidate`) and its
/// Link (`link run`): an explicitly configured `runtime.port` wins, otherwise
/// each entrypoint keeps its own historical fallback (`link run`: the instance
/// default; `candidate`: its standalone `8873`). One function so the two can
/// never drift onto different ports.
pub fn resolve_runtime_port(configured: Option<u16>, fallback: u16) -> u16 {
    configured.unwrap_or(fallback)
}

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum RuntimeBackend {
    #[default]
    #[serde(rename = "tui")]
    Tui,
    #[serde(rename = "herdr-core")]
    HerdrCore,
    #[serde(rename = "none")]
    None,
}

impl RuntimeBackend {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tui => "tui",
            Self::HerdrCore => "herdr-core",
            Self::None => "none",
        }
    }

    pub const fn is_default_tui(&self) -> bool {
        matches!(self, Self::Tui)
    }

    pub fn parse_explicit(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "tui" => Ok(Self::Tui),
            "herdr-core" => Ok(Self::HerdrCore),
            "none" => Ok(Self::None),
            other => Err(format!(
                "invalid runtime backend '{other}': expected 'tui', 'herdr-core', or 'none' (no fallback between runtimes)"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    Stable,
    Preview,
}

impl UpdateChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Preview => "preview",
        }
    }

    /// Stable discovers non-prerelease tags only. Preview discovers prerelease
    /// and stable tags, then selects the highest semver.
    pub fn accepts_version(self, version: &Version) -> bool {
        match self {
            Self::Stable => version.pre.is_empty(),
            Self::Preview => true,
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Config {
    pub runtime_port: u16,
    pub runtime_backend: RuntimeBackend,
    pub runtime_herdr_core_socket: Option<String>,
    pub dev_port: u16,
    pub update_channel: UpdateChannel,
    pub update_check: bool,
    pub edge_public_origin: Option<String>,
    pub edge_link_upstream_origin: Option<String>,
    pub edge_device_id: Option<String>,
    pub semantic: SemanticConfig,
    pub agent_skill: AgentSkillConfig,
    pub terminals: TerminalsConfig,
    pub tailnet: TailnetConfig,
    pub workspace_roots: Vec<String>,
}

/// One local-agent Skill bundle this runtime is allowed to own.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentSkillTarget {
    HerdrMcp,
    Herdr,
}

impl AgentSkillTarget {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HerdrMcp => "herdr-mcp",
            Self::Herdr => "herdr",
        }
    }
}

/// Which local-agent Skill bundles this runtime installs. Absent configuration
/// means the primary `herdr-mcp` bundle only; an explicit empty `targets` list
/// disables Skill installation entirely (`none`). `herdr` is a companion bundle
/// and requires `herdr-mcp` in the same selection.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentSkillConfig {
    pub targets: Vec<AgentSkillTarget>,
}

impl Default for AgentSkillConfig {
    fn default() -> Self {
        Self {
            targets: vec![AgentSkillTarget::HerdrMcp],
        }
    }
}

impl AgentSkillConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn is_enabled(&self) -> bool {
        !self.targets.is_empty()
    }

    pub fn selects(&self, target: AgentSkillTarget) -> bool {
        self.targets.contains(&target)
    }

    /// Reject a selection this runtime cannot realize instead of silently
    /// narrowing it: an unknown target fails at deserialization, a duplicate or
    /// a companion without its primary fails here before any file is touched.
    pub fn validate(&self) -> Result<(), String> {
        let mut seen = Vec::new();
        for target in &self.targets {
            if seen.contains(target) {
                return Err(format!(
                    "invalid_agent_skill_config: duplicate agent_skill.targets entry '{}'",
                    target.as_str()
                ));
            }
            seen.push(*target);
        }
        if self.selects(AgentSkillTarget::Herdr) && !self.selects(AgentSkillTarget::HerdrMcp) {
            return Err(
                "invalid_agent_skill_config: agent_skill.targets must include 'herdr-mcp' when 'herdr' is selected; use an explicit empty list to disable Skill installation"
                    .to_owned(),
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TailnetConfig {
    pub enabled: bool,
    pub port: u16,
    /// Optional explicit bind address. When specified, it must be a Tailscale
    /// CGNAT IPv4 address (`100.64.0.0/10`); wildcard (`0.0.0.0`, `::`),
    /// loopback, RFC1918, public, and IPv6 addresses are rejected fail-closed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind_address: Option<String>,
}

impl Default for TailnetConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_TAILNET_PORT,
            bind_address: None,
        }
    }
}

impl TailnetConfig {
    pub fn is_default(&self) -> bool {
        !self.enabled && self.port == DEFAULT_TAILNET_PORT && self.bind_address.is_none()
    }

    /// Enforce tailnet configuration invariants. Violations are hard startup
    /// rejections (`invalid_tailnet_config` / `tailnet_core_backend_unsupported`),
    /// distinct from transient `tailscaled` unavailability (DG-3).
    pub fn validate_for_runtime(
        &self,
        runtime_port: u16,
        runtime_backend: RuntimeBackend,
    ) -> Result<(), String> {
        if self.port == 0 {
            return Err(
                "invalid_tailnet_config: tailnet.port must be greater than zero".to_owned(),
            );
        }
        if let Some(addr) = self.bind_address.as_deref()
            && crate::tailnet_localapi::parse_tailnet_ipv4(addr).is_none()
        {
            return Err(format!(
                "invalid_tailnet_config: tailnet.bind_address '{addr}' must be a Tailscale IPv4 address in 100.64.0.0/10 (0.0.0.0, ::, loopback, LAN, public, and IPv6 addresses are prohibited)"
            ));
        }
        if self.enabled && self.port == runtime_port {
            return Err(format!(
                "invalid_tailnet_config: tailnet.port ({}) must differ from runtime.port ({runtime_port})",
                self.port
            ));
        }
        if self.enabled && runtime_backend == RuntimeBackend::HerdrCore {
            return Err(
                "tailnet_core_backend_unsupported: tailnet direct listener supports the TUI backend only"
                    .to_owned(),
            );
        }
        if self.enabled && runtime_backend == RuntimeBackend::None {
            return Err(
                "tailnet_none_backend_unsupported: tailnet direct listener supports the TUI backend only"
                    .to_owned(),
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalRemoteReadGrant {
    /// Allowed canonical object IDs on this endpoint, or `["*"]` to allow
    /// every object on this endpoint. Must be non-empty.
    ///
    /// Canonical forms (optional scheme prefix accepted):
    /// - `core`: `<address>` or `core:<address>` (e.g. `t7`)
    /// - `tui`: `<pane_id>` or `tui:<pane_id>` (e.g. `w1:p1`)
    /// - `tmux`: `%<N>` or `tmux:%<N>` (e.g. `%0`)
    /// - `rex`: `session:<id>/block:<id>` or `rex:session:<id>/block:<id>`
    pub objects: Vec<String>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum TerminalBackendKind {
    Core,
    Tui,
    Tmux,
    Rex,
    Pty,
}

#[derive(Debug, Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TerminalsConfig {
    /// Registered local tmux endpoints: alias -> absolute Unix socket path.
    /// Unregistered sockets are never enumerated.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tmux: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub tmux_write_opt_in: BTreeSet<String>,
    /// Registered local Rex endpoints: alias -> absolute Unix socket path.
    /// Unregistered sockets are never enumerated. One alias must never appear
    /// in both backends (enforced by validation).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rex: BTreeMap<String, String>,
    /// Config-declared endpoint/object allowlist for non-loopback (Edge/relay)
    /// callers of `herdr_mcp.terminal.{list,read,search}` (#1122 / B6).
    ///
    /// Empty by default (non-loopback callers are refused fail-closed with
    /// `local_loopback_required`). Terminal writes are never admitted by this
    /// allowlist and remain local-loopback-only.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub remote_read_allowlist: BTreeMap<String, TerminalRemoteReadGrant>,
    /// Optional explicit preference used only to disambiguate un-targeted
    /// `herdr_mcp.terminal.run` when >=2 external backends are eligible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_run_backend: Option<String>,
}

impl TerminalsConfig {
    pub fn is_empty(&self) -> bool {
        self.tmux.is_empty()
            && self.tmux_write_opt_in.is_empty()
            && self.rex.is_empty()
            && self.remote_read_allowlist.is_empty()
            && self.default_run_backend.is_none()
    }
}

#[derive(Debug, Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SemanticConfig {
    pub routes: Vec<SemanticRouteConfig>,
}

#[derive(Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SemanticRouteConfig {
    pub name: String,
    pub protocol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Per-route request budget (requests per 1s window). Absent or non-positive
    /// means the default in `semantic.rs`. Mirrors the Worker secret field of
    /// the same name in `edge/cloudflare/src/semantic-proxy.ts`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_requests_per_second: Option<u32>,
    /// Per-route token budget (estimated tokens per 1s window). Absent or
    /// non-positive means the default in `semantic.rs`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens_per_second: Option<u32>,
}

impl SemanticRouteConfig {
    /// Typed decision protocols (`decision` / `decision-vercel`) are retired:
    /// existing configs still load and save verbatim, while runtime execution
    /// ignores them and status reports them as retired.
    pub fn is_retired_protocol(&self) -> bool {
        matches!(self.protocol.as_str(), "decision" | "decision-vercel")
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum ReadOnlyConfigSource {
    Absent,
    Json,
    Legacy,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct JsonConfigInput {
    runtime: JsonRuntimeInput,
    dev: JsonDevInput,
    update: JsonUpdateInput,
    edge: JsonEdgeInput,
    semantic: SemanticConfig,
    agent_skill: AgentSkillConfig,
    terminals: TerminalsConfig,
    tailnet: JsonTailnetInput,
    workspace_roots: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct JsonTailnetInput {
    enabled: Option<bool>,
    port: Option<u16>,
    bind_address: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct JsonRuntimeInput {
    port: Option<u16>,
    backend: Option<RuntimeBackend>,
    herdr_core_socket: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct JsonDevInput {
    port: Option<u16>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct JsonUpdateInput {
    channel: Option<UpdateChannel>,
    check: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct JsonEdgeInput {
    public_origin: Option<String>,
    link_upstream_origin: Option<String>,
    device_id: Option<String>,
}

#[derive(Serialize)]
struct JsonConfigOutput<'a> {
    runtime: JsonRuntimeOutput<'a>,
    dev: JsonDevOutput,
    update: JsonUpdateOutput,
    edge: JsonEdgeOutput<'a>,
    semantic: &'a SemanticConfig,
    #[serde(skip_serializing_if = "AgentSkillConfig::is_default")]
    agent_skill: &'a AgentSkillConfig,
    #[serde(skip_serializing_if = "TerminalsConfig::is_empty")]
    terminals: &'a TerminalsConfig,
    #[serde(skip_serializing_if = "TailnetConfig::is_default")]
    tailnet: &'a TailnetConfig,
    #[serde(skip_serializing_if = "slice_is_empty")]
    workspace_roots: &'a [String],
}

fn slice_is_empty(values: &[String]) -> bool {
    values.is_empty()
}

#[derive(Serialize)]
struct JsonRuntimeOutput<'a> {
    port: u16,
    #[serde(skip_serializing_if = "RuntimeBackend::is_default_tui")]
    backend: RuntimeBackend,
    #[serde(skip_serializing_if = "Option::is_none")]
    herdr_core_socket: Option<&'a str>,
}

#[derive(Serialize)]
struct JsonDevOutput {
    port: u16,
}

#[derive(Serialize)]
struct JsonUpdateOutput {
    channel: UpdateChannel,
    check: bool,
}

#[derive(Serialize)]
struct JsonEdgeOutput<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    public_origin: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    link_upstream_origin: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    device_id: Option<&'a str>,
}

impl std::fmt::Debug for SemanticRouteConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SemanticRouteConfig")
            .field("name", &self.name)
            .field("protocol", &self.protocol)
            .field("url", &self.url)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            runtime_port: DEFAULT_RUNTIME_PORT,
            runtime_backend: RuntimeBackend::Tui,
            runtime_herdr_core_socket: None,
            dev_port: DEFAULT_DEV_PORT,
            update_channel: UpdateChannel::Stable,
            update_check: true,
            edge_public_origin: None,
            edge_link_upstream_origin: None,
            edge_device_id: None,
            semantic: SemanticConfig::default(),
            agent_skill: AgentSkillConfig::default(),
            terminals: TerminalsConfig::default(),
            tailnet: TailnetConfig::default(),
            workspace_roots: Vec::new(),
        }
    }
}

/// Read a configuration file without treating a dangling link as an absent file.
/// Metadata checks are separate from the read and cannot form an atomic snapshot.
fn read_optional_config(path: &Path, label: &str) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            for (index, component) in path.ancestors().enumerate() {
                match fs::symlink_metadata(component) {
                    Ok(_) if index == 0 => {
                        return Err(format!(
                            "cannot read {label} {}: entry exists but its target was not found",
                            path.display()
                        ));
                    }
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        fs::metadata(component).map_err(|error| {
                            format!(
                                "cannot read {label} {}: path component {}: {error}",
                                path.display(),
                                component.display()
                            )
                        })?;
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(format!("cannot read {label} {}: {error}", path.display()));
                    }
                }
            }
            Ok(None)
        }
        Err(error) => Err(format!("cannot read {label} {}: {error}", path.display())),
    }
}

impl Config {
    /// Defaults used when config.json is absent. Alpha/prerelease binaries keep
    /// dogfood on `preview` so discovery still sees current GitHub alphas.
    #[allow(dead_code)]
    pub fn missing_file_default() -> Self {
        Self::missing_file_default_for_instance(&InstanceId::default_instance())
    }

    pub fn missing_file_default_for_instance(instance: &InstanceId) -> Self {
        let mut config = Self {
            runtime_port: instance.default_port(),
            ..Self::default()
        };
        if binary_is_prerelease() {
            config.update_channel = UpdateChannel::Preview;
        }
        config
    }

    /// Defaults for a newly written config file: selects `tui` when a local
    /// `herdr` executable is available, otherwise `none`. Pure/side-effect-free.
    pub fn fresh_default_for_instance(instance: &InstanceId, herdr_present: bool) -> Self {
        let mut config = Self::missing_file_default_for_instance(instance);
        config.runtime_backend = if herdr_present {
            RuntimeBackend::Tui
        } else {
            RuntimeBackend::None
        };
        config
    }

    /// Side-effect-free fresh-config initialization probing `workstation::find_herdr_executable`.
    pub fn fresh_install_default_for_instance(instance: &InstanceId) -> Self {
        Self::fresh_default_for_instance(
            instance,
            crate::workstation::find_herdr_executable().is_some(),
        )
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        Self::load_for_instance(path, &InstanceId::default_instance())
    }

    /// `runtime.port` only when the instance config file spells it out, or
    /// `None` when the file is absent (or omits the key). `load_for_instance`
    /// always fills the instance default, so an entrypoint that must keep its
    /// own fallback when the port was never configured (`candidate`: `8873`)
    /// reads presence here instead of a fully defaulted value. A legacy
    /// `config.toml` is not consulted: `load_for_instance` migrates it and the
    /// migrated `config.json` states the port explicitly from then on.
    pub fn explicit_runtime_port(path: &Path) -> Result<Option<u16>, String> {
        let Some(content) = read_optional_config(path, "config")? else {
            return Ok(None);
        };
        let input: JsonConfigInput = serde_json::from_str(&content)
            .map_err(|error| format!("invalid config {}: invalid JSON: {error}", path.display()))?;
        match input.runtime.port {
            Some(0) => Err("runtime.port must be greater than zero".to_owned()),
            port => Ok(port),
        }
    }

    /// Read the same formats and defaults as `load_for_instance`, without migrating
    /// legacy configuration. The source records which file supplied it.
    pub(crate) fn read_only_for_instance(
        path: &Path,
        instance: &InstanceId,
    ) -> Result<(Self, ReadOnlyConfigSource), String> {
        match read_optional_config(path, "config")? {
            Some(content) => parse_json(&content, instance)
                .map(|config| (config, ReadOnlyConfigSource::Json))
                .map_err(|error| format!("invalid config {}: {error}", path.display())),
            None => {
                let legacy_path = path.with_file_name("config.toml");
                match read_optional_config(&legacy_path, "legacy config")? {
                    Some(content) => parse_legacy_toml(&content, instance)
                        .map(|config| (config, ReadOnlyConfigSource::Legacy))
                        .map_err(|error| {
                            format!("invalid legacy config {}: {error}", legacy_path.display())
                        }),
                    None => Ok((
                        Self::missing_file_default_for_instance(instance),
                        ReadOnlyConfigSource::Absent,
                    )),
                }
            }
        }
    }

    /// Parse JSON config contents for `instance` without touching the filesystem or migrating
    /// legacy `config.toml`.
    ///
    /// Only the macOS edge-CAS initialiser (`updater::edge_cas`) parses config this way;
    /// every other caller goes through `read_only_for_instance`/`load_for_instance`.
    #[cfg(target_os = "macos")]
    pub(crate) fn parse_json_for_instance(
        content: &str,
        instance: &InstanceId,
    ) -> Result<Self, String> {
        parse_json(content, instance)
    }

    pub fn load_for_instance(path: &Path, instance: &InstanceId) -> Result<Self, String> {
        let content = match fs::read_to_string(path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let legacy_path = path.with_file_name("config.toml");
                let legacy = match fs::read_to_string(&legacy_path) {
                    Ok(content) => Some(content),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => {
                        return Err(format!(
                            "cannot read legacy config {}: {error}",
                            legacy_path.display()
                        ));
                    }
                };
                let Some(legacy) = legacy else {
                    return Ok(Self::missing_file_default_for_instance(instance));
                };
                let config = parse_legacy_toml(&legacy, instance).map_err(|error| {
                    format!("invalid legacy config {}: {error}", legacy_path.display())
                })?;
                write_json_config(path, &config)?;
                // Keep the released 0.4.x `config.toml` in place. A schema-5
                // Runtime (the v0.4.x service that stays authoritative until a
                // major migration commits, and the source restored by
                // `update major-rollback`) reads only this file for its Edge
                // origin, device id, Link upstream, update channel and ports.
                // Renaming it on first 1.x load silently reset those settings
                // on every failed or rolled-back 0.4.x -> 1.x upgrade. 1.x
                // prefers `config.json` once it exists, so the legacy file is
                // never re-migrated or treated as authoritative by 1.x.
                return Ok(config);
            }
            Err(error) => return Err(format!("cannot read config {}: {error}", path.display())),
        };
        parse_json(&content, instance)
            .map_err(|error| format!("invalid config {}: {error}", path.display()))
    }

    pub fn render(&self) -> String {
        let output = JsonConfigOutput {
            runtime: JsonRuntimeOutput {
                port: self.runtime_port,
                backend: self.runtime_backend,
                herdr_core_socket: self.runtime_herdr_core_socket.as_deref(),
            },
            dev: JsonDevOutput {
                port: self.dev_port,
            },
            update: JsonUpdateOutput {
                channel: self.update_channel,
                check: self.update_check,
            },
            edge: JsonEdgeOutput {
                public_origin: self.edge_public_origin.as_deref(),
                link_upstream_origin: self.edge_link_upstream_origin.as_deref(),
                device_id: self.edge_device_id.as_deref(),
            },
            semantic: &self.semantic,
            agent_skill: &self.agent_skill,
            terminals: &self.terminals,
            tailnet: &self.tailnet,
            workspace_roots: &self.workspace_roots,
        };
        let mut rendered = serde_json::to_string_pretty(&output)
            .expect("serializing herdr-mcp config cannot fail");
        rendered.push('\n');
        rendered
    }

    pub fn render_redacted(&self) -> String {
        let mut redacted = self.clone();
        for route in &mut redacted.semantic.routes {
            if route.api_key.is_some() {
                route.api_key = Some("[REDACTED]".to_owned());
            }
        }
        redacted.render()
    }

    /// Persists the config through the same atomic path as every other writer:
    /// validation first, then a `0o600` same-directory temporary file renamed
    /// over the target. A crash, a failed validation, or a full disk therefore
    /// never leaves a truncated or world-readable `config.json` behind, and an
    /// existing valid file is never destroyed by a rejected update.
    pub(crate) fn save(&self, path: &Path) -> Result<(), String> {
        validate_config(self)?;
        write_json_config(path, self)
    }

    pub fn set_edge_public_origin(&mut self, origin: &str) -> Result<(), String> {
        self.edge_public_origin = Some(normalize_edge_public_origin(origin)?);
        Ok(())
    }

    pub fn set_edge_link_upstream_origin(&mut self, origin: &str) -> Result<(), String> {
        self.edge_link_upstream_origin = Some(normalize_edge_origin_field(
            origin,
            "edge.link_upstream_origin",
        )?);
        Ok(())
    }

    pub fn set_edge_device_id(&mut self, device_id: &str) -> Result<(), String> {
        self.edge_device_id = Some(normalize_device_id(device_id)?);
        Ok(())
    }

    pub fn edge_link_keychain_service(&self) -> Option<String> {
        self.edge_device_id
            .as_ref()
            .map(|device_id| format!("herdr-edge-link-{device_id}"))
    }

    /// The effective origin used by the Link transport (prefers explicit
    /// `link_upstream_origin`, falling back to `public_origin`).
    pub fn link_upstream_origin(&self) -> Option<&str> {
        self.edge_link_upstream_origin
            .as_deref()
            .or(self.edge_public_origin.as_deref())
    }

    pub fn edge_ws_url(&self) -> Result<Option<String>, String> {
        let Some(origin) = self.link_upstream_origin() else {
            return Ok(None);
        };
        let mut url =
            Url::parse(origin).map_err(|error| format!("invalid edge upstream origin: {error}"))?;
        url.set_scheme("wss")
            .map_err(|_| "edge upstream origin must use https://".to_owned())?;
        url.set_path("/ws");
        url.set_query(None);
        url.set_fragment(None);
        Ok(Some(url.to_string()))
    }
}

fn parse_json(content: &str, instance: &InstanceId) -> Result<Config, String> {
    let input: JsonConfigInput =
        serde_json::from_str(content).map_err(|error| format!("invalid JSON: {error}"))?;
    let mut config = Config::missing_file_default_for_instance(instance);
    if let Some(port) = input.runtime.port {
        if port == 0 {
            return Err("runtime.port must be greater than zero".to_owned());
        }
        config.runtime_port = port;
    }
    if let Some(backend) = input.runtime.backend {
        config.runtime_backend = backend;
    }
    if let Some(socket) = input.runtime.herdr_core_socket {
        let trimmed = socket.trim();
        if trimmed.is_empty() {
            return Err("runtime.herdr_core_socket cannot be empty".to_owned());
        }
        config.runtime_herdr_core_socket = Some(trimmed.to_owned());
    }
    if let Some(port) = input.dev.port {
        if port == 0 {
            return Err("dev.port must be greater than zero".to_owned());
        }
        config.dev_port = port;
    }
    if let Some(channel) = input.update.channel {
        config.update_channel = channel;
    }
    if let Some(check) = input.update.check {
        config.update_check = check;
    }
    if let Some(origin) = input.edge.public_origin {
        config.edge_public_origin = Some(normalize_edge_public_origin(&origin)?);
    }
    if let Some(origin) = input.edge.link_upstream_origin {
        config.edge_link_upstream_origin = Some(normalize_edge_origin_field(
            &origin,
            "edge.link_upstream_origin",
        )?);
    }
    if let Some(device_id) = input.edge.device_id {
        config.edge_device_id = Some(normalize_device_id(&device_id)?);
    }
    config.semantic = input.semantic;
    config.agent_skill = input.agent_skill;
    config.terminals = input.terminals;
    config.workspace_roots = input.workspace_roots;
    if let Some(enabled) = input.tailnet.enabled {
        config.tailnet.enabled = enabled;
    }
    if let Some(port) = input.tailnet.port {
        if port == 0 {
            return Err(
                "invalid_tailnet_config: tailnet.port must be greater than zero".to_owned(),
            );
        }
        if port == config.runtime_port {
            return Err(format!(
                "invalid_tailnet_config: tailnet.port ({port}) must differ from runtime.port ({})",
                config.runtime_port
            ));
        }
        config.tailnet.port = port;
    }
    if let Some(bind_address) = input.tailnet.bind_address {
        config.tailnet.bind_address = Some(bind_address.trim().to_owned());
    }
    validate_config(&config)?;
    Ok(config)
}

/// A same-directory temporary path for `path`.
///
/// The suffix carries the process id and a per-process counter so two writers
/// (or two threads) never share one temporary file, and the temporary stays in
/// the target directory so `rename(2)` stays atomic on the same filesystem. A
/// target without an extension keeps its whole name, so `config` never turns
/// into a stray `config.tmp` that would collide with an unrelated file.
fn temporary_config_path(path: &Path) -> PathBuf {
    use std::ffi::OsString;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let unique = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let mut name = path
        .file_name()
        .map(OsString::from)
        .unwrap_or_else(|| OsString::from("config.json"));
    name.push(format!(".tmp-{}-{unique}", std::process::id()));
    path.with_file_name(name)
}

/// Writes `bytes` to a freshly created `0o600` file and flushes it to disk.
fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write as _;

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| format!("cannot create temporary config {}: {error}", path.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| {
            format!(
                "cannot persist temporary config {}: {error}",
                path.display()
            )
        })
}

fn write_json_config(path: &Path, config: &Config) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "cannot create config directory {}: {error}",
                parent.display()
            )
        })?;
    }
    let rendered = config.render();
    let temp = temporary_config_path(path);
    if let Err(error) = write_private_file(&temp, rendered.as_bytes()) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    fs::rename(&temp, path).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!("cannot activate config {}: {error}", path.display())
    })
}

fn parse_legacy_toml(content: &str, instance: &InstanceId) -> Result<Config, String> {
    let mut config = Config::missing_file_default_for_instance(instance);
    let mut section = "";

    for (index, raw_line) in content.lines().enumerate() {
        let line_number = index + 1;
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("[[") && line.ends_with("]]") {
            let section = line[2..line.len() - 2].trim();
            return Err(format!(
                "line {line_number}: unknown array section [[{section}]]"
            ));
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim();
            match section {
                "runtime" | "dev" | "update" | "edge" => continue,
                _ => return Err(format!("line {line_number}: unknown section [{section}]")),
            }
        }

        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| format!("line {line_number}: expected key = value"))?;
        let key = key.trim();
        let value = value.trim();

        match (section, key) {
            ("runtime", "port") => config.runtime_port = parse_port(value, line_number)?,
            ("dev", "port") => config.dev_port = parse_port(value, line_number)?,
            ("update", "channel") => {
                config.update_channel = match unquote(value) {
                    "stable" => UpdateChannel::Stable,
                    "preview" => UpdateChannel::Preview,
                    other => {
                        return Err(format!(
                            "line {line_number}: update.channel must be stable or preview, got '{other}'"
                        ));
                    }
                }
            }
            ("update", "check") => {
                config.update_check = match value {
                    "true" => true,
                    "false" => false,
                    _ => {
                        return Err(format!(
                            "line {line_number}: update.check must be true or false"
                        ));
                    }
                }
            }
            ("edge", "public_origin") => {
                config.edge_public_origin = Some(normalize_edge_public_origin(unquote(value))?)
            }
            ("edge", "link_upstream_origin") => {
                config.edge_link_upstream_origin = Some(normalize_edge_origin_field(
                    unquote(value),
                    "edge.link_upstream_origin",
                )?)
            }
            ("edge", "device_id") => {
                config.edge_device_id = Some(normalize_device_id(unquote(value))?)
            }
            ("", _) => return Err(format!("line {line_number}: keys must be inside a section")),
            _ => return Err(format!("line {line_number}: unknown key {section}.{key}")),
        }
    }

    validate_config(&config)?;
    Ok(config)
}

fn validate_config(config: &Config) -> Result<(), String> {
    let mut route_names = std::collections::BTreeSet::new();
    for route in &config.semantic.routes {
        validate_semantic_route_name(&route.name, 0)?;
        if !route_names.insert(route.name.as_str()) {
            return Err(format!("duplicate semantic route '{}'", route.name));
        }
        if !matches!(
            route.protocol.as_str(),
            "decision" | "decision-vercel" | "openai-chat"
        ) || route.url.is_none()
            || route.model.is_none()
            || route.api_key.is_none()
        {
            return Err(format!(
                "semantic.route.{} must define valid protocol, url, model, and api_key",
                route.name
            ));
        }
    }
    config.agent_skill.validate()?;
    for (alias, socket_path) in &config.terminals.tmux {
        validate_terminal_endpoint_alias(alias, "terminals.tmux")?;
        validate_terminal_socket_path(alias, socket_path, "terminals.tmux")?;
    }
    for (alias, socket_path) in &config.terminals.rex {
        validate_terminal_endpoint_alias(alias, "terminals.rex")?;
        validate_terminal_socket_path(alias, socket_path, "terminals.rex")?;
        // One alias must never name endpoints on both backends: every read
        // route would become ambiguous and a silent cross-backend mismatch.
        if config.terminals.tmux.contains_key(alias) {
            return Err(format!(
                "terminal endpoint alias '{alias}' is registered in both terminals.tmux and terminals.rex; aliases must be unique across backends"
            ));
        }
    }
    validate_terminal_remote_read_allowlist(&config.terminals)?;
    if let Some(default_run_backend) = config.terminals.default_run_backend.as_deref() {
        parse_default_run_backend(default_run_backend)?;
    }
    config
        .tailnet
        .validate_for_runtime(config.runtime_port, config.runtime_backend)?;
    if !config.workspace_roots.is_empty() {
        crate::projects::validate_workspace_roots(&config.workspace_roots)?;
    }
    Ok(())
}

pub(crate) const TERMINAL_REMOTE_ALLOWLIST_MAX_OBJECTS: usize = 256;

pub(crate) fn resolve_remote_allowlist_backend_kind(
    terminals: &TerminalsConfig,
    alias: &str,
) -> Result<TerminalBackendKind, String> {
    let in_core = alias == crate::core_terminal::CORE_BUILTIN_ALIAS;
    let in_tui = alias == crate::tui_terminal::TUI_BUILTIN_ALIAS;
    let in_tmux = terminals.tmux.contains_key(alias);
    let in_rex = terminals.rex.contains_key(alias);
    let matches =
        usize::from(in_core) + usize::from(in_tui) + usize::from(in_tmux) + usize::from(in_rex);
    if matches == 0 {
        return Err(format!(
            "terminals.remote_read_allowlist endpoint '{alias}' is not a built-in ('core'/'tui') or registered tmux/rex endpoint"
        ));
    }
    if matches > 1 {
        return Err(format!(
            "terminals.remote_read_allowlist endpoint '{alias}' is ambiguous across multiple backends"
        ));
    }
    if in_core {
        Ok(TerminalBackendKind::Core)
    } else if in_tui {
        Ok(TerminalBackendKind::Tui)
    } else if in_tmux {
        Ok(TerminalBackendKind::Tmux)
    } else {
        Ok(TerminalBackendKind::Rex)
    }
}

pub(crate) fn normalize_remote_allowlist_object_id(
    kind: TerminalBackendKind,
    alias: &str,
    raw: &str,
) -> Result<String, String> {
    if raw.is_empty() || raw.len() > 256 || raw.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(format!(
            "terminals.remote_read_allowlist.{alias} object entry '{raw}' must be 1..=256 bytes without whitespace or control characters"
        ));
    }
    match kind {
        TerminalBackendKind::Core => {
            let stripped = raw.strip_prefix("core:").unwrap_or(raw);
            crate::core_terminal::parse_core_target(&format!("core:{stripped}")).map_err(|err| {
                format!(
                    "terminals.remote_read_allowlist.{alias} invalid core object '{raw}': {}",
                    err.message
                )
            })
        }
        TerminalBackendKind::Tui => {
            let stripped = raw.strip_prefix("tui:").unwrap_or(raw);
            crate::tui_terminal::parse_tui_target(&format!("tui:{stripped}")).map_err(|err| {
                format!(
                    "terminals.remote_read_allowlist.{alias} invalid tui object '{raw}': {}",
                    err.message
                )
            })
        }
        TerminalBackendKind::Tmux => {
            let stripped = raw.strip_prefix("tmux:").unwrap_or(raw);
            let Some(digits) = stripped.strip_prefix('%') else {
                return Err(format!(
                    "terminals.remote_read_allowlist.{alias} tmux object '{raw}' must be a canonical pane id ('%<N>' or 'tmux:%<N>')"
                ));
            };
            if digits.is_empty() || digits.len() > 20 || !digits.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(format!(
                    "terminals.remote_read_allowlist.{alias} tmux object '{raw}' must be a canonical pane id ('%<N>' or 'tmux:%<N>')"
                ));
            }
            Ok(stripped.to_owned())
        }
        TerminalBackendKind::Rex => {
            let stripped = raw.strip_prefix("rex:").unwrap_or(raw);
            match crate::rex_terminal::parse_rex_target_selector(&format!("rex:{stripped}")) {
                Ok(crate::rex_terminal::RexTargetSelector::CanonicalBlock {
                    session_id,
                    block_id,
                }) => Ok(format!("{session_id}/{block_id}")),
                Ok(_) => Err(format!(
                    "terminals.remote_read_allowlist.{alias} rex object '{raw}' must be a canonical block id ('session:<id>/block:<id>' or 'rex:session:<id>/block:<id>')"
                )),
                Err(err) => Err(format!(
                    "terminals.remote_read_allowlist.{alias} invalid rex object '{raw}': {}",
                    err.message
                )),
            }
        }
        TerminalBackendKind::Pty => Err("built-in PTY is local only".to_owned()),
    }
}

fn validate_terminal_remote_read_allowlist(terminals: &TerminalsConfig) -> Result<(), String> {
    for (alias, grant) in &terminals.remote_read_allowlist {
        validate_terminal_endpoint_alias(alias, "terminals.remote_read_allowlist")?;
        let kind = resolve_remote_allowlist_backend_kind(terminals, alias)?;
        if grant.objects.is_empty() {
            return Err(format!(
                "terminals.remote_read_allowlist.{alias}.objects must not be empty; declare canonical object ids or ['*']"
            ));
        }
        if grant.objects.len() > TERMINAL_REMOTE_ALLOWLIST_MAX_OBJECTS {
            return Err(format!(
                "terminals.remote_read_allowlist.{alias}.objects exceeds {TERMINAL_REMOTE_ALLOWLIST_MAX_OBJECTS} entries"
            ));
        }
        let has_wildcard = grant.objects.iter().any(|entry| entry == "*");
        if has_wildcard {
            if grant.objects.len() > 1 {
                return Err(format!(
                    "terminals.remote_read_allowlist.{alias}.objects wildcard '*' must be the sole entry"
                ));
            }
            continue;
        }
        let mut seen = std::collections::BTreeSet::new();
        for entry in &grant.objects {
            let normalized = normalize_remote_allowlist_object_id(kind, alias, entry)?;
            if !seen.insert(normalized) {
                return Err(format!(
                    "terminals.remote_read_allowlist.{alias}.objects contains duplicate object '{entry}'"
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn parse_default_run_backend(
    raw: &str,
) -> Result<(TerminalBackendKind, Option<&str>), String> {
    if raw.is_empty() || raw.len() > 128 || raw.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(
            "terminals.default_run_backend must be 1..=128 bytes without whitespace or control characters"
                .to_owned(),
        );
    }
    match raw {
        "core" | "core:core" => Ok((TerminalBackendKind::Core, Some("core"))),
        "tui" | "tui:tui" => Ok((TerminalBackendKind::Tui, Some("tui"))),
        "rex" => Ok((TerminalBackendKind::Rex, None)),
        "tmux" => Ok((TerminalBackendKind::Tmux, None)),
        _ => {
            if let Some(alias) = raw.strip_prefix("rex:") {
                validate_terminal_endpoint_alias(alias, "terminals.default_run_backend")?;
                return Ok((TerminalBackendKind::Rex, Some(alias)));
            }
            if let Some(alias) = raw.strip_prefix("tmux:") {
                validate_terminal_endpoint_alias(alias, "terminals.default_run_backend")?;
                return Ok((TerminalBackendKind::Tmux, Some(alias)));
            }
            Err(format!(
                "terminals.default_run_backend '{raw}' must be 'core', 'tui', 'rex', 'tmux', 'rex:<alias>', or 'tmux:<alias>'"
            ))
        }
    }
}

pub(crate) fn validate_terminal_endpoint_alias(alias: &str, namespace: &str) -> Result<(), String> {
    let mut bytes = alias.bytes();
    let Some(first) = bytes.next() else {
        return Err(format!("{namespace} alias must not be empty"));
    };
    if alias.len() > 64
        || !first.is_ascii_alphanumeric()
        || !bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        || alias.eq_ignore_ascii_case("all")
    {
        return Err(format!(
            "{namespace} alias '{alias}' must start with an ASCII letter/digit, use only letters, digits, '_' or '-' (max 64 chars), and not be 'all'"
        ));
    }
    Ok(())
}

fn validate_terminal_socket_path(
    alias: &str,
    socket_path: &str,
    namespace: &str,
) -> Result<(), String> {
    if socket_path.is_empty()
        || socket_path.len() > 1024
        || socket_path.chars().any(char::is_control)
    {
        return Err(format!(
            "{namespace}.{alias} socket path must be non-empty, <= 1024 bytes, and control-free"
        ));
    }
    let path = Path::new(socket_path);
    if !path.is_absolute() {
        // `ssh://`/`tcp://`/`ws://`-style endpoint strings are never absolute
        // local paths, so this one check also refuses non-local transports.
        return Err(format!(
            "{namespace}.{alias} socket path must be an absolute local Unix socket path (remote transports such as ssh/tcp/ws are unsupported)"
        ));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(format!(
            "{namespace}.{alias} socket path must not contain '..'"
        ));
    }
    Ok(())
}

fn validate_semantic_route_name(value: &str, line_number: usize) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(if line_number == 0 {
            "semantic route name must use only letters, digits, '_' or '-'".to_owned()
        } else {
            format!(
                "line {line_number}: semantic route name must use only letters, digits, '_' or '-'"
            )
        });
    }
    Ok(())
}

fn normalize_edge_origin_field(value: &str, field_name: &str) -> Result<String, String> {
    let mut url = Url::parse(value).map_err(|error| format!("{field_name} is invalid: {error}"))?;
    if url.scheme() != "https" {
        return Err(format!("{field_name} must use https://"));
    }
    if url.host_str().is_none() {
        return Err(format!("{field_name} must include a host"));
    }
    if url.username() != "" || url.password().is_some() {
        return Err(format!("{field_name} must not include credentials"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(format!("{field_name} must not include query or fragment"));
    }
    if url.path() != "/" && !url.path().is_empty() {
        return Err(format!("{field_name} must not include a path"));
    }
    url.set_path("");
    Ok(url.to_string().trim_end_matches('/').to_owned())
}

fn normalize_edge_public_origin(value: &str) -> Result<String, String> {
    normalize_edge_origin_field(value, "edge.public_origin")
}

pub fn normalize_device_id(value: &str) -> Result<String, String> {
    let value = value.trim();
    let suffix = value
        .strip_prefix("dev_")
        .or_else(|| value.strip_prefix("DEV_"))
        .ok_or_else(|| "edge.device_id must start with dev_".to_owned())?
        .to_ascii_uppercase();
    if suffix.len() != 26 {
        return Err("edge.device_id must contain one canonical 26-character ULID".to_owned());
    }
    let first = suffix
        .chars()
        .next()
        .ok_or_else(|| "edge.device_id is empty".to_owned())?;
    if !(('0'..='7').contains(&first)) {
        return Err("edge.device_id ULID must begin with 0-7".to_owned());
    }
    const CROCKFORD: &str = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    if !suffix.chars().all(|ch| CROCKFORD.contains(ch)) {
        return Err("edge.device_id contains invalid ULID characters".to_owned());
    }
    Ok(format!("dev_{suffix}"))
}

fn parse_port(value: &str, line_number: usize) -> Result<u16, String> {
    let port = value
        .parse::<u16>()
        .map_err(|_| format!("line {line_number}: port must be an integer from 1 to 65535"))?;
    if port == 0 {
        return Err(format!(
            "line {line_number}: port must be greater than zero"
        ));
    }
    Ok(port)
}

fn unquote(value: &str) -> &str {
    value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(value)
}

fn strip_comment(line: &str) -> &str {
    let mut quoted = false;
    for (index, byte) in line.as_bytes().iter().enumerate() {
        match byte {
            b'"' => quoted = !quoted,
            b'#' if !quoted => return &line[..index],
            _ => {}
        }
    }
    line
}

fn binary_is_prerelease() -> bool {
    Version::parse(env!("CARGO_PKG_VERSION"))
        .map(|version| !version.pre.is_empty())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn parse(content: &str) -> Result<Config, String> {
        parse_legacy_toml(content, &InstanceId::default_instance())
    }

    #[test]
    fn defaults_are_product_defaults() {
        assert_eq!(Config::default().runtime_port, 8772);
        assert_eq!(Config::default().dev_port, 8872);
        assert_eq!(Config::default().update_channel, UpdateChannel::Stable);
        assert!(Config::default().update_check);
        assert_eq!(Config::default().edge_public_origin, None);
        assert_eq!(Config::default().edge_device_id, None);
    }

    #[cfg(unix)]
    #[test]
    fn read_only_config_rejects_dangling_links_without_migration() {
        use std::os::unix::fs::symlink;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "herdr-config-links-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        let modern = root.join("config.json");
        let legacy = root.join("config.toml");
        let instance = InstanceId::parse("uat").unwrap();

        let (default, source) = Config::read_only_for_instance(&modern, &instance).unwrap();
        assert_eq!(source, ReadOnlyConfigSource::Absent);
        assert_eq!(default.runtime_port, instance.default_port());
        let (_, missing_dir_source) =
            Config::read_only_for_instance(&root.join("absent-directory/config.json"), &instance)
                .unwrap();
        assert_eq!(missing_dir_source, ReadOnlyConfigSource::Absent);
        assert!(!root.join("absent-directory").exists());

        let legacy_text = "[runtime]\nport = 9000\n";
        fs::write(&legacy, legacy_text).unwrap();
        symlink(root.join("missing-json-target"), &modern).unwrap();
        assert!(
            Config::read_only_for_instance(&modern, &instance)
                .unwrap_err()
                .contains("cannot read config")
        );
        assert!(
            fs::symlink_metadata(&modern)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&legacy).unwrap(), legacy_text);
        fs::remove_file(&modern).unwrap();

        fs::remove_file(&legacy).unwrap();
        symlink(root.join("missing-legacy-target"), &legacy).unwrap();
        fs::write(&modern, "{}").unwrap();
        let (_, source) = Config::read_only_for_instance(&modern, &instance).unwrap();
        assert_eq!(source, ReadOnlyConfigSource::Json);
        fs::remove_file(&modern).unwrap();
        assert!(
            Config::read_only_for_instance(&modern, &instance)
                .unwrap_err()
                .contains("cannot read legacy config")
        );
        assert!(
            fs::symlink_metadata(&legacy)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        let dangling_parent = root.join("dangling-parent");
        symlink(root.join("missing-parent-target"), &dangling_parent).unwrap();
        assert!(
            Config::read_only_for_instance(&dangling_parent.join("config.json"), &instance)
                .unwrap_err()
                .contains("cannot read config")
        );
        assert!(!root.join("missing-parent-target").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn channel_accepts_versions_per_policy() {
        let stable = Version::parse("1.0.0").unwrap();
        let alpha = Version::parse("1.0.0-alpha.1").unwrap();
        assert!(UpdateChannel::Stable.accepts_version(&stable));
        assert!(!UpdateChannel::Stable.accepts_version(&alpha));
        assert!(UpdateChannel::Preview.accepts_version(&stable));
        assert!(UpdateChannel::Preview.accepts_version(&alpha));
    }

    #[test]
    fn missing_file_default_follows_binary_prerelease() {
        let missing = Config::missing_file_default();
        if binary_is_prerelease() {
            assert_eq!(missing.update_channel, UpdateChannel::Preview);
        } else {
            assert_eq!(missing.update_channel, UpdateChannel::Stable);
        }
    }

    #[test]
    fn parses_supported_legacy_config() {
        let config = parse(
            r#"
            [runtime]
            port = 9000

            [dev]
            port = 9001

            [update]
            channel = "preview"
            check = false

            [edge]
            public_origin = "https://herdr.example.com"
            device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
            "#,
        )
        .unwrap();

        assert_eq!(config.runtime_port, 9000);
        assert_eq!(config.dev_port, 9001);
        assert_eq!(config.update_channel, UpdateChannel::Preview);
        assert!(!config.update_check);
        assert_eq!(
            config.edge_public_origin.as_deref(),
            Some("https://herdr.example.com")
        );
        assert_eq!(config.edge_link_upstream_origin, None);
        assert_eq!(
            config.link_upstream_origin(),
            Some("https://herdr.example.com")
        );
        assert_eq!(
            config.edge_device_id.as_deref(),
            Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV")
        );
        assert!(config.semantic.routes.is_empty());
    }

    #[test]
    fn parses_distinct_link_upstream_origin() {
        let config = parse(
            r#"
            [edge]
            public_origin = "https://custom.example.com"
            link_upstream_origin = "https://backend.workers.dev"
            device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
            "#,
        )
        .unwrap();

        assert_eq!(
            config.edge_public_origin.as_deref(),
            Some("https://custom.example.com")
        );
        assert_eq!(
            config.edge_link_upstream_origin.as_deref(),
            Some("https://backend.workers.dev")
        );
        // Link upstream origin overrides public origin for Link socket target
        assert_eq!(
            config.link_upstream_origin(),
            Some("https://backend.workers.dev")
        );
        assert_eq!(
            config.edge_ws_url().unwrap().as_deref(),
            Some("wss://backend.workers.dev/ws")
        );
    }

    #[test]
    fn rejects_unknown_or_invalid_legacy_config() {
        assert!(parse("port = 1").is_err());
        assert!(parse("[runtime]\nport = 0").is_err());
        assert!(parse("[update]\nchannel = \"nightly\"").is_err());
        let public_err = parse("[edge]\npublic_origin = \"http://example.com\"").unwrap_err();
        assert!(public_err.contains("edge.public_origin must use https://"));
        let upstream_err =
            parse("[edge]\nlink_upstream_origin = \"http://example.com\"").unwrap_err();
        assert!(upstream_err.contains("edge.link_upstream_origin must use https://"));
        assert!(parse("[edge]\ndevice_id = \"dev_bad\"").is_err());
        assert!(parse("[unknown]\nvalue = 1").is_err());
        assert!(parse("[[semantic.route]]\nname = \"fast\"").is_err());
    }

    #[test]
    fn tmux_write_opt_in_defaults_empty_and_round_trips() {
        let socket_path = std::env::temp_dir().join("tmux-501").join("default");
        let with_opt_in = serde_json::json!({
            "terminals": {
                "tmux": {"default": socket_path},
                "tmux_write_opt_in": ["default"]
            }
        })
        .to_string();
        let config = parse_json(&with_opt_in, &InstanceId::default_instance()).unwrap();
        assert!(config.terminals.tmux_write_opt_in.contains("default"));
        let rendered = config.render();
        assert!(rendered.contains("tmux_write_opt_in"));

        let without_opt_in = serde_json::json!({
            "terminals": {
                "tmux": {"default": socket_path}
            }
        })
        .to_string();
        let legacy = parse_json(&without_opt_in, &InstanceId::default_instance()).unwrap();
        assert!(legacy.terminals.tmux_write_opt_in.is_empty());
    }

    #[test]
    fn rendered_config_round_trips() {
        let config = Config {
            runtime_port: 9000,
            runtime_backend: RuntimeBackend::Tui,
            runtime_herdr_core_socket: None,
            dev_port: 9001,
            update_channel: UpdateChannel::Preview,
            update_check: false,
            edge_public_origin: Some("https://herdr.example.com".to_owned()),
            edge_link_upstream_origin: Some("https://backend.workers.dev".to_owned()),
            edge_device_id: Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned()),
            semantic: SemanticConfig {
                routes: vec![SemanticRouteConfig {
                    name: "fast_a".to_owned(),
                    protocol: "decision".to_owned(),
                    url: Some("https://api.typesafe.ai/v1/systemone".to_owned()),
                    model: Some("jev-latest".to_owned()),
                    api_key: Some("test-key".to_owned()),
                    max_requests_per_second: None,
                    max_tokens_per_second: None,
                }],
            },
            agent_skill: AgentSkillConfig::default(),
            terminals: TerminalsConfig::default(),
            tailnet: TailnetConfig::default(),
            workspace_roots: Vec::new(),
        };
        assert_eq!(
            parse_json(&config.render(), &InstanceId::default_instance()).unwrap(),
            config
        );
    }

    #[test]
    fn agent_skill_config_defaults_to_primary_only_and_rejects_unsupported_selections() {
        let default_rendered = Config::default().render();
        assert!(
            !default_rendered.contains("\"agent_skill\""),
            "default agent Skill selection must stay absent so older deny_unknown_fields binaries still load the config: {default_rendered}"
        );
        assert!(
            AgentSkillConfig::default().is_enabled()
                && AgentSkillConfig::default().selects(AgentSkillTarget::HerdrMcp)
                && !AgentSkillConfig::default().selects(AgentSkillTarget::Herdr),
            "the default selection must install herdr-mcp only"
        );

        let opt_in = parse_json(
            r#"{"agent_skill":{"targets":["herdr-mcp","herdr"]}}"#,
            &InstanceId::default_instance(),
        )
        .unwrap();
        assert!(opt_in.agent_skill.selects(AgentSkillTarget::Herdr));
        assert!(opt_in.render().contains("\"agent_skill\""));
        assert_eq!(
            parse_json(&opt_in.render(), &InstanceId::default_instance()).unwrap(),
            opt_in,
            "an explicit selection must round trip"
        );

        let disabled = parse_json(
            r#"{"agent_skill":{"targets":[]}}"#,
            &InstanceId::default_instance(),
        )
        .unwrap();
        assert!(
            !disabled.agent_skill.is_enabled()
                && !disabled.agent_skill.selects(AgentSkillTarget::HerdrMcp),
            "an explicit empty target list must disable Skill installation"
        );
        assert_eq!(
            parse_json(&disabled.render(), &InstanceId::default_instance()).unwrap(),
            disabled,
            "the disabled selection must round trip instead of falling back to the default"
        );

        for corrupt in [
            r#"{"agent_skill":{"targets":["herdr"]}}"#,
            r#"{"agent_skill":{"targets":["herdr-mcp","herdr-mcp"]}}"#,
            r#"{"agent_skill":{"targets":["herdr-mcp","rex"]}}"#,
            r#"{"agent_skill":{"targets":"herdr-mcp"}}"#,
            r#"{"agent_skill":{"target":["herdr-mcp"]}}"#,
        ] {
            assert!(
                parse_json(corrupt, &InstanceId::default_instance()).is_err(),
                "corrupt agent_skill config must fail closed instead of defaulting: {corrupt}"
            );
        }
    }

    #[test]
    fn semantic_secret_is_redacted_from_human_output_and_debug() {
        let config = Config {
            semantic: SemanticConfig {
                routes: vec![SemanticRouteConfig {
                    name: "fast_a".to_owned(),
                    protocol: "decision".to_owned(),
                    url: Some("https://api.typesafe.ai/v1/systemone".to_owned()),
                    model: Some("jev-latest".to_owned()),
                    api_key: Some("super-secret-key".to_owned()),
                    max_requests_per_second: None,
                    max_tokens_per_second: None,
                }],
            },
            ..Config::default()
        };

        let rendered = config.render_redacted();
        assert!(rendered.contains("\"api_key\": \"[REDACTED]\""));
        assert!(!rendered.contains("super-secret-key"));

        let debug = format!("{config:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("super-secret-key"));
    }

    #[test]
    fn json_rejects_unknown_fields_and_invalid_route_protocols() {
        assert!(
            parse_json(
                r#"{"runtime":{"port":8772,"unknown":true}}"#,
                &InstanceId::default_instance()
            )
            .is_err()
        );
        assert!(parse_json(
            r#"{"semantic":{"routes":[{"name":"fast","protocol":"invalid","url":"https://example.com","model":"m","api_key":"k"}]}}"#,
            &InstanceId::default_instance()
        )
        .is_err());
        assert!(parse_json(
            r#"{"semantic":{"routes":[{"name":"fast","capability":"evaluate","protocol":"decision","url":"https://example.com","model":"m","api_key":"k"}]}}"#,
            &InstanceId::default_instance()
        )
        .is_err());
    }

    #[test]
    fn semantic_route_rate_budgets_are_optional_and_unknown_keys_still_fail() {
        let legacy = parse_json(
            r#"{"semantic":{"routes":[{"name":"fast","protocol":"decision","url":"https://example.com","model":"jev-2026-05-01","api_key":"k"}]}}"#,
            &InstanceId::default_instance(),
        )
        .unwrap();
        assert_eq!(legacy.semantic.routes[0].max_requests_per_second, None);
        assert_eq!(legacy.semantic.routes[0].max_tokens_per_second, None);
        // Absent budgets are not written back, so old config renders unchanged.
        assert!(!legacy.render().contains("max_requests_per_second"));

        let budgeted = parse_json(
            r#"{"semantic":{"routes":[{"name":"fast","protocol":"decision","url":"https://example.com","model":"jev-2026-05-01","api_key":"k","max_requests_per_second":12,"max_tokens_per_second":5000}]}}"#,
            &InstanceId::default_instance(),
        )
        .unwrap();
        assert_eq!(
            budgeted.semantic.routes[0].max_requests_per_second,
            Some(12)
        );
        assert_eq!(
            budgeted.semantic.routes[0].max_tokens_per_second,
            Some(5000)
        );

        assert!(parse_json(
            r#"{"semantic":{"routes":[{"name":"fast","protocol":"decision","url":"https://example.com","model":"jev-2026-05-01","api_key":"k","max_rps":5}]}}"#,
            &InstanceId::default_instance()
        )
        .is_err());
    }

    #[test]
    fn retired_decision_routes_load_and_round_trip_verbatim() {
        let raw = r#"{"semantic":{"routes":[{"name":"legacy-jev","protocol":"decision","url":"https://provider.example/v1/systemone","model":"jev-2026-05-01","api_key":"k1"},{"name":"legacy-vercel","protocol":"decision-vercel","url":"https://vercel.example/v1","model":"jev-v","api_key":"k2"},{"name":"chat","protocol":"openai-chat","url":"https://chat.example/v1/chat/completions","model":"chat-1","api_key":"k3"}]}}"#;
        let config = parse_json(raw, &InstanceId::default_instance()).unwrap();
        assert_eq!(config.semantic.routes.len(), 3);
        assert!(config.semantic.routes[0].is_retired_protocol());
        assert!(config.semantic.routes[1].is_retired_protocol());
        assert!(!config.semantic.routes[2].is_retired_protocol());
        assert_eq!(
            parse_json(&config.render(), &InstanceId::default_instance()).unwrap(),
            config
        );
    }

    #[test]
    fn load_migrates_legacy_toml_once_to_json() {
        let root = std::env::temp_dir().join(format!(
            "herdr-config-json-migration-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let json_path = root.join("config.json");
        let legacy_path = root.join("config.toml");
        let legacy_text = r#"[runtime]
port = 9000

[edge]
public_origin = "https://herdr.example.com"
device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
"#;
        fs::write(&legacy_path, legacy_text).unwrap();

        let config =
            Config::load_for_instance(&json_path, &InstanceId::default_instance()).unwrap();
        assert_eq!(config.runtime_port, 9000);
        assert_eq!(
            config.edge_device_id.as_deref(),
            Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV")
        );
        assert!(json_path.is_file());
        let migrated = fs::read_to_string(&json_path).unwrap();
        assert!(migrated.starts_with("{\n"));
        assert!(config.semantic.routes.is_empty());
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&json_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// A schema-5 v0.4.x Runtime reads only `config.toml`. The first 1.x load
    /// (a version probe, `major-apply`, a manually run `worker update`, or any
    /// other command) must never move or rewrite it, otherwise a failed or
    /// rolled-back major upgrade leaves the restored v0.4.x service without its
    /// Edge origin, device id, Link upstream and update channel.
    #[test]
    fn legacy_toml_survives_json_migration_byte_for_byte() {
        let root = std::env::temp_dir().join(format!(
            "herdr-config-legacy-preserved-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let json_path = root.join("config.json");
        let legacy_path = root.join("config.toml");
        let legacy_text = "[edge]\npublic_origin = \"https://herdr.example.com\"\n";
        fs::write(&legacy_path, legacy_text).unwrap();

        Config::load_for_instance(&json_path, &InstanceId::default_instance()).unwrap();
        // A second 1.x load reads the JSON file and still leaves TOML alone.
        Config::load_for_instance(&json_path, &InstanceId::default_instance()).unwrap();

        assert_eq!(fs::read_to_string(&legacy_path).unwrap(), legacy_text);
        assert!(!root.join("config.toml.migrated").exists());
        assert!(json_path.is_file());

        let _ = fs::remove_dir_all(&root);
    }

    fn unique_save_root(label: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "herdr-config-save-{label}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn temp_leftovers(root: &Path, target: &std::ffi::OsStr) -> Vec<String> {
        fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != target)
            .map(|name| name.to_string_lossy().to_string())
            .collect()
    }

    /// `Config::save` writes provider credentials (semantic `api_key`), so it
    /// must never expose a partially written or group-readable file, never
    /// leave a temporary behind, and never destroy a valid file when the new
    /// config is rejected.
    #[test]
    fn save_replaces_config_atomically_with_owner_only_permissions_and_no_leftovers() {
        let root = unique_save_root("atomic");
        let path = root.join("config.json");
        let instance = InstanceId::default_instance();

        let mut config = Config {
            runtime_port: 9101,
            ..Config::default()
        };
        config.save(&path).unwrap();
        assert_eq!(
            Config::load_for_instance(&path, &instance)
                .unwrap()
                .runtime_port,
            9101
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), config.render());
        assert!(
            temp_leftovers(&root, std::ffi::OsStr::new("config.json")).is_empty(),
            "a first save must not leave a temporary file"
        );

        // Overwriting an existing file replaces it entirely instead of
        // rewriting in place, so a concurrent reader never sees a truncated
        // config and no stale bytes survive a shorter render.
        config.runtime_port = 9102;
        config.save(&path).unwrap();
        assert_eq!(
            Config::load_for_instance(&path, &instance)
                .unwrap()
                .runtime_port,
            9102
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), config.render());
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600,
            "a config carrying an api_key must stay owner-only after a replace"
        );
        assert!(
            temp_leftovers(&root, std::ffi::OsStr::new("config.json")).is_empty(),
            "a replacing save must not leave a temporary file"
        );

        // A rejected config leaves the accepted file byte-for-byte intact.
        let before = fs::read_to_string(&path).unwrap();
        let mut invalid = Config::default();
        invalid
            .terminals
            .tmux
            .insert("all".to_owned(), "/tmp/herdr-tmux.sock".to_owned());
        let error = invalid.save(&path).unwrap_err();
        assert!(error.contains("'all'"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), before);

        // A target without an extension keeps its own name for the temporary
        // and still replaces atomically in the same directory.
        let extensionless_root = unique_save_root("atomic-extensionless");
        let extensionless = extensionless_root.join("config");
        config.save(&extensionless).unwrap();
        assert_eq!(fs::read_to_string(&extensionless).unwrap(), config.render());
        assert_eq!(
            fs::read_dir(&extensionless_root).unwrap().count(),
            1,
            "an extensionless target must not leave a temporary file"
        );

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&extensionless_root);
    }

    #[test]
    fn normalizes_device_id_case_without_accepting_ambiguous_ulid_chars() {
        assert_eq!(
            normalize_device_id("dev_01arz3ndektsv4rrffq69g5fav").unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
        );
        assert!(normalize_device_id("dev_01ARZ3NDEKTSV4RRFFQ69G5FAI").is_err());
        assert!(normalize_device_id("dev_81ARZ3NDEKTSV4RRFFQ69G5FAV").is_err());
    }

    #[test]
    fn runtime_backend_omits_default_tui_for_n_minus_1_rollback_and_persists_herdr_core() {
        let default_cfg = Config::default();
        let rendered_default = default_cfg.render();
        assert!(
            !rendered_default.contains("\"backend\""),
            "default tui config must omit runtime.backend so 1.1.x deny_unknown_fields rollback succeeds: {rendered_default}"
        );

        let hc_cfg = Config {
            runtime_backend: RuntimeBackend::HerdrCore,
            runtime_herdr_core_socket: Some("/tmp/hc-test/default.sock".to_owned()),
            ..Config::default()
        };
        let rendered_hc = hc_cfg.render();
        assert!(rendered_hc.contains("\"backend\": \"herdr-core\""));
        assert_eq!(
            parse_json(&rendered_hc, &InstanceId::default_instance()).unwrap(),
            hc_cfg
        );
        assert!(
            parse_json(
                r#"{"runtime":{"backend":"auto"}}"#,
                &InstanceId::default_instance()
            )
            .is_err(),
            "unknown runtime.backend must fail closed without fallback"
        );
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "tmux/rex Unix socket paths are Unix-only; Windows Path::is_absolute rejects /tmp/... (follow-up: gate or add Windows transport when supported)"
    )]
    fn terminals_tmux_config_round_trips_and_validates_aliases_and_absolute_sockets() {
        let default_rendered = Config::default().render();
        assert!(
            !default_rendered.contains("\"terminals\""),
            "empty terminals config must be omitted for rollback compatibility: {default_rendered}"
        );

        let mut cfg = Config::default();
        cfg.terminals
            .tmux
            .insert("work".to_owned(), "/tmp/tmux-work.sock".to_owned());
        let rendered = cfg.render();
        assert!(rendered.contains("\"terminals\""));
        assert_eq!(
            parse_json(&rendered, &InstanceId::default_instance()).unwrap(),
            cfg
        );

        for invalid in [
            r#"{"terminals":{"tmux":{"work":"relative/tmux.sock"}}}"#,
            r#"{"terminals":{"tmux":{"work":"/tmp/../etc/tmux.sock"}}}"#,
            r#"{"terminals":{"tmux":{"all":"/tmp/tmux.sock"}}}"#,
            r#"{"terminals":{"tmux":{"bad:alias":"/tmp/tmux.sock"}}}"#,
            r#"{"terminals":{"tmux":{"":"/tmp/tmux.sock"}}}"#,
        ] {
            assert!(
                parse_json(invalid, &InstanceId::default_instance()).is_err(),
                "expected invalid terminals.tmux config: {invalid}"
            );
        }

        // rex endpoints follow the same registration rules.
        let mut rex_cfg = Config::default();
        rex_cfg
            .terminals
            .rex
            .insert("work".to_owned(), "/tmp/rex-work.sock".to_owned());
        let rex_rendered = rex_cfg.render();
        assert!(rex_rendered.contains("\"rex\""));
        assert_eq!(
            parse_json(&rex_rendered, &InstanceId::default_instance()).unwrap(),
            rex_cfg
        );
        // A mixed config round-trips both backends under one `terminals` section.
        let mut mixed_cfg = Config::default();
        mixed_cfg
            .terminals
            .tmux
            .insert("work".to_owned(), "/tmp/tmux-work.sock".to_owned());
        mixed_cfg
            .terminals
            .rex
            .insert("shell".to_owned(), "/tmp/rex-shell.sock".to_owned());
        assert_eq!(
            parse_json(&mixed_cfg.render(), &InstanceId::default_instance()).unwrap(),
            mixed_cfg
        );

        for invalid in [
            // Relative paths, protocol-prefixed non-local transports, and `..`
            // are refused identically for rex endpoints.
            r#"{"terminals":{"rex":{"work":"relative/rex.sock"}}}"#,
            r#"{"terminals":{"rex":{"work":"ssh://host/rex.sock"}}}"#,
            r#"{"terminals":{"rex":{"work":"tcp://127.0.0.1:9000"}}}"#,
            r#"{"terminals":{"rex":{"work":"ws://127.0.0.1/rex"}}}"#,
            r#"{"terminals":{"rex":{"work":"/tmp/../etc/rex.sock"}}}"#,
            r#"{"terminals":{"rex":{"all":"/tmp/rex.sock"}}}"#,
            r#"{"terminals":{"rex":{"bad:alias":"/tmp/rex.sock"}}}"#,
            r#"{"terminals":{"rex":{"bad.alias":"/tmp/rex.sock"}}}"#,
            r#"{"terminals":{"rex":{"":"/tmp/rex.sock"}}}"#,
            // The same alias must never exist on both backends: routing would
            // become ambiguous, so registration validation fails closed.
            r#"{"terminals":{"tmux":{"work":"/tmp/tmux-work.sock"},"rex":{"work":"/tmp/rex-work.sock"}}}"#,
        ] {
            assert!(
                parse_json(invalid, &InstanceId::default_instance()).is_err(),
                "expected invalid terminals.rex config: {invalid}"
            );
        }
        // Empty rex map is omitted from serialization exactly like empty tmux.
        assert!(
            !Config::default().render().contains("\"rex\""),
            "empty rex config must be omitted"
        );

        // Unknown top-level keys (e.g. typos like `runtmie` or `terminlas`) must fail closed.
        for unknown_top in [
            r#"{"runtmie":{"backend":"herdr-core"}}"#,
            r#"{"terminlas":{"tmux":{"work":"/tmp/tmux.sock"}}}"#,
            r#"{"runtime":{"port":8772},"future_section":{"enabled":true}}"#,
        ] {
            assert!(
                parse_json(unknown_top, &InstanceId::default_instance()).is_err(),
                "expected unknown top-level config to fail closed: {unknown_top}"
            );
        }
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "tmux/rex Unix socket paths are Unix-only; Windows Path::is_absolute rejects /tmp/... (follow-up: gate or add Windows transport when supported)"
    )]
    fn terminals_remote_read_allowlist_round_trips_and_validates_endpoints_and_objects() {
        let mut cfg = Config::default();
        cfg.terminals
            .tmux
            .insert("work".to_owned(), "/tmp/tmux-work.sock".to_owned());
        cfg.terminals
            .rex
            .insert("local".to_owned(), "/tmp/rex-local.sock".to_owned());
        cfg.terminals.remote_read_allowlist.insert(
            "core".to_owned(),
            TerminalRemoteReadGrant {
                objects: vec!["t1".to_owned(), "core:machine/t2".to_owned()],
            },
        );
        cfg.terminals.remote_read_allowlist.insert(
            "tui".to_owned(),
            TerminalRemoteReadGrant {
                objects: vec!["w1:p1".to_owned()],
            },
        );
        cfg.terminals.remote_read_allowlist.insert(
            "work".to_owned(),
            TerminalRemoteReadGrant {
                objects: vec!["%0".to_owned(), "tmux:%12".to_owned()],
            },
        );
        cfg.terminals.remote_read_allowlist.insert(
            "local".to_owned(),
            TerminalRemoteReadGrant {
                objects: vec![
                    "session:11111111-1111-1111-1111-111111111111/block:22222222-2222-2222-2222-222222222222"
                        .to_owned(),
                ],
            },
        );
        let rendered = cfg.render();
        assert!(rendered.contains("\"remote_read_allowlist\""));
        assert_eq!(
            parse_json(&rendered, &InstanceId::default_instance()).unwrap(),
            cfg
        );

        // Endpoint-level wildcard `["*"]` is valid on built-in and registered endpoints.
        let wildcard_json = r#"{"terminals":{"remote_read_allowlist":{"core":{"objects":["*"]}}}}"#;
        assert!(parse_json(wildcard_json, &InstanceId::default_instance()).is_ok());

        for invalid in [
            // Unregistered endpoint alias fails closed.
            r#"{"terminals":{"remote_read_allowlist":{"ghost":{"objects":["*"]}}}}"#,
            // Empty objects list fails closed.
            r#"{"terminals":{"remote_read_allowlist":{"core":{"objects":[]}}}}"#,
            // Mixing wildcard with explicit ids fails closed.
            r#"{"terminals":{"remote_read_allowlist":{"core":{"objects":["*","t1"]}}}}"#,
            // Duplicate after canonical normalization fails closed.
            r#"{"terminals":{"remote_read_allowlist":{"core":{"objects":["t1","core:t1"]}}}}"#,
            // Mutable tmux human selector is rejected in allowlist.
            r#"{"terminals":{"tmux":{"work":"/tmp/tmux.sock"},"remote_read_allowlist":{"work":{"objects":["dev:0.1"]}}}}"#,
            // Non-canonical TUI object is rejected.
            r#"{"terminals":{"remote_read_allowlist":{"tui":{"objects":["@role"]}}}}"#,
            // Session-only or human-label Rex entry is rejected.
            r#"{"terminals":{"rex":{"local":"/tmp/rex.sock"},"remote_read_allowlist":{"local":{"objects":["session:11111111-1111-1111-1111-111111111111"]}}}}"#,
            r#"{"terminals":{"rex":{"local":"/tmp/rex.sock"},"remote_read_allowlist":{"local":{"objects":["local/my-session/my-block"]}}}}"#,
            // Unknown field inside grant fails closed (deny_unknown_fields).
            r#"{"terminals":{"remote_read_allowlist":{"core":{"objects":["t1"],"allow_write":true}}}}"#,
        ] {
            assert!(
                parse_json(invalid, &InstanceId::default_instance()).is_err(),
                "expected invalid remote_read_allowlist config: {invalid}"
            );
        }
    }

    #[test]
    fn tailnet_config_defaults_off_round_trips_and_rejects_invariants() {
        let default_cfg = Config::default();
        assert!(!default_cfg.tailnet.enabled);
        assert_eq!(default_cfg.tailnet.port, DEFAULT_TAILNET_PORT);
        assert_eq!(default_cfg.tailnet.bind_address, None);
        // Default tailnet config is omitted for N-1 rollback compatibility.
        assert!(!default_cfg.render().contains("\"tailnet\""));

        let enabled_json =
            r#"{"tailnet":{"enabled":true,"port":8775,"bind_address":"100.64.12.34"}}"#;
        let parsed = parse_json(enabled_json, &InstanceId::default_instance()).unwrap();
        assert!(parsed.tailnet.enabled);
        assert_eq!(parsed.tailnet.port, 8775);
        assert_eq!(parsed.tailnet.bind_address.as_deref(), Some("100.64.12.34"));
        assert_eq!(
            parse_json(&parsed.render(), &InstanceId::default_instance()).unwrap(),
            parsed
        );

        // Rejection ①: 0.0.0.0, ::, loopback, LAN, public, IPv6, port == runtime.port, port == 0,
        // and herdr-core backend with tailnet.enabled == true are hard-rejected.
        for (invalid, expected_code) in [
            (
                r#"{"tailnet":{"enabled":true,"bind_address":"0.0.0.0"}}"#,
                "invalid_tailnet_config",
            ),
            (
                r#"{"tailnet":{"enabled":true,"bind_address":"::"}}"#,
                "invalid_tailnet_config",
            ),
            (
                r#"{"tailnet":{"enabled":true,"bind_address":"127.0.0.1"}}"#,
                "invalid_tailnet_config",
            ),
            (
                r#"{"tailnet":{"enabled":true,"bind_address":"192.168.1.20"}}"#,
                "invalid_tailnet_config",
            ),
            (
                r#"{"tailnet":{"enabled":true,"bind_address":"fd7a:115c:a1e0::1"}}"#,
                "invalid_tailnet_config",
            ),
            (
                r#"{"runtime":{"port":8772},"tailnet":{"enabled":true,"port":8772}}"#,
                "invalid_tailnet_config",
            ),
            (
                r#"{"tailnet":{"enabled":true,"port":0}}"#,
                "invalid_tailnet_config",
            ),
            (
                r#"{"runtime":{"backend":"herdr-core"},"tailnet":{"enabled":true,"port":8773}}"#,
                "tailnet_core_backend_unsupported",
            ),
        ] {
            let err = parse_json(invalid, &InstanceId::default_instance())
                .expect_err(&format!("expected failure for {invalid}"));
            assert!(
                err.contains(expected_code),
                "expected {expected_code} in error for {invalid}, got: {err}"
            );
        }
    }

    #[test]
    fn tailnet_enabled_is_rejected_under_none_backend() {
        let invalid = r#"{"runtime":{"backend":"none"},"tailnet":{"enabled":true,"port":8773}}"#;
        let err = parse_json(invalid, &InstanceId::default_instance()).unwrap_err();
        assert!(
            err.contains("tailnet_none_backend_unsupported"),
            "expected tailnet_none_backend_unsupported, got: {err}"
        );

        let disabled = r#"{"runtime":{"backend":"none"},"tailnet":{"enabled":false,"port":8773}}"#;
        let parsed = parse_json(disabled, &InstanceId::default_instance()).unwrap();
        assert_eq!(parsed.runtime_backend, RuntimeBackend::None);
        assert!(!parsed.tailnet.enabled);
    }

    #[test]
    fn workspace_roots_defaults_empty_omitted_and_round_trips() {
        let default_cfg = Config::default();
        assert!(default_cfg.workspace_roots.is_empty());
        assert!(!default_cfg.render().contains("\"workspace_roots\""));

        let root = unique_save_root("workspace-roots-rt");
        let dir = root.join("proj");
        fs::create_dir_all(&dir).unwrap();

        let mut cfg = Config {
            runtime_backend: RuntimeBackend::None,
            workspace_roots: vec![dir.to_string_lossy().to_string()],
            ..Config::default()
        };
        let rendered = cfg.render();
        assert!(rendered.contains("\"workspace_roots\""));
        assert_eq!(
            parse_json(&rendered, &InstanceId::default_instance()).unwrap(),
            cfg
        );
        cfg.workspace_roots.clear();
        assert!(!cfg.render().contains("\"workspace_roots\""));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn workspace_roots_rejects_relative_missing_home_secret_and_tcc() {
        let root = unique_save_root("workspace-roots-reject");
        let missing = root.join("does-not-exist");
        let ssh_dir = root.join(".ssh");
        fs::create_dir_all(&ssh_dir).unwrap();

        let mut invalid_inputs = vec![
            r#"{"workspace_roots":[""]}"#.to_owned(),
            r#"{"workspace_roots":["relative/dir"]}"#.to_owned(),
            r#"{"workspace_roots":["/tmp/../etc"]}"#.to_owned(),
            serde_json::json!({"workspace_roots": [missing.to_string_lossy()]}).to_string(),
            r#"{"workspace_roots":["/"]}"#.to_owned(),
            serde_json::json!({"workspace_roots": [ssh_dir.to_string_lossy()]}).to_string(),
        ];
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            invalid_inputs
                .push(serde_json::json!({"workspace_roots": [home.to_string_lossy()]}).to_string());
            #[cfg(target_os = "macos")]
            invalid_inputs.push(
                serde_json::json!({
                    "workspace_roots": [home.join("Documents/nw1-nonexistent-probe-test").to_string_lossy()]
                })
                .to_string(),
            );
        }

        for raw in invalid_inputs {
            assert!(
                parse_json(&raw, &InstanceId::default_instance()).is_err(),
                "expected invalid workspace_roots config to fail closed: {raw}"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn default_run_backend_round_trip_and_validation() {
        let root = unique_save_root("default-run-backend");
        let cfg_path = root.join("config.json");
        let mut cfg = Config::default();
        cfg.terminals.default_run_backend = Some("rex:main".to_owned());
        assert!(!cfg.terminals.is_empty());
        cfg.save(&cfg_path).unwrap();

        let (reloaded, source) =
            Config::read_only_for_instance(&cfg_path, &InstanceId::default_instance()).unwrap();
        assert_eq!(source, ReadOnlyConfigSource::Json);
        assert_eq!(
            reloaded.terminals.default_run_backend.as_deref(),
            Some("rex:main")
        );

        for valid in [
            "core",
            "core:core",
            "tui",
            "tui:tui",
            "rex",
            "tmux",
            "tmux:work",
        ] {
            let raw =
                serde_json::json!({ "terminals": { "default_run_backend": valid } }).to_string();
            assert!(
                parse_json(&raw, &InstanceId::default_instance()).is_ok(),
                "expected valid default_run_backend '{valid}'"
            );
        }
        for invalid in [
            "",
            "pty",
            "pty:pty",
            "core:other",
            "tui:other",
            "unknown:a",
            "rex:",
        ] {
            let raw =
                serde_json::json!({ "terminals": { "default_run_backend": invalid } }).to_string();
            assert!(
                parse_json(&raw, &InstanceId::default_instance()).is_err(),
                "expected invalid default_run_backend '{invalid}' to fail closed"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }
}
