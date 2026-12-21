mod webchat;

pub use self::webchat::webchat_help;

/// Standalone `candidate` port used when neither `--port` nor an explicit
/// `runtime.port` in config.json names one. It is deliberately not the
/// production runtime port so a candidate never collides with a live runtime.
pub const DEFAULT_CANDIDATE_PORT: u16 = 8873;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpSection {
    General,
    Semantic,
    Worker,
    Connector,
    Automation,
    Instance,
    Qualification,
    Continuity,
    Memory,
    WebChat,
    Topic(&'static str),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help {
        section: HelpSection,
    },
    Lang {
        preference: Option<String>,
    },
    Version {
        json: bool,
    },
    Status {
        verbose: bool,
        json: bool,
    },
    Doctor {
        verbose: bool,
        json: bool,
        /// 1.2 S7: print the read-only local diagnostic snapshot instead.
        local: bool,
    },
    Network(NetworkCommand),
    Uninstall,
    Reinstall,
    DocumentsProbe,
    #[cfg(target_os = "macos")]
    FirstAppFdaProbe,
    DocumentsAliasProbe(String, String),
    DocumentsAliasEnsure(String, String),
    HerdrSupervisor(HerdrSupervisorCommand),
    Scan {
        json: bool,
        refresh: bool,
        probe: bool,
    },
    ProfileCheck {
        file: String,
    },
    Config(ConfigCommand),
    Semantic(SemanticCommand),
    Instance(InstanceCommand),
    Qualification(QualificationCommand),
    Worker(WorkerCommand),
    AgentSkill(AgentSkillCommand),
    Continuity(ContinuityCommand),
    Memory(MemoryCommand),
    Agent(AgentCommand),
    WebChat(WebChatCommand),
    BrowserPage(BrowserPageCommand),
    Dev(DevCommand),
    Candidate {
        /// `None` means "use the configured `runtime.port`" (`link run`'s
        /// value), resolved at dispatch; an explicit `--port` always wins.
        port: Option<u16>,
    },
    /// P1-1: explicit single-host candidate mode (MCP + supervisor + lazy Link
    /// + in-process read-only TCC in one process).
    Host(HostCommand),
    Service(ServiceCommand),
    Update(UpdateCommand),
    Extension(ExtensionCommand),
    NativeHost(NativeHostCommand),
    ExtensionHost {
        caller_origin: String,
    },
    ArtifactImport(crate::artifact_import::ImportArgs),
    /// Internal clean filter: strip the managed handoff block from stdin.
    GitFilterStripHandoff,
    Link(LinkCommand),
    /// #1094 P0: resident same-machine stdio shim bridging to loopback `/mcp`.
    McpStdio {
        /// Print the client connection details (no credential) and exit.
        print_config: bool,
    },
    TccBroker(TccBrokerCommand),
    TccBrokerRun,
    TccBrokerStreamRun,
    TccHerdrHost,
    CredentialHelperRun,
    Permissions(crate::macos_permissions::PermissionsCommand),
}

#[derive(Debug, PartialEq, Eq)]
pub enum NetworkCommand {
    Repair,
}

#[derive(Debug, PartialEq, Eq)]
pub enum HostCommand {
    Run {
        port: u16,
    },
    Migrate {
        execute: bool,
        force_tcc: bool,
        restore_split: bool,
        restore_bare: bool,
        app: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum HerdrSupervisorCommand {
    Install,
    Status,
    Enable,
    Disable,
    Start,
    Stop,
    Run,
    RunOnce,
    Uninstall,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LinkCommand {
    Status,
    /// Foreground staged Rust Link candidate. Does not cut over production LaunchAgents.
    Run,
    /// Install candidate LaunchAgent `dev.herdr-mcp.link-rust-candidate` → runtime/current link run.
    Install,
    /// Remove only the Rust Link candidate LaunchAgent. Never touches live Node link/link-prod.
    Uninstall,
    /// Production Link cutover planner/executor/rollback. Default is dry-run.
    Cutover {
        mode: crate::link::CutoverMode,
    },
    /// Auditable production_ready seal (P0-6). Never auto-flipped from LaunchAgent alone.
    Seal {
        mode: crate::link::SealMode,
    },
    /// Prepare / apply Rust-compatible prod runtime-control generation (no LaunchAgent cut).
    MigrateRuntimeControl {
        mode: crate::link::MigrateMode,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum ConfigCommand {
    Path,
    Show,
    Init { edge_origin: Option<String> },
    SetEdgeOrigin { edge_origin: String },
}

#[derive(Debug, PartialEq, Eq)]
pub enum SemanticCommand {
    Status {
        json: bool,
    },
    Setup {
        name: Option<String>,
        protocol: Option<String>,
        url: Option<String>,
        model: Option<String>,
    },
    Remove {
        name: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum WorkerCommand {
    List,
    Bootstrap,
    Update,
    Pair {
        ttl_seconds: u64,
        name: Option<String>,
        recover_device_id: Option<String>,
        direct_only: bool,
    },
    Enroll {
        machine: String,
        ttl_seconds: u64,
        name: Option<String>,
        recover_device_id: Option<String>,
        pairing_via_relay: bool,
        direct_only: bool,
        isolated_config_dir: Option<std::path::PathBuf>,
        remote_binary: Option<std::path::PathBuf>,
    },
    Connect {
        pairing_address: Option<String>,
        pairing_stdin: bool,
        name: Option<String>,
        pairing_via_relay: bool,
        direct_only: bool,
        isolated_config_dir: Option<std::path::PathBuf>,
    },
    SelfClaim {
        json: bool,
    },
    Rename {
        name: String,
    },
    Revoke {
        device_id: String,
        isolated_config_dir: Option<std::path::PathBuf>,
    },
    CredentialRepairPrepare,
    CredentialRepairApply {
        device_id: String,
        credential_verifier_sha256: String,
    },
    CredentialRepairFinalize,
    ConnectorApprove {
        request_id: String,
    },
    ConnectorCancel {
        request_id: String,
    },
    ConnectorList {
        include_all: bool,
    },
    ConnectorInspect {
        target_id: String,
        json: bool,
    },
    ConnectorClientCreate {
        name: String,
        redirect_uris: Vec<String>,
        token_auth: String,
        json: bool,
    },
    ConnectorClientList {
        include_all: bool,
        json: bool,
    },
    ConnectorClientInspect {
        client_id: String,
        json: bool,
    },
    ConnectorClientRotate {
        client_id: String,
        json: bool,
    },
    ConnectorClientRevokeManaged {
        client_id: String,
        json: bool,
    },
    ConnectorRevoke {
        connector_id: String,
    },
    ConnectorPruneStale {
        confirm: bool,
        idle_days: u64,
    },
    ConnectorClientRevoke {
        client_id: String,
    },
    ConnectorLabel {
        connector_id: String,
        /// None clears the label.
        platform_account: Option<String>,
    },
    ConnectorWebChatControl {
        connector_id: String,
        device_id: String,
        endpoint_ref: String,
        provider: String,
        account_ref: String,
        allowed: bool,
        device_wide: bool,
    },
    ConnectorPlannerControl {
        action: String,
        request_id: Option<String>,
    },
    /// #626 read-only: `from`/`to` both None = orphans list; both Some = migrate dry run.
    ConnectorPageAssistOrphans {
        from: Option<String>,
        to: Option<String>,
        /// Optional assertion (validated `dev_…`); Edge always scopes the list to the
        /// authenticated owner device and rejects a mismatch. Never set for migrate.
        device_id: Option<String>,
    },
    /// #630 `--confirm`: fetch the device-scoped dry-run plan, then apply it
    /// with its digest through the public migrate route.
    ConnectorPageAssistMigrate {
        from: String,
        to: String,
        idempotency_key: Option<String>,
        /// A digest from an earlier dry run. When present the write path skips
        /// re-planning and applies that digest, so a retry with the same
        /// idempotency key replays the stored result instead of failing on an
        /// empty plan.
        plan_digest: Option<String>,
    },
    ConnectorPageAssist {
        connector_id: String,
        device_id: String,
        endpoint_ref: String,
        allowed: bool,
    },
    AutomationCreate {
        name: String,
        device: String,
    },
    AutomationList,
    AutomationRotate {
        client_id: String,
    },
    AutomationRevoke {
        client_id: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum InstanceCommand {
    List,
    Reap { name: String },
}

#[derive(Debug, PartialEq, Eq)]
pub enum QualificationCommand {
    Lock,
    Unlock,
    Status,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AgentSkillCommand {
    Status,
    Sync,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ContinuityCommand {
    Search {
        query: String,
        project_id: Option<String>,
        project_path: Option<String>,
        workspace_id: Option<String>,
        limit: usize,
    },
    Resume {
        continuity_id: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum MemoryCommand {
    Resume {
        project_ref: String,
        repo_id: String,
        work_chain_id: String,
        max_turns: usize,
    },
    Search {
        project_ref: String,
        repo_id: String,
        work_chain_id: String,
        query: String,
        limit: usize,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum AgentCommand {
    Gate(AgentGateCommand),
    Dispatch {
        /// Existing agent/pane/role target; absent for a spawn dispatch.
        target: Option<String>,
        text: String,
        /// One-shot spawn facts (`--spawn-*`): create the pane, start the
        /// agent, wait for readiness and prompt it in one call.
        spawn: Option<Box<AgentDispatchSpawn>>,
        parent_target: Option<String>,
        idempotency_key: String,
        inject_task_identity: bool,
        stall_after_ms: Option<u64>,
        max_runtime_ms: Option<u64>,
        on_budget: Option<String>,
        max_concurrent: Option<u64>,
        workspace_id: Option<String>,
        machine: Option<String>,
        parent_session_ref: Option<String>,
        wait: bool,
        timeout_ms: u64,
    },
    Report {
        task_id: String,
        dispatch_id: String,
        kind: String,
        summary: Option<String>,
        turn_id: Option<String>,
    },
    Status {
        task_id: String,
    },
    Inbox {
        workspace_id: Option<String>,
        parent_target: Option<String>,
        include_acknowledged: bool,
        limit: usize,
    },
    Ack {
        task_id: String,
    },
    Reclaim {
        task_id: String,
    },
}

/// Local CLI parity for one-shot `spawn` dispatch facts. The runtime method
/// stays `herdr_mcp.agent.task.dispatch`; these fields become its `spawn` object.
#[derive(Debug, PartialEq, Eq)]
pub struct AgentDispatchSpawn {
    pub kind: String,
    pub workspace: Option<String>,
    pub cwd: Option<String>,
    pub name: Option<String>,
    pub tab_label: Option<String>,
    pub split_from: Option<String>,
    pub direction: Option<String>,
    pub startup_timeout_ms: Option<u64>,
    pub model: Option<String>,
    pub keep: Option<bool>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AgentGateCommand {
    Create {
        task_id: String,
        question: String,
        options: Vec<String>,
    },
    Status {
        gate_id: String,
    },
    Cancel {
        gate_id: String,
    },
    Resolve {
        gate_id: String,
        resolution: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum BrowserPageCommand {
    Lifecycle { params_json: String },
    Action { params_json: String },
    Unknown(BrowserPageUnknownCommand),
}

#[derive(Debug, PartialEq, Eq)]
pub enum BrowserPageUnknownCommand {
    List {
        limit: usize,
        json: bool,
    },
    Reconcile {
        op_id: String,
        verdict: crate::state_store::BrowserPageReconcileVerdict,
        evidence: String,
        operator: Option<String>,
        json: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum WebChatCommand {
    Endpoints {
        limit: usize,
    },
    Resources {
        endpoint_ref: Option<String>,
        provider: Option<String>,
        kind: Option<String>,
        parent_ref: Option<String>,
        limit: usize,
    },
    Inspect {
        resource_ref: String,
    },
    Create {
        endpoint_ref: Option<String>,
        provider: Option<String>,
        account_ref: Option<String>,
        space_ref: Option<String>,
        source_url: Option<String>,
        display_label: Option<String>,
        required_app: Option<String>,
        message: String,
        expected_generation: Option<i64>,
        idempotency_key: String,
        work_chain_id: Option<String>,
    },
    Send {
        session_ref: String,
        required_app: Option<String>,
        message: String,
        expected_generation: i64,
        idempotency_key: String,
        work_chain_id: Option<String>,
    },
    DispatchStatus {
        dispatch_id: String,
    },
    Stop {
        dispatch_id: String,
        expected_generation: Option<i64>,
        idempotency_key: Option<String>,
    },
    FanoutStatus {
        work_chain_id: String,
    },
    Open {
        session_ref: String,
        expected_generation: i64,
        idempotency_key: String,
    },
    Archive {
        session_ref: String,
        expected_generation: i64,
        idempotency_key: String,
    },
    ArchiveStatus {
        session_ref: String,
        expected_generation: i64,
    },
    Handoff {
        continuity_id: String,
        source_url: String,
        objective: Option<String>,
        work_chain_id: Option<String>,
        handoff_id: Option<String>,
        idempotency_key: Option<String>,
        prepare_only: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum TccBrokerCommand {
    Install { force: bool },
    Status,
    Uninstall,
}

#[derive(Debug, PartialEq, Eq)]
pub enum NativeHostCommand {
    Install { user_data_dirs: Vec<String> },
    Status,
    Uninstall,
    Rollback,
    DevEnable { path: Option<String> },
    DevDisable,
    UseStore { user_data_dirs: Vec<String> },
    UseStandalone { user_data_dirs: Vec<String> },
    UseDev { user_data_dirs: Vec<String> },
}

impl NativeHostCommand {
    /// Extra Chromium `--user-data-dir` profile roots for this invocation.
    ///
    /// Only `install` and `use` accept the flag. Status, rollback, and uninstall
    /// honor the persisted set and do not take new paths.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn user_data_dirs(&self) -> &[String] {
        match self {
            Self::Install { user_data_dirs }
            | Self::UseStore { user_data_dirs }
            | Self::UseStandalone { user_data_dirs }
            | Self::UseDev { user_data_dirs } => user_data_dirs,
            Self::Status
            | Self::Uninstall
            | Self::Rollback
            | Self::DevEnable { .. }
            | Self::DevDisable => &[],
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ExtensionCommand {
    StandaloneInstall {
        reference: Option<String>,
        path: Option<String>,
    },
    StandaloneStatus,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DevCommand {
    Sync {
        dry_run: bool,
        allow_dirty: bool,
    },
    Status,
    Rollback,
    #[cfg(target_os = "macos")]
    ActivateSingleHostWorker {
        payload: std::path::PathBuf,
        version: String,
        source_commit: Option<String>,
        trigger: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum ServiceCommand {
    Install {
        adopt_node: bool,
    },
    Status,
    Start,
    Stop,
    Restart,
    Rollback,
    Uninstall,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    RestoreSplit,
    Guardian {
        transaction_id: String,
        parent_pid: u32,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum UpdateCommand {
    Check {
        manifest_url: Option<String>,
    },
    /// `with_worker` opts into the separate fleet Worker update; it is only
    /// admitted from an interactive TTY, so runtime-only stays the default.
    /// `force` explicitly proceeds past a macOS TCC identity-change pause.
    Apply {
        manifest_url: Option<String>,
        with_worker: bool,
        force: bool,
    },
    MajorApply,
    MajorRollback,
    CleanupMajorBackup {
        confirm: bool,
    },
    Repair,
    Auto,
    Status,
    Worker {
        job_id: String,
    },
    BridgeHandoffRecover {
        job_id: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct Parsed {
    /// Optional `--instance NAME` / `-i NAME` (sugar for `HERDR_MCP_INSTANCE`).
    pub instance: Option<String>,
    /// Optional per-invocation human-language override. Machine fields stay English.
    pub lang: Option<crate::locale::Locale>,
    pub command: Command,
}

pub fn parse<I>(args: I) -> Result<Parsed, String>
where
    I: IntoIterator<Item = String>,
{
    let args = args.into_iter().collect::<Vec<_>>();
    let (lang, args) = crate::locale::strip_lang_flag(&args)?;
    let (instance, args) = strip_instance_flag(&args)?;
    let command = parse_command(&args)?;
    if instance.is_some() && matches!(command, Command::Instance(_)) {
        return Err("--instance cannot be combined with instance list/reap".to_owned());
    }
    Ok(Parsed {
        instance,
        lang,
        command,
    })
}

fn strip_instance_flag(args: &[String]) -> Result<(Option<String>, Vec<String>), String> {
    let mut instance = None;
    let mut rest = Vec::with_capacity(args.len());
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--instance" | "-i" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--instance requires a name".to_owned())?;
                crate::instance::InstanceId::parse(value)?;
                if instance.is_some() {
                    return Err("duplicate --instance flag".to_owned());
                }
                instance = Some(value.clone());
                index += 2;
            }
            value if value.starts_with("--instance=") => {
                let value = value
                    .strip_prefix("--instance=")
                    .ok_or_else(|| "invalid --instance value".to_owned())?;
                crate::instance::InstanceId::parse(value)?;
                if instance.is_some() {
                    return Err("duplicate --instance flag".to_owned());
                }
                instance = Some(value.to_owned());
                index += 1;
            }
            _ => {
                rest.push(args[index].clone());
                index += 1;
            }
        }
    }
    Ok((instance, rest))
}

fn help_section_for_topic(topic: &str) -> Option<HelpSection> {
    Some(match topic {
        "semantic" => HelpSection::Semantic,
        "worker" | "device" => HelpSection::Worker,
        "connector" => HelpSection::Connector,
        "automation" => HelpSection::Automation,
        "instance" => HelpSection::Instance,
        "qualification" => HelpSection::Qualification,
        "continuity" => HelpSection::Continuity,
        "memory" => HelpSection::Memory,
        "webchat" => HelpSection::WebChat,
        "status" => HelpSection::Topic("status"),
        "doctor" => HelpSection::Topic("doctor"),
        "config" => HelpSection::Topic("config"),
        "service" => HelpSection::Topic("service"),
        "link" => HelpSection::Topic("link"),
        "update" => HelpSection::Topic("update"),
        "permissions" => HelpSection::Topic("permissions"),
        "scan" => HelpSection::Topic("scan"),
        "profile" => HelpSection::Topic("profile"),
        "agent" => HelpSection::Topic("agent"),
        "agent-skill" => HelpSection::Topic("agent-skill"),
        "browser-page" => HelpSection::Topic("browser-page"),
        "dev" => HelpSection::Topic("dev"),
        "host" => HelpSection::Topic("host"),
        "candidate" => HelpSection::Topic("candidate"),
        "extension" => HelpSection::Topic("extension"),
        "native-host" => HelpSection::Topic("native-host"),
        "tcc-broker" => HelpSection::Topic("tcc-broker"),
        "herdr-supervisor" => HelpSection::Topic("herdr-supervisor"),
        "artifact" => HelpSection::Topic("artifact"),
        "network" => HelpSection::Topic("network"),
        "mcp-stdio" => HelpSection::Topic("mcp-stdio"),
        "lang" => HelpSection::Topic("lang"),
        "version" => HelpSection::Topic("version"),
        "install" => HelpSection::Topic("install"),
        "rollback" => HelpSection::Topic("rollback"),
        "reinstall" => HelpSection::Topic("reinstall"),
        "uninstall" => HelpSection::Topic("uninstall"),
        "git-filter" => HelpSection::Topic("git-filter"),
        _ => return None,
    })
}

fn parse_command(args: &[String]) -> Result<Command, String> {
    let Some(command) = args.first().map(String::as_str) else {
        return Ok(Command::Help {
            section: HelpSection::General,
        });
    };

    if command == "help" {
        return match args {
            [_] => Ok(Command::Help {
                section: HelpSection::General,
            }),
            [_, topic] => help_section_for_topic(topic)
                .map(|section| Command::Help { section })
                .ok_or_else(|| format!("unknown help topic '{topic}'\n\n{}", help())),
            _ => Err("usage: herdr-mcp help [command]".to_owned()),
        };
    }

    if let Some(section) = help_section_for_topic(command)
        && (args.len() == 2 && matches!(args[1].as_str(), "--help" | "-h" | "help")
            || (command != "worker"
                && args[1..]
                    .iter()
                    .take_while(|arg| arg.as_str() != "--")
                    .any(|arg| matches!(arg.as_str(), "--help" | "-h"))))
    {
        return Ok(Command::Help { section });
    }

    match command {
        "lang" => match &args[1..] {
            [] => Ok(Command::Lang { preference: None }),
            [value] if value == "auto" || crate::locale::Locale::explicit(value).is_some() => {
                Ok(Command::Lang {
                    preference: Some(value.clone()),
                })
            }
            _ => Err("usage: herdr-mcp lang [auto|en|zh|ja]".to_owned()),
        },
        "-h" | "--help" => no_extra(
            args,
            Command::Help {
                section: HelpSection::General,
            },
        ),
        "version" | "-V" | "--version" => match &args[1..] {
            [] => Ok(Command::Version { json: false }),
            [flag] if flag == "--json" => Ok(Command::Version { json: true }),
            _ => Err("usage: herdr-mcp version [--json]".to_owned()),
        },
        "install" => no_extra(
            args,
            Command::Service(ServiceCommand::Install { adopt_node: false }),
        ),
        "status" => parse_status(&args[1..]),
        "doctor" => parse_doctor(&args[1..]),
        "network" => parse_network(&args[1..]),
        #[cfg(target_os = "macos")]
        "__first-app-fda-probe" => no_extra(args, Command::FirstAppFdaProbe),
        "__documents-probe" => no_extra(args, Command::DocumentsProbe),
        "__documents-alias-ensure" => match &args[1..] {
            [path, expected] => Ok(Command::DocumentsAliasEnsure(
                path.clone(),
                expected.clone(),
            )),
            _ => Err("usage: herdr-mcp __documents-alias-ensure <path> <expected>".to_owned()),
        },
        "__documents-alias-probe" => match &args[1..] {
            [path, expected] => Ok(Command::DocumentsAliasProbe(path.clone(), expected.clone())),
            _ => Err("usage: herdr-mcp __documents-alias-probe <path> <expected>".to_owned()),
        },
        "__tcc-broker" => no_extra(args, Command::TccBrokerRun),
        "__tcc-broker-stream" => no_extra(args, Command::TccBrokerStreamRun),
        "__tcc-herdr-host" => no_extra(args, Command::TccHerdrHost),
        "__credential-helper" => no_extra(args, Command::CredentialHelperRun),
        "tcc-broker" => parse_tcc_broker(&args[1..]),
        "permissions" => parse_permissions(&args[1..]),
        "herdr-supervisor" => parse_herdr_supervisor(&args[1..]),
        "scan" => parse_scan(&args[1..]),
        "profile" => parse_profile(&args[1..]),
        "rollback" => no_extra(args, Command::Service(ServiceCommand::Rollback)),
        "uninstall" => no_extra(args, Command::Uninstall),
        "reinstall" => no_extra(args, Command::Reinstall),
        "config" => parse_config(&args[1..]),
        "semantic" => parse_semantic(&args[1..]),
        "instance" => parse_instance(&args[1..]),
        "qualification" => parse_qualification(&args[1..]),
        "worker" => parse_worker(&args[1..]),
        "device" => parse_device_alias(&args[1..]),
        "connector" => parse_connector(&args[1..]),
        "automation" => parse_automation(&args[1..]),
        "agent-skill" => parse_agent_skill(&args[1..]),
        "continuity" => parse_continuity(&args[1..]),
        "memory" => parse_memory(&args[1..]),
        "agent" => parse_agent(&args[1..]),
        "webchat" => webchat::parse_webchat(&args[1..]),
        "browser-page" => parse_browser_page(&args[1..]),
        "dev" => parse_dev(&args[1..]),
        "candidate" => parse_candidate(&args[1..]),
        "host" => parse_host(&args[1..]),
        "service" => parse_service(&args[1..]),
        "update" => parse_update(&args[1..]),
        "extension" => parse_extension(&args[1..]),
        "native-host" => parse_native_host(&args[1..]),
        "extension-host" => parse_extension_host(&args[1..]),
        "artifact" => parse_artifact(&args[1..]),
        "git-filter" => parse_git_filter(&args[1..]),
        "link" => parse_link(&args[1..]),
        "mcp-stdio" => parse_mcp_stdio(&args[1..]),
        value => Err(format!("unknown command '{value}'\n\n{}", help())),
    }
}

fn parse_mcp_stdio(args: &[String]) -> Result<Command, String> {
    match args {
        [] => Ok(Command::McpStdio {
            print_config: false,
        }),
        [flag] if flag == "--print-config" => Ok(Command::McpStdio { print_config: true }),
        _ => Err("usage: herdr-mcp mcp-stdio [--print-config]".to_owned()),
    }
}

fn parse_network(args: &[String]) -> Result<Command, String> {
    match args {
        [command] if command == "repair" => Ok(Command::Network(NetworkCommand::Repair)),
        _ => Err("usage: herdr-mcp network repair".to_owned()),
    }
}

fn parse_status(args: &[String]) -> Result<Command, String> {
    match args {
        [] => Ok(Command::Status {
            verbose: false,
            json: false,
        }),
        [flag] if flag == "--verbose" => Ok(Command::Status {
            verbose: true,
            json: false,
        }),
        [flag] if flag == "--json" => Ok(Command::Status {
            verbose: false,
            json: true,
        }),
        _ => Err("usage: herdr-mcp status [--verbose|--json]".to_owned()),
    }
}

fn parse_doctor(args: &[String]) -> Result<Command, String> {
    match args {
        [] => Ok(Command::Doctor {
            verbose: false,
            json: false,
            local: false,
        }),
        [flag] if flag == "--verbose" => Ok(Command::Doctor {
            verbose: true,
            json: false,
            local: false,
        }),
        [flag] if flag == "--json" => Ok(Command::Doctor {
            verbose: false,
            json: true,
            local: false,
        }),
        [flag] if flag == "--local" => Ok(Command::Doctor {
            verbose: false,
            json: false,
            local: true,
        }),
        _ => Err("usage: herdr-mcp doctor [--verbose|--json|--local]".to_owned()),
    }
}

fn parse_agent_skill(args: &[String]) -> Result<Command, String> {
    match args.first().map(String::as_str) {
        Some("status") if args.len() == 1 => Ok(Command::AgentSkill(AgentSkillCommand::Status)),
        Some("sync") if args.len() == 1 => Ok(Command::AgentSkill(AgentSkillCommand::Sync)),
        Some(value) => Err(format!(
            "unknown agent-skill command '{value}' (expected status or sync)"
        )),
        None => Err("agent-skill requires status or sync".to_owned()),
    }
}

fn parse_continuity(args: &[String]) -> Result<Command, String> {
    match args.first().map(String::as_str) {
        Some("help" | "--help" | "-h") if args.len() == 1 => Ok(Command::Help {
            section: HelpSection::Continuity,
        }),
        Some("search")
            if args
                .get(1)
                .is_some_and(|value| matches!(value.as_str(), "--help" | "-h"))
                && args.len() == 2 =>
        {
            Ok(Command::Help {
                section: HelpSection::Continuity,
            })
        }
        Some("resume")
            if args
                .get(1)
                .is_some_and(|value| matches!(value.as_str(), "--help" | "-h"))
                && args.len() == 2 =>
        {
            Ok(Command::Help {
                section: HelpSection::Continuity,
            })
        }
        Some("search") => {
            let query = args
                .get(1)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    "continuity search requires <query> [--project-id ID] [--project-path PATH] [--workspace-id ID] [--limit N]"
                        .to_owned()
                })?
                .clone();
            let mut project_id = None;
            let mut project_path = None;
            let mut workspace_id = None;
            let mut limit = 8usize;
            let mut index = 2;
            while index < args.len() {
                let flag = args[index].as_str();
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| format!("{flag} requires a value"))?;
                match flag {
                    "--project-id" => project_id = Some(value.clone()),
                    "--project-path" => project_path = Some(value.clone()),
                    "--workspace-id" => workspace_id = Some(value.clone()),
                    "--limit" => limit = parse_bounded_usize(value, "--limit", 1, 20)?,
                    _ => return Err(format!("unknown continuity search flag '{flag}'")),
                }
                index += 2;
            }
            Ok(Command::Continuity(ContinuityCommand::Search {
                query,
                project_id,
                project_path,
                workspace_id,
                limit,
            }))
        }
        Some("resume") => {
            if args.len() != 2 || args[1].is_empty() {
                return Err("continuity resume requires <continuity_id>".to_owned());
            }
            Ok(Command::Continuity(ContinuityCommand::Resume {
                continuity_id: args[1].clone(),
            }))
        }
        Some(value) => Err(format!(
            "unknown continuity command '{value}' (expected search or resume)"
        )),
        None => Err("continuity requires search or resume".to_owned()),
    }
}

fn parse_memory(args: &[String]) -> Result<Command, String> {
    match args.first().map(String::as_str) {
        Some("help" | "--help" | "-h") if args.len() == 1 => Ok(Command::Help {
            section: HelpSection::Memory,
        }),
        Some("resume" | "search")
            if args
                .get(1)
                .is_some_and(|value| matches!(value.as_str(), "--help" | "-h"))
                && args.len() == 2 =>
        {
            Ok(Command::Help {
                section: HelpSection::Memory,
            })
        }
        Some("resume") => {
            if args.len() != 4 && args.len() != 6 {
                return Err(
                    "memory resume requires: <project_ref> <repo_id> <work_chain_id> [--max-turns N]"
                        .to_owned(),
                );
            }
            crate::state_store::validate_work_memory_partition_identity(
                &args[1], &args[2], &args[3],
            )?;
            let max_turns = if args.len() == 6 {
                if args[4] != "--max-turns" {
                    return Err(
                        "memory resume only accepts --max-turns after the partition".to_owned()
                    );
                }
                parse_bounded_usize(&args[5], "--max-turns", 1, 32)?
            } else {
                12
            };
            Ok(Command::Memory(MemoryCommand::Resume {
                project_ref: args[1].clone(),
                repo_id: args[2].clone(),
                work_chain_id: args[3].clone(),
                max_turns,
            }))
        }
        Some("search") => {
            if args.len() != 5 && args.len() != 7 {
                return Err(
                    "memory search requires: <project_ref> <repo_id> <work_chain_id> <query> [--limit N]"
                        .to_owned(),
                );
            }
            crate::state_store::validate_work_memory_partition_identity(
                &args[1], &args[2], &args[3],
            )?;
            let limit = if args.len() == 7 {
                if args[5] != "--limit" {
                    return Err("memory search only accepts --limit after the query".to_owned());
                }
                parse_bounded_usize(&args[6], "--limit", 1, 20)?
            } else {
                8
            };
            Ok(Command::Memory(MemoryCommand::Search {
                project_ref: args[1].clone(),
                repo_id: args[2].clone(),
                work_chain_id: args[3].clone(),
                query: args[4].clone(),
                limit,
            }))
        }
        Some(value) => Err(format!(
            "unknown memory command '{value}' (expected resume or search)"
        )),
        None => Err("memory requires resume or search".to_owned()),
    }
}

fn parse_agent_gate(args: &[String]) -> Result<Command, String> {
    let action = args
        .first()
        .map(String::as_str)
        .ok_or("agent gate requires create, status, cancel or resolve")?;
    let mut task_id = None;
    let mut gate_id = None;
    let mut question = None;
    let mut resolution = None;
    let mut options = Vec::new();
    let mut index = 1;
    while index < args.len() {
        let flag = args[index].as_str();
        let value = args
            .get(index + 1)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("{flag} requires a value"))?
            .clone();
        let slot = match (action, flag) {
            ("create", "--task-id") => &mut task_id,
            ("create", "--question") => &mut question,
            ("create", "--option") => {
                options.push(value);
                index += 2;
                continue;
            }
            ("status" | "cancel" | "resolve", "--gate-id") => &mut gate_id,
            ("resolve", "--resolution") => &mut resolution,
            _ => return Err(format!("unknown agent gate {action} option '{flag}'")),
        };
        if slot.replace(value).is_some() {
            return Err(format!("duplicate {flag}"));
        }
        index += 2;
    }
    let command = match action {
        "create" if (2..=8).contains(&options.len()) => AgentGateCommand::Create {
            task_id: task_id.ok_or("--task-id is required")?,
            question: question.ok_or("--question is required")?,
            options,
        },
        "status" => AgentGateCommand::Status {
            gate_id: gate_id.ok_or("--gate-id is required")?,
        },
        "cancel" => AgentGateCommand::Cancel {
            gate_id: gate_id.ok_or("--gate-id is required")?,
        },
        "resolve" => AgentGateCommand::Resolve {
            gate_id: gate_id.ok_or("--gate-id is required")?,
            resolution: resolution.ok_or("--resolution is required")?,
        },
        _ => {
            return Err(
                "agent gate requires create (2-8 --option values), status, cancel or resolve"
                    .to_owned(),
            );
        }
    };
    Ok(Command::Agent(AgentCommand::Gate(command)))
}

/// Value of one `--flag value` pair; an empty or missing value is an error
/// instead of silently becoming an empty spawn/target field.
fn dispatch_flag_value(args: &[String], index: usize, flag: &str) -> Result<String, String> {
    args.get(index + 1)
        .filter(|value| !value.is_empty())
        .cloned()
        .ok_or_else(|| format!("{flag} requires a value"))
}

fn parse_agent(args: &[String]) -> Result<Command, String> {
    match args.first().map(String::as_str) {
        Some("gate") => parse_agent_gate(&args[1..]),
        Some("dispatch") => {
            // Two call shapes share one method name: reuse an existing agent
            // (`target`) or spawn one from `--spawn-*` facts. A spawn dispatch
            // has no target, so the first positional is the task text.
            const USAGE: &str = "agent dispatch (<target> | --target <target>) <text> --parent <target> --idempotency-key <key> [--machine <label-or-id>] [--inject-task-identity] [--parent-session-ref REF] [--stall-after-ms N] [--max-runtime-ms N] [--on-budget notify|interrupt] [--max-concurrent 1..16] [--workspace-id ID] [--wait] [--timeout-ms N] | agent dispatch --spawn-kind KIND [--spawn-workspace W] [--spawn-cwd P] [--spawn-name N] [--spawn-model ALIAS] [--spawn-keep] [--spawn-tab-label L] [--spawn-split-from PANE] [--spawn-direction right|down] [--spawn-startup-timeout-ms N] <text> --idempotency-key <key> [--parent <target>] [--inject-task-identity] [--stall-after-ms N] [--max-runtime-ms N] [--on-budget notify|interrupt] [--wait] [--timeout-ms N]";
            let mut target = None;
            let mut positionals: Vec<String> = Vec::new();
            let mut inject_task_identity = false;
            let mut stall_after_ms = None;
            let mut max_runtime_ms = None;
            let mut on_budget = None;
            let mut max_concurrent = None;
            let mut workspace_id = None;
            let mut machine = None;
            let mut parent_session_ref = None;
            let mut parent_target = None;
            let mut idempotency_key = None;
            let mut wait = false;
            let mut timeout_ms = 25_000_u64;
            let mut spawn_kind = None;
            let mut spawn_workspace = None;
            let mut spawn_cwd = None;
            let mut spawn_name = None;
            let mut spawn_tab_label = None;
            let mut spawn_split_from = None;
            let mut spawn_direction = None;
            let mut spawn_startup_timeout_ms = None;
            let mut spawn_model = None;
            let mut spawn_keep = None;
            let mut index = 1;
            while index < args.len() {
                let flag = args[index].as_str();
                if !flag.starts_with("--") {
                    positionals.push(flag.to_owned());
                    index += 1;
                    continue;
                }
                match flag {
                    "--target" => {
                        target = Some(dispatch_flag_value(args, index, flag)?);
                        index += 2;
                    }
                    "--max-concurrent" => {
                        max_concurrent = Some(
                            args.get(index + 1)
                                .and_then(|value| value.parse::<u64>().ok())
                                .filter(|value| (1..=16).contains(value))
                                .ok_or("--max-concurrent must be an integer in 1..=16")?,
                        );
                        index += 2;
                    }
                    "--workspace-id" => {
                        workspace_id = Some(dispatch_flag_value(args, index, flag)?);
                        index += 2;
                    }
                    "--machine" => {
                        machine = Some(dispatch_flag_value(args, index, flag)?);
                        index += 2;
                    }
                    "--stall-after-ms" => {
                        let value = dispatch_flag_value(args, index, flag)?;
                        stall_after_ms = Some(
                            value
                                .parse::<u64>()
                                .ok()
                                .filter(|value| (60_000..=7_200_000).contains(value))
                                .ok_or_else(|| {
                                    "--stall-after-ms must be in 60000..=7200000".to_owned()
                                })?,
                        );
                        index += 2;
                    }
                    "--max-runtime-ms" => {
                        let value = dispatch_flag_value(args, index, flag)?;
                        max_runtime_ms = Some(
                            value
                                .parse::<u64>()
                                .ok()
                                .filter(|value| (60_000..=86_400_000).contains(value))
                                .ok_or_else(|| {
                                    "--max-runtime-ms must be in 60000..=86400000".to_owned()
                                })?,
                        );
                        index += 2;
                    }
                    "--on-budget" => {
                        let value = dispatch_flag_value(args, index, flag)?;
                        if value != "notify" && value != "interrupt" {
                            return Err("--on-budget must be notify or interrupt".to_owned());
                        }
                        on_budget = Some(value);
                        index += 2;
                    }
                    "--inject-task-identity" => {
                        inject_task_identity = true;
                        index += 1;
                    }
                    "--parent-session-ref" => {
                        parent_session_ref = Some(dispatch_flag_value(args, index, flag)?);
                        index += 2;
                    }
                    "--parent" => {
                        parent_target = Some(dispatch_flag_value(args, index, flag)?);
                        index += 2;
                    }
                    "--idempotency-key" => {
                        idempotency_key = Some(dispatch_flag_value(args, index, flag)?);
                        index += 2;
                    }
                    "--wait" => {
                        wait = true;
                        index += 1;
                    }
                    "--timeout-ms" => {
                        let value = dispatch_flag_value(args, index, flag)?;
                        timeout_ms = value
                            .parse::<u64>()
                            .ok()
                            .filter(|value| (1..=60_000).contains(value))
                            .ok_or_else(|| {
                                "--timeout-ms must be an integer in 1..=60000".to_owned()
                            })?;
                        index += 2;
                    }
                    "--spawn-kind" => {
                        spawn_kind = Some(dispatch_flag_value(args, index, flag)?);
                        index += 2;
                    }
                    "--spawn-workspace" => {
                        spawn_workspace = Some(dispatch_flag_value(args, index, flag)?);
                        index += 2;
                    }
                    "--spawn-cwd" => {
                        spawn_cwd = Some(dispatch_flag_value(args, index, flag)?);
                        index += 2;
                    }
                    "--spawn-name" => {
                        spawn_name = Some(dispatch_flag_value(args, index, flag)?);
                        index += 2;
                    }
                    "--spawn-tab-label" => {
                        spawn_tab_label = Some(dispatch_flag_value(args, index, flag)?);
                        index += 2;
                    }
                    "--spawn-split-from" => {
                        spawn_split_from = Some(dispatch_flag_value(args, index, flag)?);
                        index += 2;
                    }
                    "--spawn-direction" => {
                        let value = dispatch_flag_value(args, index, flag)?;
                        if value != "right" && value != "down" {
                            return Err("--spawn-direction must be right or down".to_owned());
                        }
                        spawn_direction = Some(value);
                        index += 2;
                    }
                    "--spawn-startup-timeout-ms" => {
                        let value = dispatch_flag_value(args, index, flag)?;
                        spawn_startup_timeout_ms = Some(
                            value
                                .parse::<u64>()
                                .ok()
                                .filter(|value| (1..=100_000).contains(value))
                                .ok_or_else(|| {
                                    "--spawn-startup-timeout-ms must be an integer in 1..=100000"
                                        .to_owned()
                                })?,
                        );
                        index += 2;
                    }
                    "--spawn-model" => {
                        spawn_model = Some(dispatch_flag_value(args, index, flag)?);
                        index += 2;
                    }
                    "--spawn-keep" => {
                        spawn_keep = Some(true);
                        index += 1;
                    }
                    flag => return Err(format!("unknown agent dispatch option '{flag}'")),
                }
            }
            let spawn = match spawn_kind {
                Some(kind) => Some(Box::new(AgentDispatchSpawn {
                    kind,
                    workspace: spawn_workspace,
                    cwd: spawn_cwd,
                    name: spawn_name,
                    tab_label: spawn_tab_label,
                    split_from: spawn_split_from,
                    direction: spawn_direction,
                    startup_timeout_ms: spawn_startup_timeout_ms,
                    model: spawn_model,
                    keep: spawn_keep,
                })),
                None => {
                    if spawn_workspace.is_some()
                        || spawn_cwd.is_some()
                        || spawn_name.is_some()
                        || spawn_tab_label.is_some()
                        || spawn_split_from.is_some()
                        || spawn_direction.is_some()
                        || spawn_startup_timeout_ms.is_some()
                        || spawn_model.is_some()
                        || spawn_keep.is_some()
                    {
                        return Err(
                            "agent dispatch --spawn-* options require --spawn-kind KIND".to_owned()
                        );
                    }
                    None
                }
            };
            let (target, text) = match &spawn {
                Some(_) => {
                    if target.is_some() {
                        return Err(
                            "agent dispatch --target cannot be combined with --spawn-kind"
                                .to_owned(),
                        );
                    }
                    match positionals.as_slice() {
                        [text] => (None, text.clone()),
                        _ => {
                            return Err(format!(
                                "agent dispatch --spawn-kind requires exactly one <text> positional ({USAGE})"
                            ));
                        }
                    }
                }
                None => match (target, positionals.as_slice()) {
                    (Some(target), [text]) => (Some(target), text.clone()),
                    (None, [target, text]) => (Some(target.clone()), text.clone()),
                    _ => {
                        return Err(format!(
                            "agent dispatch requires (<target> | --target <target>) <text> ({USAGE})"
                        ));
                    }
                },
            };
            if text.is_empty() || target.as_deref() == Some("") {
                return Err("agent dispatch target/text must not be empty".to_owned());
            }
            let parent_target = match &spawn {
                Some(_) => parent_target,
                None => Some(
                    parent_target
                        .filter(|value| !value.is_empty())
                        .ok_or_else(|| "--parent is required".to_owned())?,
                ),
            };
            Ok(Command::Agent(AgentCommand::Dispatch {
                target,
                text,
                spawn,
                parent_target,
                idempotency_key: idempotency_key
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| "--idempotency-key is required".to_owned())?,
                inject_task_identity,
                stall_after_ms,
                max_runtime_ms,
                on_budget,
                max_concurrent,
                workspace_id,
                machine,
                parent_session_ref,
                wait,
                timeout_ms,
            }))
        }
        Some("report") => {
            let mut task_id = None;
            let mut dispatch_id = None;
            let mut kind = None;
            let mut summary = None;
            let mut turn_id = None;
            let mut index = 1;
            while index < args.len() {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| format!("{} requires a value", args[index]))?;
                match args[index].as_str() {
                    "--task-id" => task_id = Some(value.clone()),
                    "--dispatch-id" => dispatch_id = Some(value.clone()),
                    "--kind" => kind = Some(value.clone()),
                    "--summary" => summary = Some(value.clone()),
                    "--turn-id" => turn_id = Some(value.clone()),
                    flag => return Err(format!("unknown agent report option '{flag}'")),
                }
                index += 2;
            }
            let valid_id = |value: Option<String>, flag: &str| {
                value
                    .filter(|value| !value.is_empty() && value.len() <= 128)
                    .ok_or_else(|| format!("{flag} requires a non-empty id up to 128 bytes"))
            };
            let turn_id = match turn_id {
                Some(value) if value.is_empty() || value.len() > 128 => {
                    return Err("--turn-id requires a non-empty id up to 128 bytes".to_owned());
                }
                other => other,
            };
            let kind = kind
                .filter(|value| matches!(value.as_str(), "heartbeat" | "worker_done"))
                .ok_or_else(|| "--kind requires heartbeat or worker_done".to_owned())?;
            if summary.as_ref().is_some_and(|value| {
                value
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .map(char::len_utf8)
                    .sum::<usize>()
                    > 2048
            }) {
                return Err(
                    "--summary must be at most 2048 bytes after stripping control characters"
                        .to_owned(),
                );
            }
            Ok(Command::Agent(AgentCommand::Report {
                task_id: valid_id(task_id, "--task-id")?,
                dispatch_id: valid_id(dispatch_id, "--dispatch-id")?,
                kind,
                summary,
                turn_id,
            }))
        }
        Some("status") => {
            if args.len() != 2 || args[1].is_empty() {
                return Err("agent status requires <task_id>".to_owned());
            }
            Ok(Command::Agent(AgentCommand::Status {
                task_id: args[1].clone(),
            }))
        }
        Some("ack") => {
            if args.len() != 2 || args[1].is_empty() {
                return Err("agent ack requires <task_id>".to_owned());
            }
            Ok(Command::Agent(AgentCommand::Ack {
                task_id: args[1].clone(),
            }))
        }
        Some("reclaim") => {
            if args.len() != 2 || args[1].is_empty() {
                return Err("agent reclaim requires <task_id>".to_owned());
            }
            Ok(Command::Agent(AgentCommand::Reclaim {
                task_id: args[1].clone(),
            }))
        }
        Some("inbox") => {
            let mut workspace_id = None;
            let mut parent_target = None;
            let mut include_acknowledged = false;
            let mut limit = 50_usize;
            let mut index = 1;
            while index < args.len() {
                match args[index].as_str() {
                    "--workspace" => {
                        let Some(value) = args.get(index + 1) else {
                            return Err("--workspace requires a workspace id".to_owned());
                        };
                        workspace_id = Some(value.clone());
                        index += 2;
                    }
                    "--parent" => {
                        let Some(value) = args.get(index + 1) else {
                            return Err("--parent requires a target".to_owned());
                        };
                        parent_target = Some(value.clone());
                        index += 2;
                    }
                    "--all" => {
                        include_acknowledged = true;
                        index += 1;
                    }
                    "--limit" => {
                        let Some(value) = args.get(index + 1) else {
                            return Err("--limit requires a value".to_owned());
                        };
                        limit = parse_bounded_usize(value, "--limit", 1, 512)?;
                        index += 2;
                    }
                    flag => return Err(format!("unknown agent inbox option '{flag}'")),
                }
            }
            Ok(Command::Agent(AgentCommand::Inbox {
                workspace_id,
                parent_target,
                include_acknowledged,
                limit,
            }))
        }
        Some(value) => Err(format!(
            "unknown agent command '{value}' (expected dispatch, report, status, inbox, or ack)"
        )),
        None => Err("agent requires dispatch, report, status, inbox, or ack".to_owned()),
    }
}

fn parse_browser_page(args: &[String]) -> Result<Command, String> {
    const USAGE: &str = "usage: herdr-mcp browser-page <lifecycle|action> --params-json JSON | herdr-mcp browser-page unknown <list|reconcile|archive> ...";
    let Some(kind) = args.first().map(String::as_str) else {
        return Err(USAGE.to_owned());
    };
    if matches!(kind, "help" | "--help" | "-h") {
        return Err(USAGE.to_owned());
    }
    if kind == "unknown" {
        return parse_browser_page_unknown(&args[1..]).map(Command::BrowserPage);
    }
    if args.len() != 3 || args[1] != "--params-json" || args[2].trim().is_empty() {
        return Err(USAGE.to_owned());
    }
    match kind {
        "lifecycle" => Ok(Command::BrowserPage(BrowserPageCommand::Lifecycle {
            params_json: args[2].clone(),
        })),
        "action" => Ok(Command::BrowserPage(BrowserPageCommand::Action {
            params_json: args[2].clone(),
        })),
        _ => Err(USAGE.to_owned()),
    }
}

fn parse_browser_page_unknown(args: &[String]) -> Result<BrowserPageCommand, String> {
    const USAGE: &str = "usage: herdr-mcp browser-page unknown list [--limit 1..2048] [--json] | herdr-mcp browser-page unknown <reconcile|archive> <op_id> --verdict <applied|not_applied> --evidence <text> [--operator <name>] --confirm [--json]";
    let Some(subcommand) = args.first().map(String::as_str) else {
        return Err(USAGE.to_owned());
    };
    match subcommand {
        "list" => {
            let mut limit = 100usize;
            let mut json = false;
            let mut index = 1usize;
            while index < args.len() {
                match args[index].as_str() {
                    "--limit" => {
                        let value = args
                            .get(index + 1)
                            .ok_or_else(|| "--limit requires a value".to_owned())?;
                        limit = parse_bounded_usize(
                            value,
                            "--limit",
                            1,
                            crate::state_store::BROWSER_PAGE_UNRESOLVED_CAP as usize,
                        )?;
                        index += 2;
                    }
                    "--json" => {
                        json = true;
                        index += 1;
                    }
                    flag => {
                        return Err(format!(
                            "unknown browser-page unknown list option '{flag}' ({USAGE})"
                        ));
                    }
                }
            }
            Ok(BrowserPageCommand::Unknown(
                BrowserPageUnknownCommand::List { limit, json },
            ))
        }
        "reconcile" | "archive" => {
            let mut op_id: Option<String> = None;
            let mut verdict: Option<crate::state_store::BrowserPageReconcileVerdict> = None;
            let mut evidence: Option<String> = None;
            let mut operator: Option<String> = None;
            let mut confirm = false;
            let mut json = false;
            let mut index = 1usize;
            while index < args.len() {
                let token = args[index].as_str();
                if !token.starts_with("--") {
                    if op_id.replace(token.to_owned()).is_some() {
                        return Err(format!(
                            "duplicate positional <op_id> in browser-page unknown {subcommand}"
                        ));
                    }
                    index += 1;
                    continue;
                }
                match token {
                    "--op-id" => {
                        let value = dispatch_flag_value(args, index, token)?;
                        if op_id.replace(value).is_some() {
                            return Err("duplicate --op-id".to_owned());
                        }
                        index += 2;
                    }
                    "--verdict" => {
                        let value = dispatch_flag_value(args, index, token)?;
                        let parsed =
                            crate::state_store::BrowserPageReconcileVerdict::parse(&value)?;
                        if verdict.replace(parsed).is_some() {
                            return Err("duplicate --verdict".to_owned());
                        }
                        index += 2;
                    }
                    "--evidence" | "--reason" => {
                        let value = dispatch_flag_value(args, index, token)?;
                        if evidence.replace(value).is_some() {
                            return Err("duplicate --evidence/--reason".to_owned());
                        }
                        index += 2;
                    }
                    "--operator" => {
                        let value = dispatch_flag_value(args, index, token)?;
                        if operator.replace(value).is_some() {
                            return Err("duplicate --operator".to_owned());
                        }
                        index += 2;
                    }
                    "--confirm" => {
                        confirm = true;
                        index += 1;
                    }
                    "--json" => {
                        json = true;
                        index += 1;
                    }
                    flag => {
                        return Err(format!(
                            "unknown browser-page unknown {subcommand} option '{flag}' ({USAGE})"
                        ));
                    }
                }
            }
            if !confirm {
                return Err(format!(
                    "browser-page unknown {subcommand} requires --confirm after human verification of the page state"
                ));
            }
            let op_id = op_id
                .map(|value| value.trim().to_owned())
                .filter(|value| {
                    value
                        .strip_prefix("op:browser_page_action:")
                        .is_some_and(|suffix| !suffix.is_empty())
                        && value.len() <= 128
                        && !value.chars().any(char::is_control)
                })
                .ok_or_else(|| {
                    format!(
                        "browser-page unknown {subcommand} requires a valid <op_id> starting with 'op:browser_page_action:'"
                    )
                })?;
            let verdict = verdict.ok_or_else(|| {
                format!(
                    "browser-page unknown {subcommand} requires --verdict <applied|not_applied>"
                )
            })?;
            let evidence = evidence
                .map(|value| value.trim().to_owned())
                .filter(|value| {
                    !value.is_empty() && value.len() <= 2048 && !value.chars().any(char::is_control)
                })
                .ok_or_else(|| {
                    format!(
                        "browser-page unknown {subcommand} requires non-empty --evidence <text> (1..=2048 non-control bytes)"
                    )
                })?;
            let operator = match operator {
                Some(raw) => {
                    let trimmed = raw.trim().to_owned();
                    if trimmed.is_empty()
                        || trimmed.len() > 128
                        || trimmed.chars().any(char::is_control)
                    {
                        return Err(
                            "--operator must be 1..=128 non-control bytes when provided".to_owned()
                        );
                    }
                    Some(trimmed)
                }
                None => None,
            };
            Ok(BrowserPageCommand::Unknown(
                BrowserPageUnknownCommand::Reconcile {
                    op_id,
                    verdict,
                    evidence,
                    operator,
                    json,
                },
            ))
        }
        _ => Err(USAGE.to_owned()),
    }
}
fn parse_bounded_usize(value: &str, flag: &str, min: usize, max: usize) -> Result<usize, String> {
    let value = value
        .parse::<usize>()
        .map_err(|_| format!("{flag} must be an integer"))?;
    if !(min..=max).contains(&value) {
        return Err(format!("{flag} must be between {min} and {max}"));
    }
    Ok(value)
}

fn parse_instance(args: &[String]) -> Result<Command, String> {
    match args.first().map(String::as_str) {
        Some("--help" | "-h") => Ok(Command::Help {
            section: HelpSection::Instance,
        }),
        Some("list") if args.len() == 1 => Ok(Command::Instance(InstanceCommand::List)),
        Some("reap") => {
            let [name, confirm] = &args[1..] else {
                return Err("instance reap requires: <name> --confirm".to_owned());
            };
            let id = crate::instance::InstanceId::parse(name)?;
            if !id.is_named() {
                return Err("the default instance cannot be reaped".to_owned());
            }
            if confirm != "--confirm" {
                return Err("instance reap requires --confirm".to_owned());
            }
            Ok(Command::Instance(InstanceCommand::Reap {
                name: name.clone(),
            }))
        }
        Some(value) => Err(format!(
            "unknown instance command '{value}' (expected list or reap)"
        )),
        None => Err("instance requires list or reap".to_owned()),
    }
}

fn parse_qualification(args: &[String]) -> Result<Command, String> {
    match args.first().map(String::as_str) {
        Some("--help" | "-h") => Ok(Command::Help {
            section: HelpSection::Qualification,
        }),
        Some("lock") if args.len() == 1 => Ok(Command::Qualification(QualificationCommand::Lock)),
        Some("unlock") if args.len() == 1 => {
            Ok(Command::Qualification(QualificationCommand::Unlock))
        }
        Some("status") if args.len() == 1 => {
            Ok(Command::Qualification(QualificationCommand::Status))
        }
        Some(value) => Err(format!(
            "unknown qualification command '{value}' (expected lock, unlock, or status)"
        )),
        None => Err("qualification requires lock, unlock, or status".to_owned()),
    }
}

fn parse_artifact(args: &[String]) -> Result<Command, String> {
    let Some(subcommand) = args.first().map(String::as_str) else {
        return Err("artifact requires import".to_owned());
    };
    if subcommand != "import" {
        return Err(format!("unknown artifact command '{subcommand}'"));
    }

    let mut url = None;
    let mut path = None;
    let mut expected_sha256 = None;
    let mut capability_env = crate::artifact_import::default_capability_env().to_owned();
    let mut capability_env_explicit = false;
    let mut signed_url = false;
    let mut overwrite = false;
    let mut confirm_dirty = false;
    let mut confirm_busy = false;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--url" => {
                url = Some(
                    args.get(index + 1)
                        .ok_or_else(|| "--url requires a value".to_owned())?
                        .clone(),
                );
                index += 2;
            }
            "--path" => {
                path = Some(
                    args.get(index + 1)
                        .ok_or_else(|| "--path requires a value".to_owned())?
                        .clone(),
                );
                index += 2;
            }
            "--sha256" => {
                expected_sha256 = Some(
                    args.get(index + 1)
                        .ok_or_else(|| "--sha256 requires a value".to_owned())?
                        .clone(),
                );
                index += 2;
            }
            "--capability-env" => {
                capability_env_explicit = true;
                capability_env = args
                    .get(index + 1)
                    .ok_or_else(|| "--capability-env requires a value".to_owned())?
                    .clone();
                if capability_env.is_empty()
                    || !capability_env.bytes().all(|byte| {
                        byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_'
                    })
                {
                    return Err(
                        "--capability-env must be an uppercase environment variable name"
                            .to_owned(),
                    );
                }
                index += 2;
            }
            "--signed-url" => {
                signed_url = true;
                index += 1;
            }
            "--overwrite" => {
                overwrite = true;
                index += 1;
            }
            "--confirm-dirty" => {
                confirm_dirty = true;
                index += 1;
            }
            "--confirm-busy" => {
                confirm_busy = true;
                index += 1;
            }
            value => return Err(format!("unknown artifact import argument '{value}'")),
        }
    }

    if signed_url && capability_env_explicit {
        return Err("--signed-url cannot be combined with --capability-env".to_owned());
    }

    Ok(Command::ArtifactImport(
        crate::artifact_import::ImportArgs {
            url: url.ok_or_else(|| "artifact import requires --url".to_owned())?,
            path: path.ok_or_else(|| "artifact import requires --path".to_owned())?,
            expected_sha256,
            capability_env,
            signed_url,
            overwrite,
            confirm_dirty,
            confirm_busy,
        },
    ))
}

fn parse_herdr_supervisor(args: &[String]) -> Result<Command, String> {
    let command = match args {
        [subcommand] if subcommand == "install" => HerdrSupervisorCommand::Install,
        [subcommand] if subcommand == "status" => HerdrSupervisorCommand::Status,
        [subcommand] if subcommand == "enable" => HerdrSupervisorCommand::Enable,
        [subcommand] if subcommand == "disable" => HerdrSupervisorCommand::Disable,
        [subcommand] if subcommand == "start" => HerdrSupervisorCommand::Start,
        [subcommand] if subcommand == "stop" => HerdrSupervisorCommand::Stop,
        [subcommand] if subcommand == "run" => HerdrSupervisorCommand::Run,
        [subcommand] if subcommand == "run-once" => HerdrSupervisorCommand::RunOnce,
        [subcommand] if subcommand == "uninstall" => HerdrSupervisorCommand::Uninstall,
        [] => return Err("herdr-supervisor requires install, status, enable, disable, start, stop, run-once, or uninstall".to_owned()),
        [subcommand, ..] => return Err(format!("invalid herdr-supervisor command or arguments for '{subcommand}'")),
    };
    Ok(Command::HerdrSupervisor(command))
}

fn parse_git_filter(args: &[String]) -> Result<Command, String> {
    match args {
        [command] if command == "strip-handoff" => Ok(Command::GitFilterStripHandoff),
        _ => Err("usage: herdr-mcp git-filter strip-handoff".to_owned()),
    }
}

fn parse_link(args: &[String]) -> Result<Command, String> {
    match args {
        [subcommand] if subcommand == "status" => Ok(Command::Link(LinkCommand::Status)),
        [subcommand] if subcommand == "run" => Ok(Command::Link(LinkCommand::Run)),
        [subcommand] if subcommand == "install" => Ok(Command::Link(LinkCommand::Install)),
        [subcommand] if subcommand == "uninstall" => Ok(Command::Link(LinkCommand::Uninstall)),
        [subcommand, ..] if subcommand == "cutover" => parse_link_cutover(&args[1..]),
        [subcommand, ..] if subcommand == "seal" => parse_link_seal(&args[1..]),
        [subcommand, ..] if subcommand == "migrate-runtime-control" => {
            parse_link_migrate_runtime_control(&args[1..])
        }
        [] => Err(
            "link requires status, run, install, uninstall, cutover, seal, or migrate-runtime-control"
                .to_owned(),
        ),
        [subcommand] => Err(format!(
            "unknown link command '{subcommand}' (status|run|install|uninstall|cutover|seal|migrate-runtime-control)"
        )),
        _ => Err(
            "link accepts status, run, install, uninstall, cutover [--dry-run|--execute|--rollback], seal [...], or migrate-runtime-control [--dry-run|--write-staging|--apply]"
                .to_owned(),
        ),
    }
}

fn parse_link_cutover(args: &[String]) -> Result<Command, String> {
    use crate::link::CutoverMode;

    let mut dry_run = false;
    let mut execute = false;
    let mut rollback = false;
    for arg in args {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            "--execute" => execute = true,
            "--rollback" => rollback = true,
            value => {
                return Err(format!(
                    "unknown link cutover argument '{value}' (expected --dry-run, --execute, or --rollback)"
                ));
            }
        }
    }
    let selected = [dry_run, execute, rollback]
        .into_iter()
        .filter(|value| *value)
        .count();
    if selected > 1 {
        return Err(
            "link cutover accepts only one of --dry-run, --execute, or --rollback (default is dry-run)"
                .to_owned(),
        );
    }
    let mode = if execute {
        CutoverMode::Execute
    } else if rollback {
        CutoverMode::Rollback
    } else {
        CutoverMode::DryRun
    };
    Ok(Command::Link(LinkCommand::Cutover { mode }))
}

fn parse_link_seal(args: &[String]) -> Result<Command, String> {
    use crate::link::SealMode;

    if args.is_empty() {
        return Ok(Command::Link(LinkCommand::Seal {
            mode: SealMode::Status,
        }));
    }
    if args.first().map(String::as_str) == Some("adopt-existing-rust") {
        let mut acknowledged = false;
        let mut reason = None;
        let mut index = 1;
        while index < args.len() {
            match args[index].as_str() {
                "--ack" => acknowledged = true,
                "--reason" => {
                    index += 1;
                    let value = args.get(index).ok_or_else(|| {
                        "link seal adopt-existing-rust --reason requires a value".to_owned()
                    })?;
                    reason = Some(value.clone());
                }
                other => {
                    return Err(format!(
                        "unknown link seal adopt-existing-rust argument: {other}"
                    ));
                }
            }
            index += 1;
        }
        return Ok(Command::Link(LinkCommand::Seal {
            mode: SealMode::AdoptExistingRust {
                acknowledged,
                reason: reason.unwrap_or_default(),
            },
        }));
    }
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["status"] => Ok(Command::Link(LinkCommand::Seal {
            mode: SealMode::Status,
        })),
        ["record", "--dual-uat"] => Ok(Command::Link(LinkCommand::Seal {
            mode: SealMode::RecordDualUat,
        })),
        ["record", "--rollback-uat"] => Ok(Command::Link(LinkCommand::Seal {
            mode: SealMode::RecordRollbackUat,
        })),
        ["--dry-run"] => Ok(Command::Link(LinkCommand::Seal {
            mode: SealMode::DryRun,
        })),
        ["--execute"] => Ok(Command::Link(LinkCommand::Seal {
            mode: SealMode::Execute,
        })),
        _ => Err(
            "link seal accepts status | record --dual-uat | record --rollback-uat | adopt-existing-rust --ack --reason <reason> | --dry-run | --execute"
                .to_owned(),
        ),
    }
}

fn parse_link_migrate_runtime_control(args: &[String]) -> Result<Command, String> {
    use crate::link::MigrateMode;

    let mut dry_run = false;
    let mut write_staging = false;
    let mut apply = false;
    for arg in args {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            "--write-staging" => write_staging = true,
            "--apply" => apply = true,
            value => {
                return Err(format!(
                    "unknown link migrate-runtime-control argument '{value}' (expected --dry-run, --write-staging, or --apply)"
                ));
            }
        }
    }
    let selected = [dry_run, write_staging, apply]
        .into_iter()
        .filter(|value| *value)
        .count();
    if selected > 1 {
        return Err(
            "link migrate-runtime-control accepts only one of --dry-run, --write-staging, or --apply (default is dry-run)"
                .to_owned(),
        );
    }
    let mode = if apply {
        MigrateMode::Apply
    } else if write_staging {
        MigrateMode::WriteStaging
    } else {
        MigrateMode::DryRun
    };
    Ok(Command::Link(LinkCommand::MigrateRuntimeControl { mode }))
}

fn parse_worker(args: &[String]) -> Result<Command, String> {
    match args.first().map(String::as_str) {
        Some("--help" | "-h") => Ok(Command::Help {
            section: HelpSection::Worker,
        }),
        Some("list") if args.len() == 1 => Ok(Command::Worker(WorkerCommand::List)),
        Some("bootstrap") if args.len() == 1 => Ok(Command::Worker(WorkerCommand::Bootstrap)),
        Some("update") if args.len() == 1 => Ok(Command::Worker(WorkerCommand::Update)),
        Some("pair") => parse_worker_pair(&args[1..]),
        Some("enroll") => parse_worker_enroll(&args[1..]),
        Some("connect") => parse_worker_connect(&args[1..]),
        Some("self-claim") => parse_worker_self_claim(&args[1..]),
        Some("rename") => parse_worker_rename(&args[1..]),
        Some("revoke") => parse_worker_revoke(&args[1..]),
        Some("credential-repair") => parse_worker_credential_repair(&args[1..]),
        Some(value) => Err(format!(
            "unknown worker command '{value}' (expected list, bootstrap, update, pair, enroll, connect, self-claim, rename, revoke, or credential-repair)"
        )),
        None => Err(
            "worker requires list, bootstrap, update, pair, enroll, connect, self-claim, rename, revoke, or credential-repair"
                .to_owned(),
        ),
    }
}

fn parse_device_alias(args: &[String]) -> Result<Command, String> {
    match args.first().map(String::as_str) {
        Some("--help" | "-h") => Ok(Command::Help {
            section: HelpSection::Worker,
        }),
        Some("list") if args.len() == 1 => Ok(Command::Worker(WorkerCommand::List)),
        Some("pair") => parse_worker_pair(&args[1..]),
        Some("rename") => parse_worker_rename(&args[1..]),
        Some("revoke") => parse_worker_revoke(&args[1..]),
        Some(value) => Err(format!(
            "device '{value}' is not implemented yet; supported commands are list, pair, rename, and revoke"
        )),
        None => Err("device requires list, pair, rename, or revoke".to_owned()),
    }
}

fn parse_connector(args: &[String]) -> Result<Command, String> {
    match args.first().map(String::as_str) {
        Some("--help" | "-h") => Ok(Command::Help {
            section: HelpSection::Connector,
        }),
        Some("list") => match &args[1..] {
            [] => Ok(Command::Worker(WorkerCommand::ConnectorList {
                include_all: false,
            })),
            [flag] if flag == "--all" => Ok(Command::Worker(WorkerCommand::ConnectorList {
                include_all: true,
            })),
            [flag] if flag == "--help" || flag == "-h" => Ok(Command::Help {
                section: HelpSection::Connector,
            }),
            _ => Err("connector list accepts only --all or --help".to_owned()),
        },
        Some("inspect") => parse_connector_inspect(&args[1..]),
        Some("client") => parse_connector_client(&args[1..]),
        Some("approve") => {
            let [request_id] = &args[1..] else {
                return Err("connector approve requires exactly one approval request id; the 6-digit code is entered interactively".to_owned());
            };
            if !valid_connector_approval_request_id(request_id) {
                return Err("connector approve requires a valid approval request id".to_owned());
            }
            Ok(Command::Worker(WorkerCommand::ConnectorApprove {
                request_id: request_id.clone(),
            }))
        }
        Some("cancel") => {
            let [request_id] = &args[1..] else {
                return Err("connector cancel requires exactly one approval request id".to_owned());
            };
            if !valid_connector_approval_request_id(request_id) {
                return Err("connector cancel requires a valid approval request id".to_owned());
            }
            Ok(Command::Worker(WorkerCommand::ConnectorCancel {
                request_id: request_id.clone(),
            }))
        }
        Some("revoke") => {
            let [connector_id, confirm] = &args[1..] else {
                return Err(
                    "connector revoke requires: <connector-id> --confirm (connector ids begin with conn_)"
                        .to_owned(),
                );
            };
            validate_connector_id(connector_id)?;
            if confirm != "--confirm" {
                return Err("connector revoke requires --confirm".to_owned());
            }
            Ok(Command::Worker(WorkerCommand::ConnectorRevoke {
                connector_id: connector_id.clone(),
            }))
        }
        Some("revoke-client") => {
            let [client_id, confirm] = &args[1..] else {
                return Err("connector revoke-client requires: <client-id> --confirm".to_owned());
            };
            let client_id = client_id.trim();
            if client_id.is_empty() || client_id.starts_with('-') || client_id.len() > 4096 {
                return Err("connector revoke-client requires a valid client id".to_owned());
            }
            if confirm != "--confirm" {
                return Err("connector revoke-client requires --confirm because all credentials for that client are invalidated immediately".to_owned());
            }
            Ok(Command::Worker(WorkerCommand::ConnectorClientRevoke {
                client_id: client_id.to_owned(),
            }))
        }
        Some("label") => parse_connector_label(&args[1..]),
        Some("planner-control") => {
            let usage = "connector planner-control requires list or <approve|revoke> <request-id> --confirm";
            let (action, request_id) = match &args[1..] {
                [action] if action == "list" => (action.clone(), None),
                [action, id, confirm]
                    if matches!(action.as_str(), "approve" | "revoke") && confirm == "--confirm"
                        && id.starts_with("pcr_") && id.len() == 47
                        && id[4..].chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-')) =>
                {
                    (action.clone(), Some(id.clone()))
                }
                _ => return Err(usage.to_owned()),
            };
            Ok(Command::Worker(WorkerCommand::ConnectorPlannerControl { action, request_id }))
        }
        Some("webchat-control") => parse_connector_webchat_control(&args[1..]),
        Some("page-assist") => {
            if let Some(parsed) = crate::grant_migration::parse_cli(&args[1..]) {
                // #626/#630: orphans list and migrate dry run are read-only Edge
                // reads; --confirm runs the device-scoped write path.
                return match parsed? {
                    crate::grant_migration::MigrateCli::Migrate { from, to, confirm: true, idempotency_key, plan_digest } => {
                        Ok(Command::Worker(WorkerCommand::ConnectorPageAssistMigrate {
                            from,
                            to,
                            idempotency_key,
                            plan_digest,
                        }))
                    }
                    crate::grant_migration::MigrateCli::Migrate { from, to, .. } => {
                        Ok(Command::Worker(WorkerCommand::ConnectorPageAssistOrphans {
                            from: Some(from),
                            to: Some(to),
                            device_id: None,
                        }))
                    }
                    crate::grant_migration::MigrateCli::Orphans => {
                        Ok(Command::Worker(WorkerCommand::ConnectorPageAssistOrphans { from: None, to: None, device_id: None }))
                    }
                    crate::grant_migration::MigrateCli::OrphansForDevice { device_id } => {
                        Ok(Command::Worker(WorkerCommand::ConnectorPageAssistOrphans {
                            from: None,
                            to: None,
                            device_id: Some(device_id),
                        }))
                    }
                };
            }
            let [action, connector_id, device_id, endpoint_ref, confirm] = &args[1..] else {
                return Err("connector page-assist requires: <allow|deny> <connector-id> <device-id> <endpoint-ref> --confirm".to_owned());
            };
            let allowed = match action.as_str() {
                "allow" => true,
                "deny" => false,
                _ => return Err("connector page-assist action must be allow or deny".to_owned()),
            };
            let connector_id = normalize_connector_selector(connector_id).map_err(|_| {
                "connector page-assist requires a connector id or an unambiguous platform-account label"
                    .to_owned()
            })?;
            if device_id.starts_with('-') || device_id.trim().is_empty() || device_id.len() > 64 {
                return Err("connector page-assist requires a valid device id".to_owned());
            }
            if endpoint_ref.starts_with('-') || endpoint_ref.trim().is_empty() || endpoint_ref.len() > 96 {
                return Err("connector page-assist requires a valid endpoint ref".to_owned());
            }
            // Page Assist is per-endpoint authority only. A wildcard endpoint
            // is accepted by a pre-#713 Edge and derives device-wide WebChat
            // control from it, so it is refused before it can be stored.
            if endpoint_ref.trim() == crate::mcp::WEBCHAT_CONTROL_DEVICE_SCOPE_ENDPOINT {
                return Err(
                    "connector page-assist requires a concrete endpoint ref: a wildcard endpoint would derive device-wide WebChat control"
                        .to_owned(),
                );
            }
            if confirm != "--confirm" {
                return Err("connector page-assist requires --confirm".to_owned());
            }
            Ok(Command::Worker(WorkerCommand::ConnectorPageAssist {
                connector_id,
                device_id: device_id.clone(),
                endpoint_ref: endpoint_ref.clone(),
                allowed,
            }))
        }
        Some("prune-stale") => parse_connector_prune_stale(&args[1..]),
        Some(value) => Err(format!(
            "unknown connector command '{value}' (expected list, inspect, approve, cancel, revoke, prune-stale, client, revoke-client, label, webchat-control, planner-control, or page-assist)"
        )),
        None => {
            Err("connector requires list, inspect, approve, cancel, revoke, prune-stale, client, revoke-client, label, webchat-control, planner-control, or page-assist".to_owned())
        }
    }
}

fn parse_connector_inspect(args: &[String]) -> Result<Command, String> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return Ok(Command::Help {
            section: HelpSection::Connector,
        });
    }
    let usage = "connector inspect requires: <connector-id|approval-request-id> [--json]";
    let mut target_id: Option<String> = None;
    let mut json = false;
    for arg in args {
        if arg == "--json" {
            if json {
                return Err(usage.to_owned());
            }
            json = true;
        } else if arg.starts_with('-') || target_id.is_some() {
            return Err(usage.to_owned());
        } else {
            target_id = Some(arg.clone());
        }
    }
    let Some(target) = target_id else {
        return Err(usage.to_owned());
    };
    let valid = if target.starts_with("conn_") {
        validate_connector_id(&target).is_ok()
    } else {
        valid_connector_approval_request_id(&target)
    };
    if !valid {
        return Err(
            "connector inspect requires a valid conn_ connector id or approval request id"
                .to_owned(),
        );
    }
    Ok(Command::Worker(WorkerCommand::ConnectorInspect {
        target_id: target,
        json,
    }))
}

fn validate_managed_https_redirect_uri(raw: &str) -> Result<(), String> {
    if raw.is_empty()
        || raw.len() > 2048
        || raw.contains('*')
        || raw.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(
            "connector client create: --redirect-uri must be an exact HTTPS URL without wildcards"
                .to_owned(),
        );
    }
    let parsed = url::Url::parse(raw).map_err(|_| {
        "connector client create: --redirect-uri must be a valid HTTPS URL".to_owned()
    })?;
    if parsed.scheme() != "https"
        || parsed.host_str().unwrap_or("").is_empty()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err(
            "connector client create: --redirect-uri must use https:// with no fragment or embedded credentials"
                .to_owned(),
        );
    }
    Ok(())
}

fn validate_oauth_client_selector(raw: &str, command_label: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.len() > 256
        || trimmed
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(format!("{command_label} requires a valid client id"));
    }
    Ok(trimmed.to_owned())
}

fn parse_connector_client(args: &[String]) -> Result<Command, String> {
    match args.first().map(String::as_str) {
        Some("--help" | "-h") => Ok(Command::Help {
            section: HelpSection::Connector,
        }),
        Some("create") => parse_connector_client_create(&args[1..]),
        Some("list") => {
            if args[1..].iter().any(|arg| arg == "--help" || arg == "-h") {
                return Ok(Command::Help {
                    section: HelpSection::Connector,
                });
            }
            let mut include_all = false;
            let mut json = false;
            for arg in &args[1..] {
                match arg.as_str() {
                    "--all" if !include_all => include_all = true,
                    "--json" if !json => json = true,
                    _ => {
                        return Err(
                            "connector client list accepts only [--all] [--json] or --help"
                                .to_owned(),
                        );
                    }
                }
            }
            Ok(Command::Worker(WorkerCommand::ConnectorClientList {
                include_all,
                json,
            }))
        }
        Some("inspect") => {
            if args[1..].iter().any(|arg| arg == "--help" || arg == "-h") {
                return Ok(Command::Help {
                    section: HelpSection::Connector,
                });
            }
            let usage = "connector client inspect requires: <client-id> [--json]";
            let mut client_id: Option<String> = None;
            let mut json = false;
            for arg in &args[1..] {
                if arg == "--json" {
                    if json {
                        return Err(usage.to_owned());
                    }
                    json = true;
                } else if arg.starts_with('-') || client_id.is_some() {
                    return Err(usage.to_owned());
                } else {
                    client_id = Some(validate_oauth_client_selector(
                        arg,
                        "connector client inspect",
                    )?);
                }
            }
            let Some(client_id) = client_id else {
                return Err(usage.to_owned());
            };
            Ok(Command::Worker(WorkerCommand::ConnectorClientInspect {
                client_id,
                json,
            }))
        }
        Some("rotate") => {
            if args[1..].iter().any(|arg| arg == "--help" || arg == "-h") {
                return Ok(Command::Help {
                    section: HelpSection::Connector,
                });
            }
            let usage = "connector client rotate requires: <client-id> --confirm [--json]";
            let mut client_id: Option<String> = None;
            let mut confirm = false;
            let mut json = false;
            for arg in &args[1..] {
                match arg.as_str() {
                    "--confirm" if !confirm => confirm = true,
                    "--json" if !json => json = true,
                    _ if arg.starts_with('-') || client_id.is_some() => {
                        return Err(usage.to_owned());
                    }
                    _ => {
                        client_id = Some(validate_oauth_client_selector(
                            arg,
                            "connector client rotate",
                        )?);
                    }
                }
            }
            let Some(client_id) = client_id else {
                return Err(usage.to_owned());
            };
            if !confirm {
                return Err(
                    "connector client rotate requires --confirm because the previous secret is invalidated immediately"
                        .to_owned(),
                );
            }
            Ok(Command::Worker(WorkerCommand::ConnectorClientRotate {
                client_id,
                json,
            }))
        }
        Some("revoke") => {
            if args[1..].iter().any(|arg| arg == "--help" || arg == "-h") {
                return Ok(Command::Help {
                    section: HelpSection::Connector,
                });
            }
            let usage = "connector client revoke requires: <client-id> --confirm [--json]";
            let mut client_id: Option<String> = None;
            let mut confirm = false;
            let mut json = false;
            for arg in &args[1..] {
                match arg.as_str() {
                    "--confirm" if !confirm => confirm = true,
                    "--json" if !json => json = true,
                    _ if arg.starts_with('-') || client_id.is_some() => {
                        return Err(usage.to_owned());
                    }
                    _ => {
                        client_id = Some(validate_oauth_client_selector(
                            arg,
                            "connector client revoke",
                        )?);
                    }
                }
            }
            let Some(client_id) = client_id else {
                return Err(usage.to_owned());
            };
            if !confirm {
                return Err(
                    "connector client revoke requires --confirm because all credentials for that client are invalidated immediately"
                        .to_owned(),
                );
            }
            Ok(Command::Worker(
                WorkerCommand::ConnectorClientRevokeManaged { client_id, json },
            ))
        }
        Some(other) => Err(format!(
            "unknown connector client command '{other}' (expected create, list, inspect, rotate, or revoke)"
        )),
        None => {
            Err("connector client requires create, list, inspect, rotate, or revoke".to_owned())
        }
    }
}

fn parse_connector_client_create(args: &[String]) -> Result<Command, String> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return Ok(Command::Help {
            section: HelpSection::Connector,
        });
    }
    let usage = "connector client create requires: --name NAME --redirect-uri HTTPS_URL [--redirect-uri HTTPS_URL ...] [--token-auth client_secret_post|client_secret_basic] [--json]";
    let mut name: Option<String> = None;
    let mut redirect_uris: Vec<String> = Vec::new();
    let mut token_auth: Option<String> = None;
    let mut json = false;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--name" => {
                if name.is_some() {
                    return Err("connector client create accepts --name only once".to_owned());
                }
                let raw = args.get(idx + 1).ok_or_else(|| usage.to_owned())?;
                let trimmed = raw.trim();
                if trimmed.is_empty()
                    || trimmed.len() > 256
                    || trimmed.chars().any(char::is_control)
                {
                    return Err(
                        "connector client create requires a non-empty --name (at most 256 bytes, no control characters)"
                            .to_owned(),
                    );
                }
                name = Some(trimmed.to_owned());
                idx += 2;
            }
            "--redirect-uri" => {
                let raw = args.get(idx + 1).ok_or_else(|| usage.to_owned())?;
                validate_managed_https_redirect_uri(raw)?;
                if !redirect_uris.iter().any(|existing| existing == raw) {
                    if redirect_uris.len() >= 16 {
                        return Err(
                            "connector client create accepts at most 16 --redirect-uri entries"
                                .to_owned(),
                        );
                    }
                    redirect_uris.push(raw.clone());
                }
                idx += 2;
            }
            "--token-auth" => {
                if token_auth.is_some() {
                    return Err("connector client create accepts --token-auth only once".to_owned());
                }
                let raw = args.get(idx + 1).ok_or_else(|| usage.to_owned())?;
                if raw != "client_secret_post" && raw != "client_secret_basic" {
                    return Err(
                        "connector client create: --token-auth must be client_secret_post or client_secret_basic"
                            .to_owned(),
                    );
                }
                token_auth = Some(raw.clone());
                idx += 2;
            }
            "--json" => {
                if json {
                    return Err(usage.to_owned());
                }
                json = true;
                idx += 1;
            }
            other => {
                return Err(format!(
                    "connector client create: unexpected argument '{other}' ({usage})"
                ));
            }
        }
    }
    let Some(name) = name else {
        return Err(usage.to_owned());
    };
    if redirect_uris.is_empty() {
        return Err(usage.to_owned());
    }
    Ok(Command::Worker(WorkerCommand::ConnectorClientCreate {
        name,
        redirect_uris,
        token_auth: token_auth.unwrap_or_else(|| "client_secret_post".to_owned()),
        json,
    }))
}

fn parse_connector_prune_stale(args: &[String]) -> Result<Command, String> {
    let mut dry_run = false;
    let mut confirm = false;
    let mut idle_days = 14_u64;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--dry-run" => dry_run = true,
            "--confirm" => confirm = true,
            "--idle-days" => {
                index += 1;
                let raw = args.get(index).ok_or_else(|| {
                    "connector prune-stale: --idle-days requires a positive integer".to_owned()
                })?;
                let parsed = raw.parse::<u64>().map_err(|_| {
                    "connector prune-stale: --idle-days requires a positive integer".to_owned()
                })?;
                if parsed == 0 || parsed > 3650 {
                    return Err(
                        "connector prune-stale: --idle-days must be between 1 and 3650".to_owned(),
                    );
                }
                idle_days = parsed;
            }
            "--help" | "-h" => {
                return Ok(Command::Help {
                    section: HelpSection::Connector,
                });
            }
            other => {
                return Err(format!(
                    "connector prune-stale: unexpected argument '{other}' (expected --dry-run, --confirm, or --idle-days <days>)"
                ));
            }
        }
        index += 1;
    }
    if dry_run && confirm {
        return Err(
            "connector prune-stale accepts either --dry-run or --confirm, not both".to_owned(),
        );
    }
    Ok(Command::Worker(WorkerCommand::ConnectorPruneStale {
        confirm,
        idle_days,
    }))
}

fn parse_automation(args: &[String]) -> Result<Command, String> {
    match args.first().map(String::as_str) {
        Some("--help" | "-h") => Ok(Command::Help {
            section: HelpSection::Automation,
        }),
        Some("create") => parse_automation_create(&args[1..]),
        Some("list") if args.len() == 1 => Ok(Command::Worker(WorkerCommand::AutomationList)),
        Some("rotate") => {
            let [client_id, confirm] = &args[1..] else {
                return Err("automation rotate requires: <client-id> --confirm".to_owned());
            };
            validate_automation_client_id(client_id)?;
            if confirm != "--confirm" {
                return Err("automation rotate requires --confirm because the old secret is invalidated immediately".to_owned());
            }
            Ok(Command::Worker(WorkerCommand::AutomationRotate {
                client_id: client_id.clone(),
            }))
        }
        Some("revoke") => {
            let [client_id, confirm] = &args[1..] else {
                return Err("automation revoke requires: <client-id> --confirm".to_owned());
            };
            validate_automation_client_id(client_id)?;
            if confirm != "--confirm" {
                return Err(
                    "automation revoke requires --confirm because revocation is immediate"
                        .to_owned(),
                );
            }
            Ok(Command::Worker(WorkerCommand::AutomationRevoke {
                client_id: client_id.clone(),
            }))
        }
        Some(value) => Err(format!(
            "unknown automation command '{value}' (expected create, list, rotate, or revoke)"
        )),
        None => Err("automation requires create, list, rotate, or revoke".to_owned()),
    }
}

fn parse_automation_create(args: &[String]) -> Result<Command, String> {
    let mut name = None;
    let mut device = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--name" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "automation create requires --name NAME".to_owned())?
                    .trim()
                    .to_owned();
                if value.is_empty() || value.len() > 256 {
                    return Err("automation --name must contain 1..256 characters".to_owned());
                }
                name = Some(value);
                index += 2;
            }
            "--device" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| {
                        "automation create requires --device <device-id-or-unique-name>".to_owned()
                    })?
                    .trim()
                    .to_owned();
                if value.is_empty() || value.len() > 512 {
                    return Err(
                        "automation --device must name a bound target device (id or unique name)"
                            .to_owned(),
                    );
                }
                device = Some(value);
                index += 2;
            }
            value => {
                return Err(format!(
                    "unknown automation create argument '{value}' (expected --name NAME and --device DEVICE)"
                ));
            }
        }
    }
    let name = name.ok_or_else(|| {
        "automation create requires --name and --device; no silent device selection".to_owned()
    })?;
    let device = device.ok_or_else(|| {
        "automation create requires --device <device-id-or-unique-name>; a target device must be chosen explicitly".to_owned()
    })?;
    Ok(Command::Worker(WorkerCommand::AutomationCreate {
        name,
        device,
    }))
}

fn parse_connector_label(args: &[String]) -> Result<Command, String> {
    let usage =
        "connector label requires: <connector-id> <platform-account> | <connector-id> --clear";
    match args {
        [connector_id, flag] if flag == "--clear" => {
            validate_connector_id(connector_id)?;
            Ok(Command::Worker(WorkerCommand::ConnectorLabel {
                connector_id: connector_id.clone(),
                platform_account: None,
            }))
        }
        [connector_id, platform_account] => {
            validate_connector_id(connector_id)?;
            let Some(platform_account) = crate::mcp::normalize_platform_account(platform_account)
            else {
                return Err(
                    "connector label requires <platform>-<account-email>, for example grokbot-owner@example.com"
                        .to_owned(),
                );
            };
            Ok(Command::Worker(WorkerCommand::ConnectorLabel {
                connector_id: connector_id.clone(),
                platform_account: Some(platform_account),
            }))
        }
        _ => Err(usage.to_owned()),
    }
}

fn parse_connector_webchat_control(args: &[String]) -> Result<Command, String> {
    let usage = "connector webchat-control requires: <allow|deny> <connector-id-or-platform-account> <device-id> <endpoint-ref> <provider> [<account-ref>] --confirm, or <allow-device|deny-device> <connector-id-or-platform-account> <device-id> --confirm";
    if let [action, selector, device_id, confirm] = args
        && matches!(action.as_str(), "allow-device" | "deny-device")
    {
        let connector_id = normalize_connector_selector(selector)?;
        validate_webchat_device_id(device_id)?;
        if confirm != "--confirm" {
            return Err("connector webchat-control requires --confirm".to_owned());
        }
        return Ok(Command::Worker(WorkerCommand::ConnectorWebChatControl {
            connector_id,
            device_id: device_id.clone(),
            endpoint_ref: "*".to_owned(),
            provider: "*".to_owned(),
            account_ref: "*".to_owned(),
            allowed: action == "allow-device",
            device_wide: true,
        }));
    }
    // account-ref is optional: grants are provider-scoped (endpoint +
    // provider). A supplied account-ref is still accepted for backward
    // compatibility and stored, but does not narrow the match.
    let provider_scope = crate::mcp::WEBCHAT_CONTROL_PROVIDER_SCOPE_ACCOUNT.to_owned();
    let (action, selector, device_id, endpoint_ref, provider, account_ref, confirm) = match args {
        [
            action,
            selector,
            device_id,
            endpoint_ref,
            provider,
            account_ref,
            confirm,
        ] => (
            action,
            selector,
            device_id,
            endpoint_ref.as_str(),
            provider.as_str(),
            account_ref.as_str(),
            confirm,
        ),
        [action, selector, device_id, endpoint_ref, provider, confirm] => (
            action,
            selector,
            device_id,
            endpoint_ref.as_str(),
            provider.as_str(),
            provider_scope.as_str(),
            confirm,
        ),
        _ => return Err(usage.to_owned()),
    };
    let allowed = match action.as_str() {
        "allow" => true,
        "deny" => false,
        _ => {
            return Err("connector webchat-control action must be allow or deny".to_owned());
        }
    };
    let connector_id = normalize_connector_selector(selector)?;
    validate_webchat_device_id(device_id)?;
    if endpoint_ref.starts_with('-') || endpoint_ref.trim().is_empty() || endpoint_ref.len() > 96 {
        return Err("connector webchat-control requires a valid endpoint ref".to_owned());
    }
    // Device scope must use allow-device/deny-device (which routes through the
    // credential-authenticated owner gate): the per-endpoint allow/deny path
    // never accepts a wildcard endpoint.
    if endpoint_ref == crate::mcp::WEBCHAT_CONTROL_DEVICE_SCOPE_ENDPOINT {
        return Err(
            "connector webchat-control device scope requires allow-device or deny-device"
                .to_owned(),
        );
    }
    if provider.starts_with('-') || provider.trim().is_empty() || provider.len() > 32 {
        return Err("connector webchat-control requires a valid provider".to_owned());
    }
    if account_ref.starts_with('-') || account_ref.trim().is_empty() || account_ref.len() > 96 {
        return Err("connector webchat-control requires a valid account ref".to_owned());
    }
    if confirm != "--confirm" {
        return Err("connector webchat-control requires --confirm".to_owned());
    }
    Ok(Command::Worker(WorkerCommand::ConnectorWebChatControl {
        connector_id,
        device_id: device_id.clone(),
        endpoint_ref: endpoint_ref.to_owned(),
        provider: provider.to_owned(),
        account_ref: account_ref.to_owned(),
        allowed,
        device_wide: false,
    }))
}

fn explicit_connector_selector(connector_id: &str) -> bool {
    connector_id.starts_with("conn_")
        && (13..=133).contains(&connector_id.len())
        && connector_id
            .chars()
            .skip(5)
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
}

fn normalize_connector_selector(value: &str) -> Result<String, String> {
    if explicit_connector_selector(value) {
        return Ok(value.to_owned());
    }
    if let Some(label) = crate::mcp::normalize_platform_account(value) {
        return Ok(label);
    }
    Err("connector selector must be a conn_ id or a platform-account label".to_owned())
}

fn validate_webchat_device_id(device_id: &str) -> Result<(), String> {
    if device_id.starts_with('-') || device_id.trim().is_empty() || device_id.len() > 64 {
        Err("connector webchat-control requires a valid device id".to_owned())
    } else {
        Ok(())
    }
}

fn valid_connector_approval_request_id(request_id: &str) -> bool {
    !request_id.is_empty()
        && request_id.len() <= 256
        && request_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn validate_connector_id(connector_id: &str) -> Result<(), String> {
    // Edge uses a randomBase64Url suffix; we only require a plausible length
    // rather than an exact one (which would break if Edge changes suffix width).
    let valid = connector_id.starts_with("conn_")
        && connector_id.len() >= 12
        && connector_id.len() <= 4096
        && connector_id[5..]
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if valid {
        Ok(())
    } else {
        Err("connector id must be a valid conn_ identifier".to_owned())
    }
}

fn validate_automation_client_id(client_id: &str) -> Result<(), String> {
    let valid = client_id.starts_with("svc_")
        && (12..=132).contains(&client_id.len())
        && client_id[4..]
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if valid {
        Ok(())
    } else {
        Err("automation client id must be a valid svc_ identifier".to_owned())
    }
}

fn parse_worker_pair(args: &[String]) -> Result<Command, String> {
    let mut ttl_seconds = 600_u64;
    let mut name = None;
    let mut recover_device_id = None;
    let mut direct_only = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--ttl-seconds" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--ttl-seconds requires 60..600".to_owned())?;
                ttl_seconds = value
                    .parse::<u64>()
                    .map_err(|_| "--ttl-seconds requires an integer".to_owned())?;
                if !(60..=600).contains(&ttl_seconds) {
                    return Err("--ttl-seconds must be between 60 and 600".to_owned());
                }
                index += 2;
            }
            "--name" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--name requires a device name".to_owned())?;
                name = Some(
                    crate::device_name::normalize_device_display_name(value)
                        .ok_or_else(|| "--name must contain 1..128 UTF-16 code units".to_owned())?,
                );
                index += 2;
            }
            "--recover-device" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--recover-device requires an immutable device_id".to_owned())?;
                recover_device_id = Some(crate::config::normalize_device_id(value)?);
                index += 2;
            }
            "--direct-only" => {
                direct_only = true;
                index += 1;
            }
            "--code" | "--pin" => {
                return Err(
                    "pairing codes are never accepted on argv; the new device enters the code interactively"
                        .to_owned(),
                );
            }
            value if value.starts_with("--code") || value.starts_with("--pin") => {
                return Err(
                    "pairing codes are never accepted on argv; the new device enters the code interactively"
                        .to_owned(),
                );
            }
            value => {
                return Err(format!("unknown worker pair argument '{value}'"));
            }
        }
    }
    Ok(Command::Worker(WorkerCommand::Pair {
        ttl_seconds,
        name,
        recover_device_id,
        direct_only,
    }))
}

fn parse_isolated_config_dir_arg(value: &str) -> Result<std::path::PathBuf, String> {
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err("--isolated-config-dir requires a non-empty directory path".to_owned());
    }
    if value.starts_with('-') {
        return Err("--isolated-config-dir requires a directory path".to_owned());
    }
    Ok(std::path::PathBuf::from(value))
}

fn parse_enroll_machine_arg(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err("--on requires a non-empty hc machine name or id up to 128 bytes".to_owned());
    }
    if trimmed.starts_with('-')
        || trimmed.contains('/')
        || trimmed.contains(':')
        || trimmed
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(
            "--on machine name must not contain whitespace, control chars, '/', ':', or leading '-'"
                .to_owned(),
        );
    }
    Ok(trimmed.to_owned())
}

fn parse_worker_enroll(args: &[String]) -> Result<Command, String> {
    let mut machine = None;
    let mut ttl_seconds = 600_u64;
    let mut name = None;
    let mut recover_device_id = None;
    let mut pairing_via_relay = false;
    let mut direct_only = false;
    let mut isolated_config_dir = None;
    let mut remote_binary = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--on" => {
                if machine.is_some() {
                    return Err("--on may be specified at most once".to_owned());
                }
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--on requires a target hc machine name".to_owned())?;
                machine = Some(parse_enroll_machine_arg(value)?);
                index += 2;
            }
            "--ttl-seconds" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--ttl-seconds requires 60..600".to_owned())?;
                ttl_seconds = value
                    .parse::<u64>()
                    .map_err(|_| "--ttl-seconds requires an integer".to_owned())?;
                if !(60..=600).contains(&ttl_seconds) {
                    return Err("--ttl-seconds must be between 60 and 600".to_owned());
                }
                index += 2;
            }
            "--name" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--name requires a device name".to_owned())?;
                name = Some(
                    crate::device_name::normalize_device_display_name(value)
                        .ok_or_else(|| "--name must contain 1..128 UTF-16 code units".to_owned())?,
                );
                index += 2;
            }
            "--recover-device" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--recover-device requires an immutable device_id".to_owned())?;
                recover_device_id = Some(crate::config::normalize_device_id(value)?);
                index += 2;
            }
            "--pairing-via-relay" => {
                pairing_via_relay = true;
                index += 1;
            }
            "--direct-only" => {
                direct_only = true;
                index += 1;
            }
            "--isolated-config-dir" => {
                if isolated_config_dir.is_some() {
                    return Err("--isolated-config-dir may be specified at most once".to_owned());
                }
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--isolated-config-dir requires a directory path".to_owned())?;
                isolated_config_dir = Some(parse_isolated_config_dir_arg(value)?);
                index += 2;
            }
            "--remote-binary" => {
                if remote_binary.is_some() {
                    return Err("--remote-binary may be specified at most once".to_owned());
                }
                let value = args.get(index + 1).ok_or_else(|| {
                    "--remote-binary requires an absolute path to the remote herdr-mcp binary"
                        .to_owned()
                })?;
                let validated = crate::worker::validate_remote_binary_path(value)?;
                remote_binary = Some(std::path::PathBuf::from(validated));
                index += 2;
            }
            "--code" | "--pin" => {
                return Err(
                    "pairing codes are never accepted on argv; worker enroll delivers pairing secrets only over stdin"
                        .to_owned(),
                );
            }
            value if value.starts_with("--code") || value.starts_with("--pin") => {
                return Err(
                    "pairing codes are never accepted on argv; worker enroll delivers pairing secrets only over stdin"
                        .to_owned(),
                );
            }
            "--pairing-address" => {
                return Err(
                    "pairing addresses are never accepted on argv for worker enroll".to_owned(),
                );
            }
            value if value.starts_with("--pairing-address") => {
                return Err(
                    "pairing addresses are never accepted on argv for worker enroll".to_owned(),
                );
            }
            "--enrollment-file" => {
                return Err(
                    "the enrollment-file flow was replaced by pairing; use `worker enroll --on <machine>`"
                        .to_owned(),
                );
            }
            "--edge-origin" => {
                return Err(
                    "--edge-origin is not needed; worker enroll uses the local default instance Worker origin"
                        .to_owned(),
                );
            }
            value => {
                return Err(format!("unknown worker enroll argument '{value}'"));
            }
        }
    }
    if direct_only && pairing_via_relay {
        return Err(
            "worker enroll --direct-only cannot be combined with --pairing-via-relay".to_owned(),
        );
    }
    Ok(Command::Worker(WorkerCommand::Enroll {
        machine: machine.ok_or_else(|| "worker enroll requires --on <machine>".to_owned())?,
        ttl_seconds,
        name,
        recover_device_id,
        pairing_via_relay,
        direct_only,
        isolated_config_dir,
        remote_binary,
    }))
}

fn parse_worker_connect(args: &[String]) -> Result<Command, String> {
    let mut pairing_address = None;
    let mut pairing_stdin = false;
    let mut name = None;
    let mut pairing_via_relay = false;
    let mut direct_only = false;
    let mut isolated_config_dir = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--pairing-stdin" => {
                pairing_stdin = true;
                index += 1;
            }
            "--name" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--name requires a device name".to_owned())?;
                name = Some(
                    crate::device_name::normalize_device_display_name(value)
                        .ok_or_else(|| "--name must contain 1..128 UTF-16 code units".to_owned())?,
                );
                index += 2;
            }
            "--pairing-via-relay" => {
                pairing_via_relay = true;
                index += 1;
            }
            "--direct-only" => {
                direct_only = true;
                index += 1;
            }
            "--isolated-config-dir" => {
                if isolated_config_dir.is_some() {
                    return Err("--isolated-config-dir may be specified at most once".to_owned());
                }
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--isolated-config-dir requires a directory path".to_owned())?;
                isolated_config_dir = Some(parse_isolated_config_dir_arg(value)?);
                index += 2;
            }
            "--code" | "--pin" => {
                return Err(
                    "pairing codes are never accepted on argv; enter the code interactively"
                        .to_owned(),
                );
            }
            value if value.starts_with("--code") || value.starts_with("--pin") => {
                return Err(
                    "pairing codes are never accepted on argv; enter the code interactively"
                        .to_owned(),
                );
            }
            "--enrollment-file" => {
                return Err(
                    "the enrollment-file flow was replaced by pairing; use `worker connect <pairing-address>`"
                        .to_owned(),
                );
            }
            "--edge-origin" => {
                return Err(
                    "--edge-origin is not needed; the pairing address carries the Worker origin"
                        .to_owned(),
                );
            }
            value if value.starts_with('-') => {
                return Err(format!("unknown worker connect argument '{value}'"));
            }
            value => {
                if pairing_address.is_some() {
                    return Err("worker connect accepts exactly one pairing address".to_owned());
                }
                pairing_address = Some(value.to_owned());
                index += 1;
            }
        }
    }
    if direct_only && pairing_via_relay {
        return Err(
            "worker connect --direct-only cannot be combined with --pairing-via-relay".to_owned(),
        );
    }
    if pairing_stdin && pairing_address.is_some() {
        return Err(
            "pairing address must be supplied on stdin when --pairing-stdin is set, not on argv"
                .to_owned(),
        );
    }
    if !pairing_stdin && pairing_address.is_none() {
        return Err("worker connect requires a pairing address".to_owned());
    }
    Ok(Command::Worker(WorkerCommand::Connect {
        pairing_address,
        pairing_stdin,
        name,
        pairing_via_relay,
        direct_only,
        isolated_config_dir,
    }))
}

fn parse_worker_self_claim(args: &[String]) -> Result<Command, String> {
    match args {
        [] => Ok(Command::Worker(WorkerCommand::SelfClaim { json: false })),
        [flag] if flag == "--json" => Ok(Command::Worker(WorkerCommand::SelfClaim { json: true })),
        [other] => Err(format!("unknown worker self-claim argument '{other}'")),
        _ => Err("worker self-claim accepts only optional --json".to_owned()),
    }
}

fn parse_worker_rename(args: &[String]) -> Result<Command, String> {
    let [name] = args else {
        return Err("worker rename requires exactly one new device name".to_owned());
    };
    if name.starts_with('-') {
        return Err(format!("unknown worker rename argument '{name}'"));
    }
    let name = crate::device_name::normalize_device_display_name(name)
        .ok_or_else(|| "device name must contain 1..128 UTF-16 code units".to_owned())?;
    Ok(Command::Worker(WorkerCommand::Rename { name }))
}

fn parse_worker_credential_repair(args: &[String]) -> Result<Command, String> {
    match args {
        [action] if action == "prepare" => Ok(Command::Worker(WorkerCommand::CredentialRepairPrepare)),
        [action, confirm] if action == "finalize" && confirm == "--confirm" => {
            Ok(Command::Worker(WorkerCommand::CredentialRepairFinalize))
        }
        [action, device_id, verifier, confirm]
            if action == "apply" && confirm == "--confirm" =>
        {
            let device_id = crate::config::normalize_device_id(device_id)?;
            if verifier.len() != 64
                || !verifier.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
            {
                return Err("credential repair verifier must be exactly 64 lowercase hexadecimal characters".to_owned());
            }
            Ok(Command::Worker(WorkerCommand::CredentialRepairApply {
                device_id,
                credential_verifier_sha256: verifier.clone(),
            }))
        }
        [action, ..] if action == "finalize" => Err(
            "worker credential-repair finalize requires --confirm because it switches the production Link credential service"
                .to_owned(),
        ),
        [action, ..] if action == "apply" => Err(
            "worker credential-repair apply requires: <device-id> <sha256-verifier> --confirm"
                .to_owned(),
        ),
        _ => Err(
            "worker credential-repair requires prepare, apply <device-id> <sha256-verifier> --confirm, or finalize --confirm"
                .to_owned(),
        ),
    }
}

fn parse_worker_revoke(args: &[String]) -> Result<Command, String> {
    let mut device_id = None;
    let mut confirm = false;
    let mut isolated_config_dir = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--confirm" => {
                if confirm {
                    return Err("worker revoke accepts --confirm at most once".to_owned());
                }
                confirm = true;
                index += 1;
            }
            "--isolated-config-dir" => {
                if isolated_config_dir.is_some() {
                    return Err("--isolated-config-dir may be specified at most once".to_owned());
                }
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--isolated-config-dir requires a directory path".to_owned())?;
                isolated_config_dir = Some(parse_isolated_config_dir_arg(value)?);
                index += 2;
            }
            value if value.starts_with('-') => {
                return Err(format!("unknown worker revoke argument '{value}'"));
            }
            value => {
                if device_id.is_some() {
                    return Err(
                        "worker revoke requires: <device-id> --confirm [--isolated-config-dir DIR]; revocation is permanent"
                            .to_owned(),
                    );
                }
                device_id = Some(value.to_owned());
                index += 1;
            }
        }
    }
    let device_id = device_id.ok_or_else(|| {
        "worker revoke requires: <device-id> --confirm; revocation is permanent".to_owned()
    })?;
    if !confirm {
        return Err("worker revoke requires --confirm because revocation is permanent".to_owned());
    }
    let device_id = crate::config::normalize_device_id(&device_id)?;
    Ok(Command::Worker(WorkerCommand::Revoke {
        device_id,
        isolated_config_dir,
    }))
}

fn parse_config(args: &[String]) -> Result<Command, String> {
    match args {
        [] => Ok(Command::Config(ConfigCommand::Show)),
        [subcommand] if subcommand == "path" => Ok(Command::Config(ConfigCommand::Path)),
        [subcommand] if subcommand == "show" => Ok(Command::Config(ConfigCommand::Show)),
        [subcommand] if subcommand == "init" => {
            Ok(Command::Config(ConfigCommand::Init { edge_origin: None }))
        }
        [subcommand, flag, origin] if subcommand == "init" && flag == "--edge-origin" => {
            Ok(Command::Config(ConfigCommand::Init {
                edge_origin: Some(origin.clone()),
            }))
        }
        [subcommand, origin] if subcommand == "set-edge-origin" => {
            Ok(Command::Config(ConfigCommand::SetEdgeOrigin {
                edge_origin: origin.clone(),
            }))
        }
        [subcommand] => Err(format!("unknown config command '{subcommand}'")),
        _ => Err(
            "config accepts path, show, init [--edge-origin https://host], or set-edge-origin https://host"
                .to_owned(),
        ),
    }
}

fn parse_semantic(args: &[String]) -> Result<Command, String> {
    match args.first().map(String::as_str) {
        Some("help" | "--help" | "-h") if args.len() == 1 => Ok(Command::Help {
            section: HelpSection::Semantic,
        }),
        Some("status") => match &args[1..] {
            [] => Ok(Command::Semantic(SemanticCommand::Status { json: false })),
            [flag] if flag == "--json" => {
                Ok(Command::Semantic(SemanticCommand::Status { json: true }))
            }
            _ => Err("usage: herdr-mcp semantic status [--json]".to_owned()),
        },
        Some("setup") => parse_semantic_setup(&args[1..]),
        Some("remove") => match &args[1..] {
            [name] if !name.starts_with('-') => Ok(Command::Semantic(SemanticCommand::Remove {
                name: name.clone(),
            })),
            _ => Err("usage: herdr-mcp semantic remove <route-name>".to_owned()),
        },
        Some(value) => Err(format!(
            "unknown semantic command '{value}' (expected status, setup, or remove)"
        )),
        None => Ok(Command::Help {
            section: HelpSection::Semantic,
        }),
    }
}

fn parse_semantic_setup(args: &[String]) -> Result<Command, String> {
    let mut name = None;
    let mut protocol = None;
    let mut url = None;
    let mut model = None;
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        if matches!(flag, "--api-key" | "--key") {
            return Err(
                "API keys are never accepted on argv; semantic setup reads the key privately"
                    .to_owned(),
            );
        }
        let value = args
            .get(index + 1)
            .ok_or_else(|| format!("{flag} requires a value"))?
            .clone();
        let target = match flag {
            "--name" => &mut name,
            "--protocol" => &mut protocol,
            "--url" => &mut url,
            "--model" => &mut model,
            _ => return Err(format!("unknown semantic setup option '{flag}'")),
        };
        if target.replace(value).is_some() {
            return Err(format!("duplicate semantic setup option '{flag}'"));
        }
        index += 2;
    }
    Ok(Command::Semantic(SemanticCommand::Setup {
        name,
        protocol,
        url,
        model,
    }))
}

fn no_extra(args: &[String], command: Command) -> Result<Command, String> {
    if args.len() == 1 {
        Ok(command)
    } else {
        Err(format!("unexpected argument '{}'", args[1]))
    }
}

fn parse_scan(args: &[String]) -> Result<Command, String> {
    let mut json = false;
    let mut refresh = false;
    let mut probe = false;
    for arg in args {
        match arg.as_str() {
            "--json" if !json => json = true,
            "--refresh" if !refresh => refresh = true,
            "--probe" if !probe => probe = true,
            "--json" | "--refresh" | "--probe" => {
                return Err(format!("duplicate scan argument '{arg}'"));
            }
            value => {
                return Err(format!(
                    "unknown scan argument '{value}' (expected --json, --refresh, or --probe)"
                ));
            }
        }
    }
    Ok(Command::Scan {
        json,
        refresh,
        probe,
    })
}

fn parse_profile(args: &[String]) -> Result<Command, String> {
    match args {
        [subcommand, flag, file] if subcommand == "check" && flag == "--file" => {
            Ok(Command::ProfileCheck { file: file.clone() })
        }
        [] => Err("profile requires check --file <profile.json>".to_owned()),
        [subcommand, ..] => Err(format!(
            "invalid profile command or arguments for '{subcommand}'"
        )),
    }
}

fn parse_dev(args: &[String]) -> Result<Command, String> {
    if args.is_empty() {
        return Ok(Command::Dev(DevCommand::Status));
    }
    if args[0] == "status" {
        if args.len() != 1 {
            return Err("dev status does not accept extra arguments".to_owned());
        }
        return Ok(Command::Dev(DevCommand::Status));
    }
    if args[0] == "rollback" {
        if args.len() != 1 {
            return Err("dev rollback does not accept extra arguments".to_owned());
        }
        return Ok(Command::Dev(DevCommand::Rollback));
    }
    #[cfg(target_os = "macos")]
    if args[0] == "activate-single-host-worker" {
        return parse_dev_activate_single_host_worker(&args[1..]);
    }

    // Compatibility: old `herdr-mcp dev --dry-run` means native `dev sync --dry-run`.
    let option_start = if args[0] == "sync" { 1 } else { 0 };
    if option_start == 0 && !args[0].starts_with('-') {
        return Err(format!(
            "unknown dev command '{}' (expected sync | status | rollback)",
            args[0]
        ));
    }
    let mut dry_run = false;
    let mut allow_dirty = false;
    for arg in &args[option_start..] {
        match arg.as_str() {
            "--dry-run" if !dry_run => dry_run = true,
            "--allow-dirty" if !allow_dirty => allow_dirty = true,
            "--dry-run" | "--allow-dirty" => {
                return Err(format!("duplicate dev sync argument '{arg}'"));
            }
            value => return Err(format!("unknown dev sync argument '{value}'")),
        }
    }
    Ok(Command::Dev(DevCommand::Sync {
        dry_run,
        allow_dirty,
    }))
}

#[cfg(target_os = "macos")]
fn parse_dev_activate_single_host_worker(args: &[String]) -> Result<Command, String> {
    let mut payload: Option<std::path::PathBuf> = None;
    let mut version: Option<String> = None;
    let mut source_commit: Option<String> = None;
    let mut trigger: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--payload" => {
                if payload.is_some() {
                    return Err("duplicate dev activate-single-host-worker --payload".to_owned());
                }
                let value = args
                    .get(index + 1)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        "dev activate-single-host-worker --payload requires a value".to_owned()
                    })?;
                payload = Some(std::path::PathBuf::from(value));
                index += 2;
            }
            "--version" => {
                if version.is_some() {
                    return Err("duplicate dev activate-single-host-worker --version".to_owned());
                }
                let value = args
                    .get(index + 1)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        "dev activate-single-host-worker --version requires a value".to_owned()
                    })?;
                version = Some(value.clone());
                index += 2;
            }
            "--source-commit" => {
                if source_commit.is_some() {
                    return Err(
                        "duplicate dev activate-single-host-worker --source-commit".to_owned()
                    );
                }
                let value = args
                    .get(index + 1)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        "dev activate-single-host-worker --source-commit requires a value"
                            .to_owned()
                    })?;
                source_commit = Some(value.clone());
                index += 2;
            }
            "--trigger" => {
                if trigger.is_some() {
                    return Err("duplicate dev activate-single-host-worker --trigger".to_owned());
                }
                let value = args
                    .get(index + 1)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        "dev activate-single-host-worker --trigger requires a value".to_owned()
                    })?;
                if !matches!(value.as_str(), "dev_sync" | "dev_rollback") {
                    return Err(format!(
                        "invalid dev activate-single-host-worker --trigger '{value}' (expected dev_sync or dev_rollback)"
                    ));
                }
                trigger = Some(value.clone());
                index += 2;
            }
            other => {
                return Err(format!(
                    "unknown dev activate-single-host-worker argument '{other}'"
                ));
            }
        }
    }
    let payload =
        payload.ok_or_else(|| "dev activate-single-host-worker requires --payload".to_owned())?;
    let version =
        version.ok_or_else(|| "dev activate-single-host-worker requires --version".to_owned())?;
    let trigger =
        trigger.ok_or_else(|| "dev activate-single-host-worker requires --trigger".to_owned())?;
    Ok(Command::Dev(DevCommand::ActivateSingleHostWorker {
        payload,
        version,
        source_commit,
        trigger,
    }))
}

// The default stays `None` so dispatch resolves the same `runtime.port`
// `link run` targets; an explicit `--port` always wins.
fn parse_candidate(args: &[String]) -> Result<Command, String> {
    let mut port = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--port" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "candidate --port requires a value".to_owned())?;
                port = Some(
                    value
                        .parse::<u16>()
                        .ok()
                        .filter(|value| *value > 0)
                        .ok_or_else(|| "candidate --port must be 1..65535".to_owned())?,
                );
                index += 2;
            }
            value => return Err(format!("unknown candidate argument '{value}'")),
        }
    }
    Ok(Command::Candidate { port })
}

fn parse_host(args: &[String]) -> Result<Command, String> {
    let Some((subcommand, rest)) = args.split_first() else {
        return Err(
            "usage: herdr-mcp host <run [--port 8873] | migrate [--dry-run | --execute [--force | --app] | --restore-bare | --restore-split]>"
                .to_owned(),
        );
    };
    match subcommand.as_str() {
        "run" => {
            let mut port = 8873_u16;
            let mut index = 0;
            while index < rest.len() {
                match rest[index].as_str() {
                    "--port" => {
                        let value = rest
                            .get(index + 1)
                            .ok_or_else(|| "host run --port requires a value".to_owned())?;
                        port = value
                            .parse::<u16>()
                            .map_err(|_| "host run --port must be 0..65535".to_owned())?;
                        index += 2;
                    }
                    value => return Err(format!("unknown host run argument '{value}'")),
                }
            }
            Ok(Command::Host(HostCommand::Run { port }))
        }
        "migrate" => {
            let mut dry_run = false;
            let mut execute = false;
            let mut force_tcc = false;
            let mut restore_split = false;
            let mut restore_bare = false;
            let mut app = false;
            for arg in rest {
                match arg.as_str() {
                    "--dry-run" => dry_run = true,
                    "--execute" => execute = true,
                    "--force" => force_tcc = true,
                    "--restore-split" => restore_split = true,
                    "--restore-bare" => restore_bare = true,
                    "--app" => app = true,
                    value => return Err(format!("unknown host migrate argument '{value}'")),
                }
            }
            if restore_bare && (dry_run || execute || force_tcc || app || restore_split) {
                return Err(
                    "host migrate --restore-bare cannot be combined with --dry-run, --execute, --force, --app, or --restore-split"
                        .to_owned(),
                );
            }
            if restore_split && (dry_run || execute || force_tcc) {
                return Err(
                    "host migrate --restore-split cannot be combined with --dry-run, --execute, or --force"
                        .to_owned(),
                );
            }
            if dry_run && (execute || force_tcc) {
                return Err(
                    "host migrate --dry-run cannot be combined with --execute or --force"
                        .to_owned(),
                );
            }
            if force_tcc && !execute {
                return Err("host migrate --force requires --execute".to_owned());
            }
            if app && (restore_split || dry_run || force_tcc) {
                return Err(
                    "host migrate --app cannot be combined with --dry-run, --force, or --restore-split"
                        .to_owned(),
                );
            }
            if app && !execute {
                return Err("host migrate --app requires --execute".to_owned());
            }
            Ok(Command::Host(HostCommand::Migrate {
                execute,
                force_tcc,
                restore_split,
                restore_bare,
                app,
            }))
        }
        other => Err(format!(
            "unknown host subcommand '{other}' (expected: run, migrate)"
        )),
    }
}

fn parse_service(args: &[String]) -> Result<Command, String> {
    match args {
        [subcommand] if subcommand == "install" => Ok(Command::Service(ServiceCommand::Install {
            adopt_node: false,
        })),
        [subcommand, flag] if subcommand == "install" && flag == "--adopt-node" => {
            Ok(Command::Service(ServiceCommand::Install {
                adopt_node: true,
            }))
        }
        [subcommand] if subcommand == "status" => Ok(Command::Service(ServiceCommand::Status)),
        [subcommand] if subcommand == "start" => Ok(Command::Service(ServiceCommand::Start)),
        [subcommand] if subcommand == "stop" => Ok(Command::Service(ServiceCommand::Stop)),
        [subcommand] if subcommand == "restart" => Ok(Command::Service(ServiceCommand::Restart)),
        [subcommand] if subcommand == "rollback" => Ok(Command::Service(ServiceCommand::Rollback)),
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        [subcommand, flag] if subcommand == "rollback" && flag == "--restore-split" => {
            Ok(Command::Service(ServiceCommand::RestoreSplit))
        }
        [subcommand] if subcommand == "uninstall" => {
            Ok(Command::Service(ServiceCommand::Uninstall))
        }
        [
            subcommand,
            transaction_flag,
            transaction_id,
            parent_flag,
            parent_pid,
        ] if subcommand == "__guardian"
            && transaction_flag == "--transaction"
            && parent_flag == "--parent-pid" =>
        {
            let parent_pid = parent_pid
                .parse::<u32>()
                .ok()
                .filter(|value| *value > 0)
                .ok_or_else(|| {
                    "service __guardian --parent-pid must be a positive integer".to_owned()
                })?;
            Ok(Command::Service(ServiceCommand::Guardian {
                transaction_id: transaction_id.clone(),
                parent_pid,
            }))
        }
        [] => Err(
            "service requires install, status, start, stop, restart, rollback, or uninstall"
                .to_owned(),
        ),
        [subcommand, ..] => Err(format!(
            "invalid service command or arguments for '{subcommand}'"
        )),
    }
}

fn parse_permissions(args: &[String]) -> Result<Command, String> {
    use crate::macos_permissions::PermissionsCommand;
    match args {
        [subcommand] if subcommand == "status" => {
            Ok(Command::Permissions(PermissionsCommand::Status {
                json: false,
            }))
        }
        [subcommand, flag] if subcommand == "status" && flag == "--json" => {
            Ok(Command::Permissions(PermissionsCommand::Status {
                json: true,
            }))
        }
        [subcommand] if subcommand == "grant" => {
            Ok(Command::Permissions(PermissionsCommand::Grant))
        }
        [subcommand] if subcommand == "setup" => {
            Ok(Command::Permissions(PermissionsCommand::Setup {
                upgrade_broker: false,
            }))
        }
        [subcommand, flag] if subcommand == "setup" && flag == "--upgrade-broker" => {
            Ok(Command::Permissions(PermissionsCommand::Setup {
                upgrade_broker: true,
            }))
        }
        [subcommand] if subcommand == "verify" => {
            Ok(Command::Permissions(PermissionsCommand::Verify))
        }
        [] => Err(
            "permissions requires status [--json], grant, setup [--upgrade-broker], or verify"
                .to_owned(),
        ),
        [subcommand, ..] => Err(format!(
            "invalid permissions command or arguments for '{subcommand}'"
        )),
    }
}

fn parse_tcc_broker(args: &[String]) -> Result<Command, String> {
    match args {
        [subcommand] if subcommand == "install" => {
            Ok(Command::TccBroker(TccBrokerCommand::Install {
                force: false,
            }))
        }
        [subcommand, flag] if subcommand == "install" && flag == "--force" => {
            Ok(Command::TccBroker(TccBrokerCommand::Install {
                force: true,
            }))
        }
        [subcommand] if subcommand == "status" => Ok(Command::TccBroker(TccBrokerCommand::Status)),
        [subcommand] if subcommand == "uninstall" => {
            Ok(Command::TccBroker(TccBrokerCommand::Uninstall))
        }
        [] => Err("tcc-broker requires install [--force], status, or uninstall".to_owned()),
        [subcommand, ..] => Err(format!(
            "invalid tcc-broker command or arguments for '{subcommand}'"
        )),
    }
}

fn parse_update(args: &[String]) -> Result<Command, String> {
    match args {
        [subcommand] if subcommand == "check" => {
            Ok(Command::Update(UpdateCommand::Check { manifest_url: None }))
        }
        [subcommand, flag, value] if subcommand == "check" && flag == "--manifest" => {
            Ok(Command::Update(UpdateCommand::Check {
                manifest_url: Some(value.clone()),
            }))
        }
        [subcommand, rest @ ..] if subcommand == "apply" => parse_update_apply(rest),
        [flag, rest @ ..]
            if flag == "--with-worker" || flag == "--manifest" || flag == "--force" =>
        {
            let mut flags = vec![flag.clone()];
            flags.extend(rest.iter().cloned());
            parse_update_apply(&flags)
        }
        [subcommand] if subcommand == "major-apply" => {
            Ok(Command::Update(UpdateCommand::MajorApply))
        }
        [subcommand] if subcommand == "major-rollback" => {
            Ok(Command::Update(UpdateCommand::MajorRollback))
        }
        [subcommand] if subcommand == "cleanup-major-backup" => {
            Ok(Command::Update(UpdateCommand::CleanupMajorBackup {
                confirm: false,
            }))
        }
        [subcommand, flag] if subcommand == "cleanup-major-backup" && flag == "--confirm" => {
            Ok(Command::Update(UpdateCommand::CleanupMajorBackup {
                confirm: true,
            }))
        }
        [subcommand] if subcommand == "repair" => Ok(Command::Update(UpdateCommand::Repair)),
        [subcommand] if subcommand == "auto" => Ok(Command::Update(UpdateCommand::Auto)),
        [subcommand] if subcommand == "status" => Ok(Command::Update(UpdateCommand::Status)),
        [subcommand, flag, value] if subcommand == "worker" && flag == "--job" => {
            Ok(Command::Update(UpdateCommand::Worker {
                job_id: value.clone(),
            }))
        }
        [subcommand, flag, value, recover_flag]
            if subcommand == "worker"
                && flag == "--job"
                && recover_flag == "--bridge-handoff-recovery" =>
        {
            Ok(Command::Update(UpdateCommand::BridgeHandoffRecover {
                job_id: value.clone(),
            }))
        }
        [] => Ok(Command::Update(UpdateCommand::Apply {
            manifest_url: None,
            with_worker: false,
            force: false,
        })),
        [subcommand, ..] => Err(format!(
            "invalid update command or arguments for '{subcommand}'"
        )),
    }
}

fn parse_update_apply(args: &[String]) -> Result<Command, String> {
    let mut manifest_url = None;
    let mut with_worker = false;
    let mut force = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--with-worker" => {
                if with_worker {
                    return Err("duplicate --with-worker flag".to_owned());
                }
                with_worker = true;
                index += 1;
            }
            "--force" => {
                if force {
                    return Err("duplicate --force flag".to_owned());
                }
                force = true;
                index += 1;
            }
            "--manifest" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--manifest requires a URL".to_owned())?;
                if manifest_url.is_some() {
                    return Err("duplicate --manifest flag".to_owned());
                }
                manifest_url = Some(value.clone());
                index += 2;
            }
            flag => return Err(format!("invalid update apply argument '{flag}'")),
        }
    }
    Ok(Command::Update(UpdateCommand::Apply {
        manifest_url,
        with_worker,
        force,
    }))
}

fn parse_native_host(args: &[String]) -> Result<Command, String> {
    if args.is_empty() {
        return Err(
            "native-host requires install, status, uninstall, rollback, dev enable|disable, or use store|standalone|dev"
                .to_owned(),
        );
    }
    match args[0].as_str() {
        "install" => Ok(Command::NativeHost(NativeHostCommand::Install {
            user_data_dirs: parse_user_data_dir_flags(&args[1..])?,
        })),
        "status" => {
            reject_native_host_user_data_dir(&args[1..])?;
            Ok(Command::NativeHost(NativeHostCommand::Status))
        }
        "uninstall" => {
            reject_native_host_user_data_dir(&args[1..])?;
            Ok(Command::NativeHost(NativeHostCommand::Uninstall))
        }
        "rollback" => {
            reject_native_host_user_data_dir(&args[1..])?;
            Ok(Command::NativeHost(NativeHostCommand::Rollback))
        }
        "dev" => parse_native_host_dev(&args[1..]),
        "use" => parse_native_host_use(&args[1..]),
        subcommand if args.len() == 1 => Err(format!("unknown native-host command '{subcommand}'")),
        _ => Err("invalid native-host command or arguments".to_owned()),
    }
}

fn parse_native_host_dev(args: &[String]) -> Result<Command, String> {
    if args
        .iter()
        .any(|arg| arg == "--user-data-dir" || arg.starts_with("--user-data-dir="))
    {
        return Err(
            "--user-data-dir is only valid for native-host install and native-host use".to_owned(),
        );
    }
    match args {
        [action] if action == "enable" => Ok(Command::NativeHost(NativeHostCommand::DevEnable {
            path: None,
        })),
        [action, path] if action == "enable" => {
            Ok(Command::NativeHost(NativeHostCommand::DevEnable {
                path: Some(path.clone()),
            }))
        }
        [action] if action == "disable" => Ok(Command::NativeHost(NativeHostCommand::DevDisable)),
        _ => Err("invalid native-host command or arguments".to_owned()),
    }
}

fn parse_native_host_use(args: &[String]) -> Result<Command, String> {
    let Some(channel) = args.first() else {
        return Err("invalid native-host command or arguments".to_owned());
    };
    let user_data_dirs = parse_user_data_dir_flags(&args[1..])?;
    let command = match channel.as_str() {
        "store" => NativeHostCommand::UseStore { user_data_dirs },
        "standalone" => NativeHostCommand::UseStandalone { user_data_dirs },
        "dev" => NativeHostCommand::UseDev { user_data_dirs },
        _ => return Err("invalid native-host command or arguments".to_owned()),
    };
    Ok(Command::NativeHost(command))
}

fn reject_native_host_user_data_dir(args: &[String]) -> Result<(), String> {
    if args
        .iter()
        .any(|arg| arg == "--user-data-dir" || arg.starts_with("--user-data-dir="))
    {
        return Err(
            "--user-data-dir is only valid for native-host install and native-host use".to_owned(),
        );
    }
    if args.is_empty() {
        Ok(())
    } else {
        Err("invalid native-host command or arguments".to_owned())
    }
}

/// Repeatable `--user-data-dir PATH` or `--user-data-dir=PATH`.
fn parse_user_data_dir_flags(args: &[String]) -> Result<Vec<String>, String> {
    let mut dirs = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if let Some(value) = arg.strip_prefix("--user-data-dir=") {
            if value.is_empty() {
                return Err("--user-data-dir requires a path".to_owned());
            }
            dirs.push(value.to_owned());
            index += 1;
            continue;
        }
        if arg == "--user-data-dir" {
            let Some(value) = args.get(index + 1) else {
                return Err("--user-data-dir requires a path".to_owned());
            };
            if value.starts_with('-') {
                return Err("--user-data-dir requires a path".to_owned());
            }
            dirs.push(value.clone());
            index += 2;
            continue;
        }
        return Err(format!("unknown native-host option '{arg}'"));
    }
    Ok(dirs)
}

fn parse_extension(args: &[String]) -> Result<Command, String> {
    if matches!(args, [channel, action, ..] if channel == "standalone" && action == "install") {
        let mut reference = None;
        let mut path = None;
        let mut index = 2;
        while index < args.len() {
            let flag = &args[index];
            let value = args
                .get(index + 1)
                .ok_or_else(|| format!("{flag} requires a value"))?;
            match flag.as_str() {
                "--ref" => {
                    if reference.replace(value.clone()).is_some() {
                        return Err("duplicate extension standalone --ref".to_owned());
                    }
                }
                "--path" => {
                    if path.replace(value.clone()).is_some() {
                        return Err("duplicate extension standalone --path".to_owned());
                    }
                }
                _ => {
                    return Err(format!(
                        "unknown extension standalone install option '{flag}'"
                    ));
                }
            }
            index += 2;
        }
        return Ok(Command::Extension(ExtensionCommand::StandaloneInstall {
            reference,
            path,
        }));
    }
    match args {
        [channel, action] if channel == "standalone" && action == "status" => {
            Ok(Command::Extension(ExtensionCommand::StandaloneStatus))
        }
        [] => Err(
            "extension requires standalone install [--ref REF] [--path PATH] or standalone status"
                .to_owned(),
        ),
        _ => Err("invalid extension command or arguments".to_owned()),
    }
}

fn parse_extension_host(args: &[String]) -> Result<Command, String> {
    match args {
        [] => Ok(Command::ExtensionHost {
            caller_origin: String::new(),
        }),
        [caller_origin] if caller_origin.starts_with("chrome-extension://") => {
            Ok(Command::ExtensionHost {
                caller_origin: caller_origin.clone(),
            })
        }
        [value] => Err(format!("invalid extension-host caller origin '{value}'")),
        _ => Err("extension-host accepts at most one Chromium caller origin".to_owned()),
    }
}

pub fn help() -> &'static str {
    "Herdr MCP native runtime\n\n\
User path:\n\
  herdr-mcp install\n\
  herdr-mcp status [--verbose|--json]\n\
  herdr-mcp doctor [--verbose|--json|--local]  (default is concise; exit 0 = no known failure in probed layers)\n\
  herdr-mcp doctor --local  (read-only metadata snapshot: allow-listed processes, loopback ports and config file mtimes; never file contents, environment values or secrets)\n\
  herdr-mcp semantic <status|setup|remove> ...  (optional openai-chat semantic route)\n\
  herdr-mcp network repair\n\
  herdr-mcp permissions <status [--json]|grant|setup [--upgrade-broker]|verify>\n\
  herdr-mcp scan [--json] [--refresh] [--probe]\n\
  herdr-mcp agent-skill <status|sync>  (repo-fetched user-global local-agent Skill; exact runtime source identity)\n\
  herdr-mcp continuity <search|resume> ...  (durable prior-work discovery for local coding agents)\n\
  herdr-mcp agent dispatch (<target> | --target <target>) <text> --parent <target> --idempotency-key <key> [--machine <label-or-id>] [--inject-task-identity] [--parent-session-ref REF] [--stall-after-ms N] [--max-runtime-ms N] [--on-budget notify|interrupt] [--max-concurrent 1..16] [--workspace-id ID] [--wait] [--timeout-ms N]\n\
  herdr-mcp agent dispatch --spawn-kind KIND [--spawn-workspace W] [--spawn-cwd P] [--spawn-name N] [--spawn-model ALIAS] [--spawn-keep] [--spawn-tab-label L] [--spawn-split-from PANE] [--spawn-direction right|down] [--spawn-startup-timeout-ms N] <text> --idempotency-key <key> [--parent <target>] [--inject-task-identity]\n\
      Roles: @idle, @kind, @kind:idle; first idle pane only, @all rejected. --max-concurrent caps role tasks in the parent scope.\n\
      Wait timeout returns ok:true + wait.outcome:checkpoint; re-check status/inbox.\n\
  herdr-mcp agent <status --task-id ID|inbox [--workspace-id ID] [--parent TARGET] [--include-acknowledged] [--limit N]|ack --task-id ID|reclaim --task-id ID>\n\
  herdr-mcp agent gate create --task-id ID --question TEXT --option TEXT --option TEXT [--option TEXT ...]\n\
  herdr-mcp agent gate status|cancel --gate-id ID\n\
  herdr-mcp agent gate resolve --gate-id ID --resolution TEXT  (independent interactive TTY only; retype option)\n\
  herdr-mcp agent report --task-id ID --dispatch-id ID --kind heartbeat|worker_done [--turn-id ID] [--summary TEXT]  (trusted local IPC only)\n\
  herdr-mcp memory <resume|search> ...  (bounded Work Memory access for local coding agents)\n\
  herdr-mcp webchat <endpoints|resources|inspect|create|send|dispatch-status|stop|open|archive|archive-status|handoff> ...  (supported local WebChat control)\n\
  herdr-mcp profile check --file <profile.json>  (read-only desired-vs-actual workstation drift)\n\
  herdr-mcp instance list  (default + named instance inventory; default is read-only)\n\
  herdr-mcp instance reap <name> --confirm  (ownership-checked named-instance uninstall; never default)\n\
  herdr-mcp qualification <lock|unlock|status>  (hold the runtime generation during release qualification)\n\
  herdr-mcp worker bootstrap  (macOS/Linux/Windows first device; guided Cloudflare Worker + enrollment bootstrap)\n\
  herdr-mcp worker pair [--ttl-seconds 600] [--name NAME] [--recover-device DEVICE_ID] [--direct-only]  (macOS/Linux/Windows enrolled device; creates pairing or exact-device credential recovery)\n\
  herdr-mcp worker enroll --on <machine> [--ttl-seconds 600] [--name NAME] [--recover-device DEVICE_ID] [--pairing-via-relay | --direct-only] [--isolated-config-dir DIR] [--remote-binary ABS_PATH]  (macOS/Linux/Windows enrolled default instance; probes remote support before creating a pairing and delivers address+code only via stdin over hc)\n\
  herdr-mcp worker self-claim [--json]  (bind an Ed25519 keypair to the current enrolled device without re-pairing)\n\
  herdr-mcp worker credential-repair prepare|apply|finalize  (advanced headless repair; device secret never leaves the target machine)\n\
  herdr-mcp worker connect <pairing-address> [--name NAME] [--pairing-via-relay | --direct-only]  (macOS/Linux/Windows; uses the platform credential store and reads the 6-digit code as visible interactive terminal input (or one stdin line), never argv; pass --pairing-stdin to read both address and code from stdin)\n\
  herdr-mcp worker update  (existing fleet; release-matched in-place Edge reconcile)\n\
  herdr-mcp device list  (non-secret enrolled-device inventory; worker list is an alias)\n\
  herdr-mcp connector list  (enrolled-device credential; non-secret connector inventory)\n\
  herdr-mcp connector inspect <connector-id|approval-request-id> [--json]  (redacted OAuth & MCP stage checklist without secrets)\n\
  herdr-mcp connector approve <approval-request-id>  (macOS/Linux/Windows enrolled device; reads the 6-digit code interactively, never argv)\n\
  herdr-mcp connector cancel <approval-request-id>\n\
  herdr-mcp connector prune-stale [--dry-run | --confirm] [--idle-days <days>]\n\
  herdr-mcp connector revoke <connector-id> --confirm  (connector ids begin with conn_)\n\
  herdr-mcp connector client create --name NAME --redirect-uri HTTPS_URL [--redirect-uri HTTPS_URL ...] [--token-auth client_secret_post|client_secret_basic] [--json]  (registers a fleet-managed OAuth 2.0 client; secret is shown once)\n\
  herdr-mcp connector client <list [--all]|inspect <client-id>|rotate <client-id> --confirm|revoke <client-id> --confirm> [--json]\n\
  herdr-mcp connector revoke-client <client-id> --confirm  (legacy client/grant kill switch)\n\
  herdr-mcp connector planner-control list | <approve|revoke> <request-id> --confirm  (enrolled owner device)\n\
  herdr-mcp connector label <connector-id> <platform-account> | <connector-id> --clear\n\
  herdr-mcp connector webchat-control <allow|deny> <connector-id> <device-id> <endpoint-ref> <provider> [<account-ref>] --confirm\n\
  herdr-mcp connector webchat-control <allow-device|deny-device> <connector-id-or-platform-account> <device-id> --confirm\n\
  herdr-mcp connector page-assist <allow|deny> <connector-id> <device-id> <endpoint-ref> --confirm\n\
  herdr-mcp connector page-assist orphans [list] [--device-id <device-id>]\n\
  herdr-mcp connector page-assist migrate --from <connector-id> --to <connector-id> [--idempotency-key <key>] [--plan-digest <digest>] [--confirm]\n\
  herdr-mcp automation create --name NAME --device <device-id-or-unique-name>  (creates one CI/service principal bound to a device; secret is shown once)\n\
  herdr-mcp automation list\n\
  herdr-mcp automation rotate <client-id> --confirm\n\
  herdr-mcp automation revoke <client-id> --confirm\n\
  herdr-mcp update [check [--manifest URL]|apply [--manifest URL] [--with-worker] [--force]|major-apply|major-rollback|cleanup-major-backup [--confirm]|repair|auto|status]\n\
  herdr-mcp extension standalone <install [--ref REF] [--path PATH]|status>\n\
  herdr-mcp rollback  (generation rollback)\n\
  herdr-mcp reinstall  (macOS product lifecycle; Linux repair uses herdr-mcp install)\n\
  herdr-mcp uninstall  (macOS product lifecycle; Linux removal uses service uninstall)\n\
  herdr-mcp lang [auto|en|zh|ja]  (or pass --lang <en|zh|ja> before any command)\n\n\
Same-machine UAT isolation (macOS launchd path):\n\
  herdr-mcp --instance uat install\n\
  HERDR_MCP_INSTANCE=uat herdr-mcp doctor\n\
  Named macOS instances use distinct LaunchAgent labels, a non-8772 port, and\n\
  ~/.config/herdr-mcp-<name>. They never rewrite ~/.local/bin/herdr-mcp.\n\n\
Advanced / internal:\n\
  herdr-mcp version [--json]\n\
  herdr-mcp mcp-stdio [--print-config]\n\
  herdr-mcp config [path|show|init [--edge-origin https://host]|set-edge-origin https://host]\n\
  herdr-mcp service <install [--adopt-node]|status|start|stop|restart|rollback|uninstall>\n\
  herdr-mcp service rollback --restore-split  (Linux & Windows; explicit topology rollback)\n\
  herdr-mcp host run [--port PORT]\n\
  herdr-mcp host migrate [--dry-run | --execute [--force | --app] | --restore-bare | --restore-split]\n\
  herdr-mcp herdr-supervisor <install|status|enable|disable|start|stop|uninstall>\n\
  herdr-mcp link status\n\
  herdr-mcp link run\n\
  herdr-mcp link install\n\
  herdr-mcp link uninstall\n\
  herdr-mcp link cutover [--dry-run|--execute|--rollback]\n\
  herdr-mcp link seal [status|record --dual-uat|record --rollback-uat|adopt-existing-rust --ack --reason REASON|--dry-run|--execute]\n\
  herdr-mcp link migrate-runtime-control [--dry-run|--write-staging|--apply]\n\
  herdr-mcp browser-page <lifecycle|action> --params-json JSON\n\
  herdr-mcp browser-page unknown list [--limit N] [--json]\n\
  herdr-mcp tcc-broker <install [--force]|status|uninstall>\n\
  herdr-mcp native-host install [--user-data-dir PATH]...\n\
  herdr-mcp native-host <status|uninstall|rollback>\n\
  herdr-mcp native-host dev <enable [PATH]|disable>\n\
  herdr-mcp native-host use <store|standalone|dev> [--user-data-dir PATH]...\n\
  herdr-mcp extension-host [chrome-extension://.../]\n\
  herdr-mcp artifact import --url HTTPS_URL --path PROJECT_PATH [--sha256 HEX] [--capability-env NAME | --signed-url] [--overwrite] [--confirm-dirty] [--confirm-busy]\n\
  herdr-mcp dev [status]\n\
  herdr-mcp dev sync [--dry-run] [--allow-dirty]\n\
  herdr-mcp dev rollback\n\
  herdr-mcp candidate [--port PORT]  (default: 8873, or an explicit config.json runtime.port)\n\n\
Notes: link run/install/uninstall retain the dev.herdr-mcp.link-rust-candidate soak path; link cutover defaults to dry-run plan/validate only; link migrate-runtime-control --apply requires HERDR_LINK_MIGRATE_RUNTIME_CONTROL=1. Run 'herdr-mcp <command> --help' for per-command usage.\n"
}

pub fn topic_help(topic: &str) -> &'static str {
    match topic {
        "status" => {
            "Usage: herdr-mcp status [--verbose|--json]\n\nShow local runtime, backend, TCC, semantic, and WebChat grant status.\n"
        }
        "doctor" => {
            "Usage: herdr-mcp doctor [--verbose|--json|--local]\n\nDiagnose local runtime, MCP endpoints, Edge connectivity, and repair steps.\n"
        }
        "config" => {
            "Usage: herdr-mcp config [path|show|init [--edge-origin https://host]|set-edge-origin https://host]\n"
        }
        "service" => {
            "Usage: herdr-mcp service <install [--adopt-node]|status|start|stop|restart|rollback [--restore-split]|uninstall>\n"
        }
        "link" => {
            "Usage: herdr-mcp link <status|run|install|uninstall|cutover|seal|migrate-runtime-control> ...\n"
        }
        "update" => {
            "Usage: herdr-mcp update [check [--manifest URL]|apply [--manifest URL] [--with-worker] [--force]|major-apply|major-rollback|cleanup-major-backup [--confirm]|repair|auto|status]\n"
        }
        "permissions" => {
            "Usage: herdr-mcp permissions <status [--json]|grant|setup [--upgrade-broker]|verify>\n"
        }
        "scan" => "Usage: herdr-mcp scan [--json] [--refresh] [--probe]\n",
        "profile" => "Usage: herdr-mcp profile check --file <profile.json>\n",
        "agent" => "Usage: herdr-mcp agent <dispatch|status|inbox|ack|reclaim|gate|report> ...\n",
        "agent-skill" => "Usage: herdr-mcp agent-skill <status|sync>\n",
        "browser-page" => {
            "Usage: herdr-mcp browser-page <lifecycle|action> --params-json JSON\n       herdr-mcp browser-page unknown list [--limit N] [--json]\n"
        }
        "dev" => "Usage: herdr-mcp dev [status|sync [--dry-run] [--allow-dirty]|rollback]\n",
        "host" => {
            "Usage: herdr-mcp host <run [--port PORT]|migrate [--dry-run|--execute [--force|--app]|--restore-bare|--restore-split]>\n"
        }
        "candidate" => "Usage: herdr-mcp candidate [--port PORT]\n",
        "extension" => {
            "Usage: herdr-mcp extension standalone <install [--ref REF] [--path PATH]|status>\n"
        }
        "native-host" => {
            "Usage: herdr-mcp native-host <install|status|uninstall|rollback|dev|use> ...\n"
        }
        "tcc-broker" => "Usage: herdr-mcp tcc-broker <install [--force]|status|uninstall>\n",
        "herdr-supervisor" => {
            "Usage: herdr-mcp herdr-supervisor <install|status|enable|disable|start|stop|uninstall>\n"
        }
        "artifact" => {
            "Usage: herdr-mcp artifact import --url HTTPS_URL --path PROJECT_PATH [--sha256 HEX] [--capability-env NAME | --signed-url] [--overwrite] [--confirm-dirty] [--confirm-busy]\n"
        }
        "network" => "Usage: herdr-mcp network repair\n",
        "mcp-stdio" => "Usage: herdr-mcp mcp-stdio [--print-config]\n",
        "lang" => "Usage: herdr-mcp lang [auto|en|zh|ja]\n",
        "version" => "Usage: herdr-mcp version [--json]\n",
        "install" => "Usage: herdr-mcp install\n",
        "rollback" => "Usage: herdr-mcp rollback\n",
        "reinstall" => "Usage: herdr-mcp reinstall\n",
        "uninstall" => "Usage: herdr-mcp uninstall\n",
        "git-filter" => "Usage: herdr-mcp git-filter strip-handoff\n",
        _ => help(),
    }
}

pub fn semantic_help() -> &'static str {
    "Herdr MCP semantic chat\n\n\
Optional openai-chat routes power Work Memory compaction, browser Goal Supervisor, Auto LLM judge, and handoff fallback summaries.\n\
Herdr keeps deterministic behavior when no route is configured.\n\n\
Usage:\n\
  herdr-mcp semantic status [--json]\n\
  herdr-mcp semantic setup --name NAME [--protocol openai-chat] --url URL --model MODEL\n\
  herdr-mcp semantic remove <route-name>\n\n\
semantic setup never accepts an API key on argv. It reads the key privately from the terminal, or one line from stdin for automation.\n"
}

pub fn continuity_help() -> &'static str {
    "Herdr MCP durable continuity\n\n\
Usage:\n\
  herdr-mcp continuity search <query> [--project-id ID] [--project-path PATH] [--workspace-id ID] [--limit N]\n\
  herdr-mcp continuity resume <continuity_id>\n\n\
Search returns bounded candidate evidence only; it does not read the full journal.\n\
Text-only uniqueness remains confirmation_required. Use --project-path to scope by\n\
the checkout's canonical Git repository identity without needing an internal ChatGPT\n\
Project id. Query matches from older chains that predate repo binding may still appear with\n\
repo_scope=legacy_unbound; they remain confirmation_required and are not a verified repo match.\n\
When a candidate exposes work_memory, its project_ref/repo_id/work_chain_id can be passed to\n\
`herdr-mcp memory ...` after that candidate has been selected safely.\n\n\
Examples:\n\
  herdr-mcp continuity search \"WebChat handoff\" --project-path ~/Documents/herdr-mcp\n\
  herdr-mcp continuity search \"archive retry\" --workspace-id wDG --limit 5\n\
  herdr-mcp continuity resume hc:example\n"
}

pub fn memory_help() -> &'static str {
    "Herdr MCP bounded Work Memory\n\n\
Usage:\n\
  herdr-mcp memory resume <project_ref> <repo_id> <work_chain_id> [--max-turns N]\n\
  herdr-mcp memory search <project_ref> <repo_id> <work_chain_id> <query> [--limit N]\n\n\
Work Memory access requires the exact partition tuple. Prefer the work_memory locator\n\
returned by a safely selected Continuity candidate; never invent partition ids.\n\n\
Examples:\n\
  herdr-mcp memory resume project:herdr-mcp github.com/whshang/herdr-mcp wc_...\n\
  herdr-mcp memory search project:herdr-mcp github.com/whshang/herdr-mcp wc_... \"archive retry\" --limit 5\n"
}

pub fn worker_help() -> &'static str {
    "Herdr MCP device / worker management\n\n\
Use bootstrap only when no Herdr Worker/fleet exists yet. The other management\n\
commands require an enrolled-device credential.\n\n\
  herdr-mcp worker bootstrap\n\
      Guides the first computer through Cloudflare authorization, creates or\n\
      safely resumes one release-matched Worker, enrolls the canonical device,\n\
      removes the temporary operator credential, starts the production Link,\n\
      and succeeds only when link status reports operational_ready=true.\n\n\
  herdr-mcp worker update\n\
      Updates an existing fleet Worker to the exact installed PROD release after\n\
      temporary Cloudflare authorization. It preserves Worker identity, Durable\n\
      Objects, secrets, optional artifact R2, public OAuth origin, devices and\n\
      Connectors; it never changes DNS.\n\
      This is a separate operator-run step: `herdr-mcp update apply` updates the\n\
      Runtime only and reports worker_update_required instead of starting it.\n\
      Pass `update apply --with-worker` to chain it from an interactive terminal.\n\
\n\
  herdr-mcp device list\n      Lists the non-secret enrolled-device inventory and local Link/runtime\n      alignment. herdr-mcp worker list is a compatibility alias.\n      current_configured_device is true only when the payload contains exactly\n      one row whose device_id equals the explicit edge.device_id from the same\n      config load that authenticated the request, and the final response origin\n      is the configured edge.public_origin. Otherwise it is null. It describes\n      the configured enrollment only (current_configured_device_scope), never the\n      physical machine, reachability, or permission to bypass the Worker.\n      Inventory is fetched from the configured Worker, which is the active\n      transport; there is no LAN/Tailscale peer-direct discovery or reachability\n      claim.\n\n\
  herdr-mcp worker pair [--ttl-seconds 600] [--name NAME] [--recover-device DEVICE_ID] [--direct-only]\n      Creates a pairing address for another computer to enroll. --recover-device\n      binds a one-time recovery pairing to an existing active device and preserves\n      its immutable device_id. --direct-only enforces a 10-minute direct-only\n      Ed25519 window without relay or bearer fallback.\n\n  herdr-mcp worker self-claim [--json]\n      Binds an Ed25519 keypair to the current enrolled device without re-pairing.\n\n  herdr-mcp worker enroll --on <machine> [--ttl-seconds 600] [--name NAME] [--recover-device DEVICE_ID] [--pairing-via-relay | --direct-only] [--isolated-config-dir DIR] [--remote-binary ABS_PATH]\n      Automated serial enrollment from the local default instance onto another\n      online hc machine. Verifies the target machine via `hc machine ls --json`\n      and probes the remote binary for `--pairing-stdin` support before creating\n      a pairing, pipes pairing address and code only on stdin to remote\n      `herdr-mcp worker connect --pairing-stdin` (never argv, env, logs, or\n      output), and cancels the pairing on failure. Pass --remote-binary with an\n      absolute executable path to target a specific remote binary for isolated\n      tests.\n\n  herdr-mcp worker credential-repair prepare\n      Advanced headless recovery on the broken device: generates/stages a new\n      local device secret and prints only its SHA-256 verifier, never the secret.\n\n  herdr-mcp worker credential-repair apply <device-id> <sha256-verifier> --confirm\n      Run from another enrolled fleet-admin device. Rebinds only the target\n      device verifier; the target device secret never crosses machines.\n\n  herdr-mcp worker credential-repair finalize --confirm\n      Run back on the repaired device. Commits the staged local secret, explicitly\n      switches the owned production Link to the device-specific credential service,\n      verifies launchd convergence, then deletes staging.\n\n  herdr-mcp worker connect <pairing-address> [--name NAME] [--pairing-via-relay | --direct-only] [--isolated-config-dir DIR]\n      Enrolls this machine on macOS, Linux, or Windows; uses the platform credential store and reads the 6-digit code from an\n      interactive or stdin prompt, never argv. Pass --pairing-stdin instead of <pairing-address> to read both pairing address\n      and 6-digit code from stdin. Pass --pairing-via-relay (or set HERDR_MCP_PAIRING_VIA_RELAY=1) to opt in to\n      built-in relay pairing when the direct Edge path is unreachable before sending. Pass --isolated-config-dir DIR to enroll\n      into an existing 0700 directory outside the production config dir without activating services or reconciling Link\n      (also allowed on named HERDR_MCP_INSTANCE instances).\n\n  herdr-mcp device rename <name>\n      Renames the current enrolled device.\n\n  herdr-mcp device revoke <device-id> --confirm [--isolated-config-dir DIR]\n      Revokes the given enrolled device id. With --isolated-config-dir DIR, revokes only the device enrolled in that isolated\n      config dir and deletes its local per-device credential without touching production config or services.\n"
}

pub fn connector_help() -> &'static str {
    "Herdr MCP connector management (OAuth connectors registered against the fleet)\n\n\
All of these require the credential of a device already enrolled in the fleet;\nthere is no WebChat delegated admin path. Secrets are never echoed or written\nto argv.\n\n\
  herdr-mcp connector list [--all]\n      Lists current/actionable Connector state by default. --all also includes\n      revoked Connector instances and legacy client/grant tombstones retained\n      for audit and credential fencing.\n\n  herdr-mcp connector inspect <connector-id|approval-request-id> [--json]\n      Shows the non-secret 8-stage OAuth/MCP checklist, redacted failure reason,\n      and next operator action for a Connector or pending approval request.\n\n  herdr-mcp connector client create --name NAME --redirect-uri HTTPS_URL [--redirect-uri HTTPS_URL ...] [--token-auth client_secret_post|client_secret_basic] [--json]\n      Registers a fleet-managed OAuth 2.0 authorization_code + PKCE S256 client\n      (for example Gemini Enterprise / Vertex AI Search). Does not grant device\n      access by itself; owner approval is still required. Secret is shown once.\n\n  herdr-mcp connector client list [--all] [--json]\n      Lists fleet-managed OAuth clients without exposing client secrets.\n\n  herdr-mcp connector client inspect <client-id> [--json]\n      Shows non-secret OAuth client configuration and attributed Connectors.\n\n  herdr-mcp connector client rotate <client-id> --confirm [--json]\n      Rotates a fleet-managed OAuth client secret immediately (shown once).\n\n  herdr-mcp connector client revoke <client-id> --confirm [--json]\n      Revokes an OAuth client and all attributed Connectors and active tokens.\n\n  herdr-mcp connector approve <approval-request-id>\n      Approves a pending owner/approver request. Reads the 6-digit code as visible terminal input\n      (or one stdin line) and never from argv.\n\n  herdr-mcp connector cancel <approval-request-id>\n      Cancels a pending or approved-but-never-used request so the OAuth flow can be restarted.\n      Refuses cancellation after credentials have been issued.\n\n  herdr-mcp connector revoke <connector-id> --confirm\n      Revokes only that Connector instance and its attributed credentials.\n\n  herdr-mcp connector revoke-client <client-id> --confirm\n      Client-level kill switch: revokes every Connector/grant for that OAuth client\n      and invalidates its issued access/refresh credentials.\n\n\
  herdr-mcp connector label <connector-id> <platform-account>\n      Sets the display label `<platform>-<email>`. It does not change grants.\n      `--clear` removes the label. `connector_id` stays the grant principal.\n      Needs an Edge with the connector-label route; otherwise the command\n      fails with connector_label_requires_edge_support and writes nothing.\n\n\
  herdr-mcp connector webchat-control <allow|deny> ... --confirm\n      Provider-scoped grant for one endpoint. A platform-account label may\n      replace the connector id when it matches exactly one active connector.\n      The endpoint ref must be concrete: a wildcard endpoint is refused.\n\n\
  herdr-mcp connector webchat-control <allow-device|deny-device> <selector> <device-id> --confirm\n      Device-wide grant. Needs an Edge with device-scope support; otherwise the\n      command fails with device_grant_requires_edge_support and writes nothing.\n      Once that Edge is deployed the requester must be an owner device and the\n      target a non-revoked device in the same fleet.\n\n\
  herdr-mcp connector page-assist <allow|deny> <connector-id> <device-id> <endpoint-ref> --confirm\n      Endpoint-scoped Page Assist grant. Allowing Page Assist on a concrete\n      endpoint also derives endpoint-scoped WebChat control for provider `*`\n      and account `*` at forward time (PR #595); denying Page Assist revokes\n      both Page Assist and the derived `*` WebChat control on that endpoint.\n\n\
  herdr-mcp connector page-assist orphans [--device-id <device-id>]\n      Lists stranded grant rows from revoked/inactive connectors separately\n      from active rotated-pointer sibling connector rows (`orphan_accounting`).\n\n\
  herdr-mcp connector page-assist migrate --from <old-id> --to <new-id> [--confirm]\n      Plans (or with --confirm applies) a device-scoped grant migration.\n\n\
  herdr-mcp connector prune-stale [--dry-run | --confirm] [--idle-days <days>]\n      Identifies (or with --confirm revokes) stale duplicate active connectors\n      on the same platform where a newer active sibling exists.\n"
}

pub fn automation_help() -> &'static str {
    "Herdr MCP automation (CI/service principal) management\n\n\
All of these require the credential of a device already enrolled in the fleet.\n\n\
  herdr-mcp automation create --name NAME --device <device-id-or-unique-name>\n      Creates one CI/service principal explicitly bound to the given device.\n      --name and --device are both required and may appear in either order; a\n      target device is never auto-chosen. The secret is shown once.\n\n  herdr-mcp automation list\n      Lists the automation clients and their bound devices.\n\n  herdr-mcp automation rotate <client-id> --confirm\n      Rotates the client secret (old secret invalidated immediately).\n\n  herdr-mcp automation revoke <client-id> --confirm\n      Revokes the automation client (immediate).\n"
}

pub fn instance_help() -> &'static str {
    "Herdr MCP validation instance management\n\n\
The default production instance is shown for comparison but is read-only and\ncan never be reaped. Only named validation instances are cleanup targets.\n\n\
  herdr-mcp instance list\n      Lists the default plus recognized named instances with label, port, config\n      root, artifact age, loaded/running state, pid, and orphan state.\n\n  herdr-mcp instance reap <name> --confirm\n      Runs the existing ownership-checked product uninstall for exactly one\n      named instance. It never targets ~/.config/herdr-mcp or runtime releases.\n"
}

pub fn qualification_help() -> &'static str {
    "Herdr MCP release qualification generation lock\n\n\
  herdr-mcp qualification lock\n      Holds the current runtime generation. Auto-update and service generation\n      replacement fail closed until the lock is removed.\n\n  herdr-mcp qualification status\n      Shows whether the local qualification lock is active.\n\n  herdr-mcp qualification unlock\n      Releases the qualification lock and restores normal generation changes.\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    /// user parent | Given gate CLI commands | When choices or resolution
    /// are supplied | Then required fields parse and ambiguous flags fail.
    #[test]
    fn agent_gate_commands_parse_and_reject_ambiguous_arguments() {
        assert_eq!(
            parse(args(&[
                "agent",
                "gate",
                "create",
                "--task-id",
                "task",
                "--question",
                "Choose",
                "--option",
                "yes",
                "--option",
                "no"
            ]))
            .unwrap()
            .command,
            Command::Agent(AgentCommand::Gate(AgentGateCommand::Create {
                task_id: "task".to_owned(),
                question: "Choose".to_owned(),
                options: vec!["yes".to_owned(), "no".to_owned()]
            }))
        );
        assert_eq!(
            parse(args(&[
                "agent",
                "gate",
                "resolve",
                "--gate-id",
                "gate",
                "--resolution",
                "yes"
            ]))
            .unwrap()
            .command,
            Command::Agent(AgentCommand::Gate(AgentGateCommand::Resolve {
                gate_id: "gate".to_owned(),
                resolution: "yes".to_owned()
            }))
        );
        for action in ["status", "cancel"] {
            assert!(parse(args(&["agent", "gate", action, "--gate-id", "gate"])).is_ok());
        }
        for input in [
            vec!["agent", "gate", "resolve", "--gate-id", "gate"],
            vec![
                "agent",
                "gate",
                "resolve",
                "--gate-id",
                "gate",
                "--resolution",
                "yes",
                "--human",
                "true",
            ],
            vec![
                "agent",
                "gate",
                "resolve",
                "--gate-id",
                "gate",
                "--gate-id",
                "other",
                "--resolution",
                "yes",
            ],
            vec![
                "agent",
                "gate",
                "create",
                "--task-id",
                "task",
                "--question",
                "Choose",
                "--option",
                "yes",
            ],
        ] {
            assert!(parse(args(&input)).is_err());
        }
    }

    #[test]
    fn parses_worker_report_and_bounded_stall_threshold() {
        assert_eq!(
            parse(args(&[
                "agent",
                "report",
                "--task-id",
                "task",
                "--dispatch-id",
                "dispatch",
                "--kind",
                "worker_done",
                "--summary",
                "done"
            ]))
            .unwrap()
            .command,
            Command::Agent(AgentCommand::Report {
                task_id: "task".to_owned(),
                dispatch_id: "dispatch".to_owned(),
                kind: "worker_done".to_owned(),
                summary: Some("done".to_owned()),
                turn_id: None,
            })
        );
        assert_eq!(
            parse(args(&[
                "agent",
                "report",
                "--task-id",
                "task",
                "--dispatch-id",
                "dispatch",
                "--kind",
                "worker_done",
                "--turn-id",
                "turn:agent:abc"
            ]))
            .unwrap()
            .command,
            Command::Agent(AgentCommand::Report {
                task_id: "task".to_owned(),
                dispatch_id: "dispatch".to_owned(),
                kind: "worker_done".to_owned(),
                summary: None,
                turn_id: Some("turn:agent:abc".to_owned()),
            })
        );
        for empty_or_long_turn in ["", &"t".repeat(129)] {
            assert!(
                parse(args(&[
                    "agent",
                    "report",
                    "--task-id",
                    "task",
                    "--dispatch-id",
                    "dispatch",
                    "--kind",
                    "worker_done",
                    "--turn-id",
                    empty_or_long_turn,
                ]))
                .is_err()
            );
        }
        for input in [
            vec![
                "agent",
                "report",
                "--task-id",
                "task",
                "--kind",
                "heartbeat",
            ],
            vec![
                "agent",
                "report",
                "--task-id",
                "task",
                "--dispatch-id",
                "dispatch",
                "--kind",
                "ask",
            ],
            vec![
                "agent",
                "report",
                "--task-id",
                "task",
                "--dispatch-id",
                "dispatch",
                "--kind",
            ],
        ] {
            assert!(parse(args(&input)).is_err());
        }
        let base = [
            "agent",
            "dispatch",
            "child",
            "work",
            "--parent",
            "parent",
            "--idempotency-key",
            "key",
            "--stall-after-ms",
        ];
        for (value, valid) in [
            ("60000", true),
            ("7200000", true),
            ("59999", false),
            ("7200001", false),
            ("x", false),
        ] {
            let mut input = base.to_vec();
            input.push(value);
            assert_eq!(parse(args(&input)).is_ok(), valid);
        }
    }

    #[test]
    fn parses_dispatch_identity_and_explicit_parent_flags() {
        let base = [
            "agent",
            "dispatch",
            "pi",
            "work",
            "--parent",
            "w1:p2",
            "--idempotency-key",
            "key",
        ];
        for enabled in [false, true] {
            let mut input = base.to_vec();
            if enabled {
                input.extend([
                    "--inject-task-identity",
                    "--parent-session-ref",
                    "br_session",
                ]);
            }
            assert_eq!(
                parse(args(&input)).unwrap().command,
                Command::Agent(AgentCommand::Dispatch {
                    target: Some("pi".to_owned()),
                    text: "work".to_owned(),
                    spawn: None,
                    parent_target: Some("w1:p2".to_owned()),
                    idempotency_key: "key".to_owned(),
                    inject_task_identity: enabled,
                    stall_after_ms: None,
                    max_runtime_ms: None,
                    on_budget: None,
                    max_concurrent: None,
                    workspace_id: None,
                    machine: None,
                    parent_session_ref: enabled.then(|| "br_session".to_owned()),
                    wait: false,
                    timeout_ms: 25_000,
                })
            );
        }
        let mut missing = base.to_vec();
        missing.push("--parent-session-ref");
        assert!(parse(args(&missing)).is_err());
    }

    #[test]
    fn agent_dispatch_role_cli_accepts_named_target_and_bounded_cap() {
        for prefix in [vec!["@codex", "work"], vec!["--target", "@codex", "work"]] {
            let mut input = vec!["agent", "dispatch"];
            input.extend(prefix);
            input.extend([
                "--parent",
                "w1:p1",
                "--idempotency-key",
                "key",
                "--max-concurrent",
                "2",
                "--workspace-id",
                "w1",
            ]);
            let command = parse(args(&input)).unwrap().command;
            assert!(matches!(command, Command::Agent(AgentCommand::Dispatch {
                target, max_concurrent: Some(2), workspace_id: Some(workspace), ..
            }) if target.as_deref() == Some("@codex") && workspace == "w1"));
        }
        for value in ["0", "17", "1.5", "invalid"] {
            assert!(
                parse(args(&[
                    "agent",
                    "dispatch",
                    "@codex",
                    "work",
                    "--max-concurrent",
                    value
                ]))
                .is_err()
            );
        }
        assert!(parse(args(&["agent", "dispatch", "--target", "@codex"])).is_err());
    }

    /// user operator | Given spawn flags instead of a target | When parsing
    /// `agent dispatch` | Then the single positional is the task text and the
    /// spawn facts travel as one object under the same method name.
    #[test]
    fn agent_dispatch_spawn_cli_accepts_one_text_positional() {
        assert_eq!(
            parse(args(&[
                "agent",
                "dispatch",
                "--spawn-kind",
                "pi",
                "--spawn-workspace",
                "wVE",
                "--spawn-cwd",
                "/tmp/project",
                "--spawn-name",
                "feat-x",
                "--spawn-tab-label",
                "feat-x",
                "--spawn-split-from",
                "wVE:p1",
                "--spawn-direction",
                "down",
                "--spawn-startup-timeout-ms",
                "90000",
                "implement the task",
                "--idempotency-key",
                "spawn-key",
            ]))
            .unwrap()
            .command,
            Command::Agent(AgentCommand::Dispatch {
                target: None,
                text: "implement the task".to_owned(),
                spawn: Some(Box::new(AgentDispatchSpawn {
                    kind: "pi".to_owned(),
                    workspace: Some("wVE".to_owned()),
                    cwd: Some("/tmp/project".to_owned()),
                    name: Some("feat-x".to_owned()),
                    tab_label: Some("feat-x".to_owned()),
                    split_from: Some("wVE:p1".to_owned()),
                    direction: Some("down".to_owned()),
                    startup_timeout_ms: Some(90_000),
                    model: None,
                    keep: None,
                })),
                parent_target: None,
                idempotency_key: "spawn-key".to_owned(),
                inject_task_identity: false,
                stall_after_ms: None,
                max_runtime_ms: None,
                on_budget: None,
                max_concurrent: None,
                workspace_id: None,
                machine: None,
                parent_session_ref: None,
                wait: false,
                timeout_ms: 25_000,
            })
        );
        // A supervised spawn may still name its parent.
        assert!(matches!(
            parse(args(&[
                "agent",
                "dispatch",
                "--spawn-kind",
                "pi",
                "work",
                "--idempotency-key",
                "k",
                "--parent",
                "w1:p1",
            ]))
            .unwrap()
            .command,
            Command::Agent(AgentCommand::Dispatch {
                spawn: Some(_),
                parent_target: Some(parent),
                ..
            }) if parent == "w1:p1"
        ));
        for invalid in [
            vec![
                "agent",
                "dispatch",
                "--spawn-kind",
                "pi",
                "--target",
                "w1:p1",
                "work",
                "--idempotency-key",
                "k",
            ],
            vec![
                "agent",
                "dispatch",
                "--spawn-kind",
                "pi",
                "work",
                "--index",
                "--idempotency-key",
                "k",
            ],
            vec![
                "agent",
                "dispatch",
                "--spawn-workspace",
                "wVE",
                "work",
                "--idempotency-key",
                "k",
            ],
            vec![
                "agent",
                "dispatch",
                "--spawn-kind",
                "pi",
                "work",
                "second",
                "--idempotency-key",
                "k",
            ],
            vec![
                "agent",
                "dispatch",
                "--spawn-kind",
                "pi",
                "work",
                "--idempotency-key",
                "k",
                "--spawn-direction",
                "sideways",
            ],
            vec![
                "agent",
                "dispatch",
                "--spawn-kind",
                "pi",
                "work",
                "--idempotency-key",
                "k",
                "--spawn-startup-timeout-ms",
                "0",
            ],
        ] {
            assert!(parse(args(&invalid)).is_err(), "{invalid:?}");
        }
        // The reuse-existing-agent form still requires its parent.
        assert!(
            parse(args(&[
                "agent",
                "dispatch",
                "pi",
                "work",
                "--idempotency-key",
                "k"
            ]))
            .is_err()
        );
    }

    #[test]
    fn browser_page_cli_accepts_only_typed_private_call_json() {
        let lifecycle = r#"{"endpoint_ref":"bep_test","action":"open","target_origin":"https://example.com","url":"https://example.com/","idempotency_key":"open-1"}"#;
        assert_eq!(
            parse(args(&[
                "browser-page",
                "lifecycle",
                "--params-json",
                lifecycle,
            ]))
            .unwrap()
            .command,
            Command::BrowserPage(BrowserPageCommand::Lifecycle {
                params_json: lifecycle.to_owned(),
            })
        );

        let action = r#"{"endpoint_ref":"bep_test","page_ref":"bp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","action":"observe","max_chars":4096}"#;
        assert_eq!(
            parse(args(&["browser-page", "action", "--params-json", action]))
                .unwrap()
                .command,
            Command::BrowserPage(BrowserPageCommand::Action {
                params_json: action.to_owned(),
            })
        );

        for invalid in [
            vec!["browser-page"],
            vec!["browser-page", "action"],
            vec!["browser-page", "fast-path", "--params-json", "{}"],
            vec!["browser-page", "unknown", "--params-json", "{}"],
            vec!["browser-page", "action", "--params-json", ""],
        ] {
            assert!(parse(args(&invalid)).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn browser_page_unknown_cli_parses_list_and_confirmed_reconcile() {
        assert_eq!(
            parse(args(&["browser-page", "unknown", "list"]))
                .unwrap()
                .command,
            Command::BrowserPage(BrowserPageCommand::Unknown(
                BrowserPageUnknownCommand::List {
                    limit: 100,
                    json: false,
                }
            ))
        );
        assert_eq!(
            parse(args(&[
                "browser-page",
                "unknown",
                "list",
                "--limit",
                "25",
                "--json"
            ]))
            .unwrap()
            .command,
            Command::BrowserPage(BrowserPageCommand::Unknown(
                BrowserPageUnknownCommand::List {
                    limit: 25,
                    json: true,
                }
            ))
        );
        assert_eq!(
            parse(args(&[
                "browser-page",
                "unknown",
                "reconcile",
                "op:browser_page_action:0123456789abcdef0123456789abcdef",
                "--verdict",
                "not_applied",
                "--evidence",
                "Confirmed button was not clicked on target tab",
                "--operator",
                "alice",
                "--confirm",
                "--json",
            ]))
            .unwrap()
            .command,
            Command::BrowserPage(BrowserPageCommand::Unknown(
                BrowserPageUnknownCommand::Reconcile {
                    op_id: "op:browser_page_action:0123456789abcdef0123456789abcdef".to_owned(),
                    verdict: crate::state_store::BrowserPageReconcileVerdict::NotApplied,
                    evidence: "Confirmed button was not clicked on target tab".to_owned(),
                    operator: Some("alice".to_owned()),
                    json: true,
                }
            ))
        );
        assert_eq!(
            parse(args(&[
                "browser-page",
                "unknown",
                "archive",
                "--op-id",
                "op:browser_page_action:abcdef",
                "--verdict",
                "applied",
                "--reason",
                "Verified submission landed",
                "--confirm",
            ]))
            .unwrap()
            .command,
            Command::BrowserPage(BrowserPageCommand::Unknown(
                BrowserPageUnknownCommand::Reconcile {
                    op_id: "op:browser_page_action:abcdef".to_owned(),
                    verdict: crate::state_store::BrowserPageReconcileVerdict::Applied,
                    evidence: "Verified submission landed".to_owned(),
                    operator: None,
                    json: false,
                }
            ))
        );

        for invalid in [
            vec!["browser-page", "unknown"],
            vec!["browser-page", "unknown", "list", "--limit", "0"],
            vec!["browser-page", "unknown", "list", "--limit", "2049"],
            vec![
                "browser-page",
                "unknown",
                "reconcile",
                "op:browser_page_action:abcdef",
                "--verdict",
                "applied",
                "--evidence",
                "missing confirm flag",
            ],
            vec![
                "browser-page",
                "unknown",
                "reconcile",
                "op:other_kind:abcdef",
                "--verdict",
                "applied",
                "--evidence",
                "wrong prefix",
                "--confirm",
            ],
            vec![
                "browser-page",
                "unknown",
                "reconcile",
                "op:browser_page_action:abcdef",
                "--verdict",
                "maybe",
                "--evidence",
                "invalid verdict",
                "--confirm",
            ],
            vec![
                "browser-page",
                "unknown",
                "reconcile",
                "op:browser_page_action:abcdef",
                "--verdict",
                "applied",
                "--confirm",
            ],
        ] {
            assert!(parse(args(&invalid)).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn parses_global_language_override_and_persistent_language_command() {
        let parsed = parse(args(&["--lang", "ja", "status"])).unwrap();
        assert_eq!(parsed.lang, Some(crate::locale::Locale::Ja));
        assert_eq!(
            parsed.command,
            Command::Status {
                verbose: false,
                json: false
            }
        );

        let parsed = parse(args(&["status", "--lang=zh-CN"])).unwrap();
        assert_eq!(parsed.lang, Some(crate::locale::Locale::ZhCn));
        assert_eq!(
            parsed.command,
            Command::Status {
                verbose: false,
                json: false
            }
        );

        assert_eq!(
            parse(args(&["lang", "ja"])).unwrap().command,
            Command::Lang {
                preference: Some("ja".to_owned()),
            }
        );
        assert_eq!(
            parse(args(&["lang", "auto"])).unwrap().command,
            Command::Lang {
                preference: Some("auto".to_owned()),
            }
        );
        assert_eq!(
            parse(args(&["lang"])).unwrap().command,
            Command::Lang { preference: None }
        );

        for invalid in [
            vec!["--lang"],
            vec!["--lang=de", "status"],
            vec!["--lang=en", "--lang=ja", "status"],
            vec!["lang", "de"],
        ] {
            assert!(parse(args(&invalid)).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn webchat_open_parses_exact_session_mutation() {
        assert_eq!(
            parse(args(&[
                "webchat",
                "open",
                "--session-ref",
                "br_session",
                "--expected-generation",
                "7",
                "--idempotency-key",
                "open-key-1",
            ]))
            .unwrap()
            .command,
            Command::WebChat(WebChatCommand::Open {
                session_ref: "br_session".to_owned(),
                expected_generation: 7,
                idempotency_key: "open-key-1".to_owned(),
            })
        );
        assert!(parse(args(&["webchat", "open", "--session-ref", "br_session"])).is_err());
        assert!(webchat_help().contains("herdr-mcp webchat open --session-ref REF"));
    }

    #[test]
    fn webchat_archive_status_parses_read_only_reconciliation_without_idempotency() {
        assert_eq!(
            parse(args(&[
                "webchat",
                "archive-status",
                "--session-ref",
                "br_session",
                "--expected-generation",
                "7",
            ]))
            .unwrap()
            .command,
            Command::WebChat(WebChatCommand::ArchiveStatus {
                session_ref: "br_session".to_owned(),
                expected_generation: 7,
            })
        );
        assert!(
            parse(args(&[
                "webchat",
                "archive-status",
                "--session-ref",
                "br_session",
                "--idempotency-key",
                "must-not-exist",
            ]))
            .is_err()
        );
        assert!(webchat_help().contains(
            "herdr-mcp webchat archive-status --session-ref REF --expected-generation N"
        ));
    }

    #[test]
    fn webchat_stop_parses_dispatch_and_optional_flags() {
        assert_eq!(
            parse(args(&["webchat", "stop", "bd_dispatch_1"]))
                .unwrap()
                .command,
            Command::WebChat(WebChatCommand::Stop {
                dispatch_id: "bd_dispatch_1".to_owned(),
                expected_generation: None,
                idempotency_key: None,
            })
        );
        assert_eq!(
            parse(args(&[
                "webchat",
                "stop",
                "bd_dispatch_1",
                "--expected-generation",
                "7",
                "--idempotency-key",
                "stop-key-1",
            ]))
            .unwrap()
            .command,
            Command::WebChat(WebChatCommand::Stop {
                dispatch_id: "bd_dispatch_1".to_owned(),
                expected_generation: Some(7),
                idempotency_key: Some("stop-key-1".to_owned()),
            })
        );
        assert!(parse(args(&["webchat", "stop"])).is_err());
        assert!(parse(args(&["webchat", "stop", "bd_dispatch_1", "--bogus", "1"])).is_err());
        assert!(webchat_help().contains("herdr-mcp webchat stop <dispatch_id>"));
        assert!(crate::cli::help().contains("dispatch-status|stop|"));
        for flag in ["--help", "-h"] {
            assert!(matches!(
                parse(args(&["webchat", "dispatch-status", flag]))
                    .unwrap()
                    .command,
                Command::Help {
                    section: HelpSection::WebChat
                }
            ));
        }
    }

    #[test]
    fn webchat_create_supports_source_anchored_route() {
        assert_eq!(
            parse(args(&[
                "webchat",
                "create",
                "--source-url",
                "https://chatgpt.com/g/g-p-test/c/source",
                "--message",
                "continue",
                "--idempotency-key",
                "create-key-1",
            ]))
            .unwrap()
            .command,
            Command::WebChat(WebChatCommand::Create {
                endpoint_ref: None,
                provider: None,
                account_ref: None,
                space_ref: None,
                source_url: Some("https://chatgpt.com/g/g-p-test/c/source".to_owned()),
                display_label: None,
                required_app: None,
                message: "continue".to_owned(),
                expected_generation: None,
                idempotency_key: "create-key-1".to_owned(),
                work_chain_id: None,
            })
        );
        assert!(
            parse(args(&[
                "webchat",
                "create",
                "--message",
                "continue",
                "--idempotency-key",
                "create-key-missing-route",
                "--display-label",
                "Worker",
                "--expected-generation",
                "7",
            ]))
            .is_err()
        );
        assert!(
            parse(args(&[
                "webchat",
                "create",
                "--endpoint-ref",
                "bep_test",
                "--provider",
                "chatgpt",
                "--account-ref",
                "br_account",
                "--message",
                "continue",
                "--idempotency-key",
                "create-key-2",
            ]))
            .is_err()
        );
        assert_eq!(
            parse(args(&[
                "webchat",
                "create",
                "--source-url",
                "https://chatgpt.com/c/source",
                "--message",
                "invoke Herdr",
                "--idempotency-key",
                "app-create",
                "--required-app",
                "HERDR",
            ]))
            .unwrap()
            .command,
            Command::WebChat(WebChatCommand::Create {
                endpoint_ref: None,
                provider: None,
                account_ref: None,
                space_ref: None,
                source_url: Some("https://chatgpt.com/c/source".to_owned()),
                display_label: None,
                required_app: Some("herdr".to_owned()),
                message: "invoke Herdr".to_owned(),
                expected_generation: None,
                idempotency_key: "app-create".to_owned(),
                work_chain_id: None,
            })
        );
        let err = parse(args(&[
            "webchat",
            "send",
            "--session-ref",
            "br_session",
            "--message",
            "invoke Herdr",
            "--expected-generation",
            "7",
            "--idempotency-key",
            "app-send",
            "--required-app",
            "Herdr",
        ]))
        .unwrap_err();
        assert!(err.contains("webchat create"), "{err}");
        for forbidden in ["@herdr", "herdr extra", "herdr?", ""] {
            let mut argv = args(&[
                "webchat",
                "create",
                "--source-url",
                "https://chatgpt.com/c/source",
                "--message",
                "test",
                "--idempotency-key",
                "safe",
                "--required-app",
                forbidden,
            ]);
            assert!(parse(std::mem::take(&mut argv)).is_err());
        }
        assert!(webchat_help().contains("--required-app APP_KEYWORD"));
        assert!(webchat_help().contains("webchat create --source-url URL"));
    }

    #[test]
    fn webchat_handoff_parses_minimal_inputs_and_exposes_help() {
        assert_eq!(
            parse(args(&[
                "webchat",
                "handoff",
                "--continuity-id",
                "hc:canonical",
                "--source-url",
                "https://chatgpt.com/c/source-conv",
            ]))
            .unwrap()
            .command,
            Command::WebChat(WebChatCommand::Handoff {
                continuity_id: "hc:canonical".to_owned(),
                source_url: "https://chatgpt.com/c/source-conv".to_owned(),
                objective: None,
                work_chain_id: None,
                handoff_id: None,
                idempotency_key: None,
                prepare_only: false,
            })
        );
        assert_eq!(
            parse(args(&[
                "webchat",
                "handoff",
                "--continuity-id",
                "hc:canonical",
                "--source-url",
                "https://chatgpt.com/c/source-conv",
                "--objective",
                "Finish the continuation",
                "--work-chain-id",
                "wc_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "--handoff-id",
                "hh_given",
                "--idempotency-key",
                "handoff-key-1",
            ]))
            .unwrap()
            .command,
            Command::WebChat(WebChatCommand::Handoff {
                continuity_id: "hc:canonical".to_owned(),
                source_url: "https://chatgpt.com/c/source-conv".to_owned(),
                objective: Some("Finish the continuation".to_owned()),
                work_chain_id: Some("wc_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()),
                handoff_id: Some("hh_given".to_owned()),
                idempotency_key: Some("handoff-key-1".to_owned()),
                prepare_only: false,
            })
        );
        assert_eq!(
            parse(args(&[
                "webchat",
                "handoff",
                "--continuity-id",
                "hc:canonical",
                "--source-url",
                "https://chatgpt.com/c/source-conv",
                "--prepare-only",
            ]))
            .unwrap()
            .command,
            Command::WebChat(WebChatCommand::Handoff {
                continuity_id: "hc:canonical".to_owned(),
                source_url: "https://chatgpt.com/c/source-conv".to_owned(),
                objective: None,
                work_chain_id: None,
                handoff_id: None,
                idempotency_key: None,
                prepare_only: true,
            })
        );
        assert!(
            parse(args(&[
                "webchat",
                "handoff",
                "--source-url",
                "https://chatgpt.com/c/source-conv"
            ]))
            .is_err()
        );
        assert!(
            parse(args(&[
                "webchat",
                "handoff",
                "--continuity-id",
                "hc:canonical"
            ]))
            .is_err()
        );
        assert!(parse(args(&["webchat", "handoff"])).is_err());
        assert!(
            parse(args(&[
                "webchat",
                "handoff",
                "--continuity-id",
                "hc:canonical",
                "--source-url",
                "https://chatgpt.com/c/source-conv",
                "--idempotency-key",
            ]))
            .is_err()
        );
        assert!(
            parse(args(&[
                "webchat",
                "handoff",
                "--continuity-id",
                "hc:canonical",
                "--source-url",
                "https://chatgpt.com/c/source-conv",
                "--prepare-only",
                "--idempotency-key",
                "handoff-key-1",
            ]))
            .is_err()
        );
        assert_eq!(
            parse(args(&["webchat", "--help"])).unwrap().command,
            Command::Help {
                section: HelpSection::WebChat
            }
        );
        assert_eq!(
            parse(args(&["webchat", "handoff", "--help"]))
                .unwrap()
                .command,
            Command::Help {
                section: HelpSection::WebChat
            }
        );
        let help = webchat_help();
        assert!(help.contains("herdr-mcp webchat handoff --continuity-id HC --source-url URL"));
        assert!(help.contains("manual_delivery.copy_prompt"));
        assert!(help.contains("idempotency key"));
        assert!(crate::cli::help().contains("handoff>"));
    }

    #[test]
    fn planner_control_owner_commands() {
        let id = format!("pcr_{}", "a".repeat(43));
        assert_eq!(
            parse(args(&["connector", "planner-control", "list"]))
                .unwrap()
                .command,
            Command::Worker(WorkerCommand::ConnectorPlannerControl {
                action: "list".to_owned(),
                request_id: None
            })
        );
        for action in ["approve", "revoke"] {
            assert_eq!(
                parse(args(&[
                    "connector",
                    "planner-control",
                    action,
                    &id,
                    "--confirm"
                ]))
                .unwrap()
                .command,
                Command::Worker(WorkerCommand::ConnectorPlannerControl {
                    action: action.to_owned(),
                    request_id: Some(id.clone())
                })
            );
            assert!(parse(args(&["connector", "planner-control", action, &id])).is_err());
        }
        assert!(
            parse(args(&[
                "connector",
                "planner-control",
                "claim",
                &id,
                "--confirm"
            ]))
            .is_err()
        );
        assert!(
            parse(args(&[
                "connector",
                "planner-control",
                "approve",
                "invalid",
                "--confirm"
            ]))
            .is_err()
        );
    }

    #[test]
    fn parses_core_commands() {
        assert_eq!(
            parse(args(&[])).unwrap().command,
            Command::Help {
                section: HelpSection::General,
            }
        );
        assert_eq!(
            parse(args(&["version"])).unwrap().command,
            Command::Version { json: false }
        );
        assert_eq!(
            parse(args(&["install"])).unwrap().command,
            Command::Service(ServiceCommand::Install { adopt_node: false })
        );
        assert_eq!(
            parse(args(&["status"])).unwrap().command,
            Command::Status {
                verbose: false,
                json: false
            }
        );
        assert_eq!(
            parse(args(&["status", "--verbose"])).unwrap().command,
            Command::Status {
                verbose: true,
                json: false
            }
        );
        assert_eq!(
            parse(args(&["git-filter", "strip-handoff"]))
                .unwrap()
                .command,
            Command::GitFilterStripHandoff
        );
        assert!(parse(args(&["git-filter"])).is_err());
        assert!(parse(args(&["git-filter", "strip-handoff", "extra"])).is_err());
        assert!(parse(args(&["git-filter", "strip"])).is_err());
        assert_eq!(
            parse(args(&["doctor"])).unwrap().command,
            Command::Doctor {
                verbose: false,
                json: false,
                local: false,
            }
        );
        assert_eq!(
            parse(args(&["doctor", "--verbose"])).unwrap().command,
            Command::Doctor {
                verbose: true,
                json: false,
                local: false,
            }
        );
        assert_eq!(
            parse(args(&["doctor", "--json"])).unwrap().command,
            Command::Doctor {
                verbose: false,
                json: true,
                local: false,
            }
        );
        assert_eq!(
            parse(args(&["doctor", "--local"])).unwrap().command,
            Command::Doctor {
                verbose: false,
                json: false,
                local: true,
            }
        );
        assert!(parse(args(&["doctor", "--json", "--verbose"])).is_err());
        assert!(parse(args(&["doctor", "--local", "--json"])).is_err());
        assert_eq!(
            parse(args(&["semantic", "status"])).unwrap().command,
            Command::Semantic(SemanticCommand::Status { json: false })
        );
        assert_eq!(
            parse(args(&["semantic", "setup"])).unwrap().command,
            Command::Semantic(SemanticCommand::Setup {
                name: None,
                protocol: None,
                url: None,
                model: None,
            })
        );
        for retired in ["decide", "choose", "score"] {
            assert!(parse(args(&["semantic", retired])).is_err());
        }
        assert!(
            parse(args(&[
                "semantic",
                "setup",
                "--api-key",
                "must-not-enter-argv",
            ]))
            .is_err()
        );
        assert_eq!(
            parse(args(&["network", "repair"])).unwrap().command,
            Command::Network(NetworkCommand::Repair)
        );
        assert!(parse(args(&["network"])).is_err());
        assert!(parse(args(&["network", "repair", "--force"])).is_err());
        assert_eq!(
            parse(args(&["permissions", "status"])).unwrap().command,
            Command::Permissions(crate::macos_permissions::PermissionsCommand::Status {
                json: false
            })
        );
        assert_eq!(
            parse(args(&["permissions", "status", "--json"]))
                .unwrap()
                .command,
            Command::Permissions(crate::macos_permissions::PermissionsCommand::Status {
                json: true
            })
        );
        assert_eq!(
            parse(args(&["permissions", "grant"])).unwrap().command,
            Command::Permissions(crate::macos_permissions::PermissionsCommand::Grant)
        );
        assert_eq!(
            parse(args(&["permissions", "setup"])).unwrap().command,
            Command::Permissions(crate::macos_permissions::PermissionsCommand::Setup {
                upgrade_broker: false
            })
        );
        assert_eq!(
            parse(args(&["permissions", "verify"])).unwrap().command,
            Command::Permissions(crate::macos_permissions::PermissionsCommand::Verify)
        );
        assert_eq!(
            parse(args(&["permissions", "setup", "--upgrade-broker"]))
                .unwrap()
                .command,
            Command::Permissions(crate::macos_permissions::PermissionsCommand::Setup {
                upgrade_broker: true
            })
        );
        assert!(parse(args(&["permissions"])).is_err());
        assert!(parse(args(&["permissions", "unknown-subcommand"])).is_err());
        assert_eq!(
            parse(args(&["herdr-supervisor", "status"]))
                .unwrap()
                .command,
            Command::HerdrSupervisor(HerdrSupervisorCommand::Status)
        );
        assert_eq!(
            parse(args(&["scan", "--json", "--probe"])).unwrap().command,
            Command::Scan {
                json: true,
                refresh: false,
                probe: true
            }
        );
        assert_eq!(
            parse(args(&["agent-skill", "sync"])).unwrap().command,
            Command::AgentSkill(AgentSkillCommand::Sync)
        );
        assert_eq!(
            parse(args(&["continuity", "--help"])).unwrap().command,
            Command::Help {
                section: HelpSection::Continuity
            }
        );
        assert_eq!(
            parse(args(&["memory", "--help"])).unwrap().command,
            Command::Help {
                section: HelpSection::Memory
            }
        );
        assert!(continuity_help().contains("--project-path PATH"));
        assert!(memory_help().contains("work_memory"));
        assert_eq!(
            parse(args(&[
                "continuity",
                "search",
                "archive retry",
                "--workspace-id",
                "wDG",
                "--limit",
                "3",
            ]))
            .unwrap()
            .command,
            Command::Continuity(ContinuityCommand::Search {
                query: "archive retry".to_owned(),
                project_id: None,
                project_path: None,
                workspace_id: Some("wDG".to_owned()),
                limit: 3,
            })
        );
        assert_eq!(
            parse(args(&[
                "continuity",
                "search",
                "handoff",
                "--project-path",
                "/tmp/herdr-mcp",
            ]))
            .unwrap()
            .command,
            Command::Continuity(ContinuityCommand::Search {
                query: "handoff".to_owned(),
                project_id: None,
                project_path: Some("/tmp/herdr-mcp".to_owned()),
                workspace_id: None,
                limit: 8,
            })
        );
        assert_eq!(
            parse(args(&[
                "memory",
                "search",
                "project-a",
                "github.com/whshang/herdr-mcp",
                "wc_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "archive retry",
                "--limit",
                "5",
            ]))
            .unwrap()
            .command,
            Command::Memory(MemoryCommand::Search {
                project_ref: "project-a".to_owned(),
                repo_id: "github.com/whshang/herdr-mcp".to_owned(),
                work_chain_id: "wc_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
                query: "archive retry".to_owned(),
                limit: 5,
            })
        );
        assert!(
            parse(args(&[
                "webchat",
                "archive",
                "--session-ref",
                "br_session",
                "--idempotency-key",
                "archive-1",
            ]))
            .is_err()
        );
        assert_eq!(
            parse(args(&["profile", "check", "--file", "/tmp/profile.json"]))
                .unwrap()
                .command,
            Command::ProfileCheck {
                file: "/tmp/profile.json".to_owned()
            }
        );
        assert_eq!(
            parse(args(&["rollback"])).unwrap().command,
            Command::Service(ServiceCommand::Rollback)
        );
        assert_eq!(
            parse(args(&["uninstall"])).unwrap().command,
            Command::Uninstall
        );
        assert_eq!(
            parse(args(&["reinstall"])).unwrap().command,
            Command::Reinstall
        );
        assert!(parse(args(&["uninstall", "--force"])).is_err());
        assert!(parse(args(&["reinstall", "--force"])).is_err());
        assert_eq!(
            parse(args(&["config", "show"])).unwrap().command,
            Command::Config(ConfigCommand::Show)
        );
        assert_eq!(
            parse(args(&[
                "config",
                "init",
                "--edge-origin",
                "https://herdr.example.com",
            ]))
            .unwrap()
            .command,
            Command::Config(ConfigCommand::Init {
                edge_origin: Some("https://herdr.example.com".to_owned()),
            })
        );
        assert_eq!(
            parse(args(&[
                "config",
                "set-edge-origin",
                "https://herdr.example.com",
            ]))
            .unwrap()
            .command,
            Command::Config(ConfigCommand::SetEdgeOrigin {
                edge_origin: "https://herdr.example.com".to_owned(),
            })
        );
        assert_eq!(
            parse(args(&["worker", "update"])).unwrap().command,
            Command::Worker(WorkerCommand::Update)
        );
        assert_eq!(
            parse(args(&[
                "worker",
                "pair",
                "--ttl-seconds",
                "120",
                "--name",
                "mac-b",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::Pair {
                ttl_seconds: 120,
                name: Some("mac-b".to_owned()),
                recover_device_id: None,
                direct_only: false,
            })
        );
        assert_eq!(
            parse(args(&[
                "worker",
                "connect",
                "https://edge.example/pair#pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "--name",
                "mac-b",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::Connect {
                pairing_address: Some("https://edge.example/pair#pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()),
                pairing_stdin: false,
                name: Some("mac-b".to_owned()),
                pairing_via_relay: false,
                direct_only: false,
                isolated_config_dir: None,
            })
        );
        assert_eq!(
            parse(args(&[
                "worker",
                "connect",
                "https://edge.example/pair#pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "--pairing-via-relay",
                "--name",
                "linux-a",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::Connect {
                pairing_address: Some("https://edge.example/pair#pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()),
                pairing_stdin: false,
                name: Some("linux-a".to_owned()),
                pairing_via_relay: true,
                direct_only: false,
                isolated_config_dir: None,
            })
        );
        assert_eq!(
            parse(args(&[
                "worker",
                "connect",
                "https://edge.example/pair#pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "--isolated-config-dir",
                "/tmp/herdr-isolated-a5f",
                "--name",
                "isolated-a",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::Connect {
                pairing_address: Some("https://edge.example/pair#pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()),
                pairing_stdin: false,
                name: Some("isolated-a".to_owned()),
                pairing_via_relay: false,
                direct_only: false,
                isolated_config_dir: Some(std::path::PathBuf::from("/tmp/herdr-isolated-a5f")),
            })
        );
        assert_eq!(
            parse(args(&[
                "worker",
                "connect",
                "--pairing-stdin",
                "--pairing-via-relay",
                "--isolated-config-dir",
                "/tmp/herdr-isolated-pa1",
                "--name",
                "remote-a",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::Connect {
                pairing_address: None,
                pairing_stdin: true,
                name: Some("remote-a".to_owned()),
                pairing_via_relay: true,
                direct_only: false,
                isolated_config_dir: Some(std::path::PathBuf::from("/tmp/herdr-isolated-pa1")),
            })
        );
        assert!(parse(args(&[
            "worker",
            "connect",
            "--pairing-stdin",
            "https://edge.example/pair#pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ]))
        .is_err());
        assert_eq!(
            parse(args(&[
                "worker",
                "enroll",
                "--on",
                "remote-box",
                "--ttl-seconds",
                "180",
                "--name",
                "remote-mac",
                "--pairing-via-relay",
                "--isolated-config-dir",
                "/tmp/herdr-isolated-pa1",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::Enroll {
                machine: "remote-box".to_owned(),
                ttl_seconds: 180,
                name: Some("remote-mac".to_owned()),
                recover_device_id: None,
                pairing_via_relay: true,
                direct_only: false,
                isolated_config_dir: Some(std::path::PathBuf::from("/tmp/herdr-isolated-pa1")),
                remote_binary: None,
            })
        );
        assert_eq!(
            parse(args(&[
                "worker",
                "enroll",
                "--on",
                "remote-box",
                "--remote-binary",
                "/tmp/pa1/herdr-mcp",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::Enroll {
                machine: "remote-box".to_owned(),
                ttl_seconds: 600,
                name: None,
                recover_device_id: None,
                pairing_via_relay: false,
                direct_only: false,
                isolated_config_dir: None,
                remote_binary: Some(std::path::PathBuf::from("/tmp/pa1/herdr-mcp")),
            })
        );
        assert_eq!(
            parse(args(&[
                "worker",
                "enroll",
                "--on",
                "win-box",
                "--remote-binary",
                "C:\\Tools\\herdr-mcp.exe",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::Enroll {
                machine: "win-box".to_owned(),
                ttl_seconds: 600,
                name: None,
                recover_device_id: None,
                pairing_via_relay: false,
                direct_only: false,
                isolated_config_dir: None,
                remote_binary: Some(std::path::PathBuf::from("C:\\Tools\\herdr-mcp.exe")),
            })
        );
        for bad_remote_binary in [
            "",
            "herdr-mcp",
            "./herdr-mcp",
            "../herdr-mcp",
            "bin/herdr-mcp",
            "~/bin/herdr-mcp",
            "/",
            "/tmp/",
            "C:\\",
            "/tmp/../bin/herdr-mcp",
            "/tmp/./herdr-mcp",
            "/tmp//herdr-mcp",
            " /tmp/herdr-mcp",
            "/tmp/herdr-mcp ",
            "/tmp/herdr-mcp;id",
            "/tmp/$(id)/herdr-mcp",
            "/tmp/herdr-mcp|cat",
            "/tmp/herdr-mcp\nid",
        ] {
            assert!(
                parse(args(&[
                    "worker",
                    "enroll",
                    "--on",
                    "remote-box",
                    "--remote-binary",
                    bad_remote_binary,
                ]))
                .is_err(),
                "expected invalid --remote-binary to be rejected: {bad_remote_binary:?}"
            );
        }
        assert!(
            parse(args(&[
                "worker",
                "enroll",
                "--on",
                "remote-box",
                "--remote-binary",
            ]))
            .is_err()
        );
        assert!(
            parse(args(&[
                "worker",
                "enroll",
                "--on",
                "remote-box",
                "--remote-binary",
                "/tmp/a/herdr-mcp",
                "--remote-binary",
                "/tmp/b/herdr-mcp",
            ]))
            .is_err()
        );
        assert!(parse(args(&["worker", "enroll"])).is_err());
        assert!(
            parse(args(&[
                "worker",
                "enroll",
                "--on",
                "remote-box",
                "--code",
                "123456"
            ]))
            .is_err()
        );
        assert!(
            parse(args(&[
                "worker",
                "enroll",
                "--on",
                "remote-box",
                "--pairing-address",
                "https://edge.example/pair#pair_1"
            ]))
            .is_err()
        );
        assert!(parse(args(&["worker", "enroll", "--on", "-bad"])).is_err());
        assert!(parse(args(&[
            "worker",
            "connect",
            "https://edge.example/pair#pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "--isolated-config-dir",
        ]))
        .is_err());
        assert!(parse(args(&[
            "worker",
            "connect",
            "https://edge.example/pair#pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "--isolated-config-dir",
            "--name",
            "isolated-a",
        ]))
        .is_err());
        assert!(parse(args(&[
            "worker",
            "connect",
            "https://edge.example/pair#pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "--isolated-config-dir",
            "/tmp/a",
            "--isolated-config-dir",
            "/tmp/b",
        ]))
        .is_err());
        assert_eq!(
            parse(args(&["device", "pair"])).unwrap().command,
            Command::Worker(WorkerCommand::Pair {
                ttl_seconds: 600,
                name: None,
                recover_device_id: None,
                direct_only: false,
            })
        );
        assert_eq!(
            parse(args(&["worker", "rename", "  workstation-laptop  "]))
                .unwrap()
                .command,
            Command::Worker(WorkerCommand::Rename {
                name: "workstation-laptop".to_owned(),
            })
        );
        assert_eq!(
            parse(args(&["device", "rename", "测试工作站 MacBook"]))
                .unwrap()
                .command,
            Command::Worker(WorkerCommand::Rename {
                name: "测试工作站 MacBook".to_owned(),
            })
        );
        assert!(parse(args(&["worker", "rename"])).is_err());
        assert!(parse(args(&["worker", "rename", "a", "b"])).is_err());
        assert!(parse(args(&["worker", "rename", "--help"])).is_err());
        assert!(parse(args(&["worker", "rename", "-h"])).is_err());
        assert!(parse(args(&["worker", "rename", &"😀".repeat(65)])).is_err());
        assert_eq!(
            parse(args(&[
                "worker",
                "revoke",
                "dev_01m1e4vf6vgxamgd0cn9we8n7m",
                "--confirm",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::Revoke {
                device_id: "dev_01M1E4VF6VGXAMGD0CN9WE8N7M".to_owned(),
                isolated_config_dir: None,
            })
        );
        assert_eq!(
            parse(args(&[
                "worker",
                "revoke",
                "dev_01m1e4vf6vgxamgd0cn9we8n7m",
                "--confirm",
                "--isolated-config-dir",
                "/tmp/herdr-isolated-a5f",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::Revoke {
                device_id: "dev_01M1E4VF6VGXAMGD0CN9WE8N7M".to_owned(),
                isolated_config_dir: Some(std::path::PathBuf::from("/tmp/herdr-isolated-a5f")),
            })
        );
        assert_eq!(
            parse(args(&[
                "device",
                "revoke",
                "dev_01m1e4vf6vgxamgd0cn9we8n7m",
                "--isolated-config-dir",
                "/tmp/herdr-isolated-a5f",
                "--confirm",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::Revoke {
                device_id: "dev_01M1E4VF6VGXAMGD0CN9WE8N7M".to_owned(),
                isolated_config_dir: Some(std::path::PathBuf::from("/tmp/herdr-isolated-a5f")),
            })
        );
        assert!(
            parse(args(&[
                "worker",
                "revoke",
                "dev_01M1E4VF6VGXAMGD0CN9WE8N7M",
                "--isolated-config-dir",
                "/tmp/herdr-isolated-a5f",
            ]))
            .is_err()
        );
        assert!(
            parse(args(&[
                "worker",
                "revoke",
                "dev_01M1E4VF6VGXAMGD0CN9WE8N7M",
                "--confirm",
                "--isolated-config-dir",
            ]))
            .is_err()
        );
        assert!(
            parse(args(&[
                "worker",
                "revoke",
                "dev_01M1E4VF6VGXAMGD0CN9WE8N7M",
            ]))
            .is_err()
        );
        assert!(parse(args(&["worker", "revoke", "not-a-device", "--confirm",])).is_err());

        assert!(parse(args(&["worker", "connect", "--code", "secret"])).is_err());
        assert!(parse(args(&["device", "pair", "--code", "secret"])).is_err());
        assert!(parse(args(&["worker", "pair", "--code", "secret"])).is_err());
        assert!(
            parse(args(&[
                "worker",
                "connect",
                "https://edge.example/pair#pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "--enrollment-file",
                "/tmp/enrollment.json",
            ]))
            .is_err()
        );
        assert!(
            parse(args(&[
                "worker",
                "connect",
                "https://edge.example/pair#pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "--edge-origin",
                "https://edge.example",
            ]))
            .is_err()
        );
        assert!(parse(args(&["worker", "connect"])).is_err());
        assert!(parse(args(&["worker", "connect", "a", "b"])).is_err());
        assert!(parse(args(&["worker", "pair", "--ttl-seconds", "900"])).is_err());
        assert!(parse(args(&["worker", "pair", "--ttl-seconds", "59"])).is_err());
        assert_eq!(
            parse(args(&[
                "worker",
                "pair",
                "--recover-device",
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::Pair {
                ttl_seconds: 600,
                name: None,
                recover_device_id: Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned()),
                direct_only: false,
            })
        );
        assert_eq!(
            parse(args(&["worker", "pair"])).unwrap().command,
            Command::Worker(WorkerCommand::Pair {
                ttl_seconds: 600,
                name: None,
                recover_device_id: None,
                direct_only: false,
            })
        );
        assert_eq!(
            parse(args(&["worker", "credential-repair", "prepare"]))
                .unwrap()
                .command,
            Command::Worker(WorkerCommand::CredentialRepairPrepare)
        );
        assert_eq!(
            parse(args(&[
                "worker",
                "credential-repair",
                "apply",
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "--confirm",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::CredentialRepairApply {
                device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                credential_verifier_sha256:
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
            })
        );
        assert_eq!(
            parse(args(&[
                "worker",
                "credential-repair",
                "finalize",
                "--confirm"
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::CredentialRepairFinalize)
        );
        assert!(
            parse(args(&[
                "worker",
                "credential-repair",
                "apply",
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ]))
            .is_err()
        );
        assert!(parse(args(&["worker", "credential-repair", "finalize"])).is_err());
        assert_eq!(
            parse(args(&["dev", "--dry-run"])).unwrap().command,
            Command::Dev(DevCommand::Sync {
                dry_run: true,
                allow_dirty: false
            })
        );
        assert_eq!(
            parse(args(&["dev"])).unwrap().command,
            Command::Dev(DevCommand::Status)
        );
        assert_eq!(
            parse(args(&["dev", "sync", "--allow-dirty"]))
                .unwrap()
                .command,
            Command::Dev(DevCommand::Sync {
                dry_run: false,
                allow_dirty: true
            })
        );
        assert_eq!(
            parse(args(&["dev", "rollback"])).unwrap().command,
            Command::Dev(DevCommand::Rollback)
        );
        assert_eq!(
            parse(args(&["candidate", "--port", "9000"]))
                .unwrap()
                .command,
            Command::Candidate { port: Some(9000) }
        );
        assert_eq!(
            parse(args(&["tcc-broker", "install"])).unwrap().command,
            Command::TccBroker(TccBrokerCommand::Install { force: false })
        );
        assert_eq!(
            parse(args(&["tcc-broker", "install", "--force"]))
                .unwrap()
                .command,
            Command::TccBroker(TccBrokerCommand::Install { force: true })
        );
        assert_eq!(
            parse(args(&["tcc-broker", "status"])).unwrap().command,
            Command::TccBroker(TccBrokerCommand::Status)
        );
        assert_eq!(
            parse(args(&["tcc-broker", "uninstall"])).unwrap().command,
            Command::TccBroker(TccBrokerCommand::Uninstall)
        );
        assert_eq!(
            parse(args(&["__tcc-broker"])).unwrap().command,
            Command::TccBrokerRun
        );
        assert_eq!(
            parse(args(&["__tcc-herdr-host"])).unwrap().command,
            Command::TccHerdrHost
        );
        assert!(parse(args(&["__tcc-herdr-host", "sh"])).is_err());
        assert!(parse(args(&["tcc-broker", "bogus"])).is_err());
        assert_eq!(
            parse(args(&["service", "install", "--adopt-node"]))
                .unwrap()
                .command,
            Command::Service(ServiceCommand::Install { adopt_node: true })
        );
        assert_eq!(
            parse(args(&["service", "status"])).unwrap().command,
            Command::Service(ServiceCommand::Status)
        );
        assert_eq!(
            parse(args(&["service", "rollback"])).unwrap().command,
            Command::Service(ServiceCommand::Rollback)
        );
        assert_eq!(
            parse(args(&[
                "service",
                "__guardian",
                "--transaction",
                "gtx-1234-abcd",
                "--parent-pid",
                "1234"
            ]))
            .unwrap()
            .command,
            Command::Service(ServiceCommand::Guardian {
                transaction_id: "gtx-1234-abcd".to_owned(),
                parent_pid: 1234,
            })
        );
        assert_eq!(
            parse(args(&[
                "update",
                "check",
                "--manifest",
                "https://example.com/release.json"
            ]))
            .unwrap()
            .command,
            Command::Update(UpdateCommand::Check {
                manifest_url: Some("https://example.com/release.json".to_owned())
            })
        );
        assert_eq!(
            parse(args(&["update", "worker", "--job", "upd-12345678"]))
                .unwrap()
                .command,
            Command::Update(UpdateCommand::Worker {
                job_id: "upd-12345678".to_owned()
            })
        );
        assert_eq!(
            parse(args(&["update", "auto"])).unwrap().command,
            Command::Update(UpdateCommand::Auto)
        );
        assert_eq!(
            parse(args(&["update", "major-apply"])).unwrap().command,
            Command::Update(UpdateCommand::MajorApply)
        );
        assert_eq!(
            parse(args(&["update", "major-rollback"])).unwrap().command,
            Command::Update(UpdateCommand::MajorRollback)
        );
        assert_eq!(
            parse(args(&["link", "status"])).unwrap().command,
            Command::Link(LinkCommand::Status)
        );
        assert_eq!(
            parse(args(&["link", "run"])).unwrap().command,
            Command::Link(LinkCommand::Run)
        );
        assert_eq!(
            parse(args(&["link", "install"])).unwrap().command,
            Command::Link(LinkCommand::Install)
        );
        assert_eq!(
            parse(args(&["link", "uninstall"])).unwrap().command,
            Command::Link(LinkCommand::Uninstall)
        );
        assert_eq!(
            parse(args(&["link", "cutover"])).unwrap().command,
            Command::Link(LinkCommand::Cutover {
                mode: crate::link::CutoverMode::DryRun
            })
        );
        assert_eq!(
            parse(args(&["link", "cutover", "--dry-run"]))
                .unwrap()
                .command,
            Command::Link(LinkCommand::Cutover {
                mode: crate::link::CutoverMode::DryRun
            })
        );
        assert_eq!(
            parse(args(&["link", "cutover", "--execute"]))
                .unwrap()
                .command,
            Command::Link(LinkCommand::Cutover {
                mode: crate::link::CutoverMode::Execute
            })
        );
        assert_eq!(
            parse(args(&["link", "migrate-runtime-control"]))
                .unwrap()
                .command,
            Command::Link(LinkCommand::MigrateRuntimeControl {
                mode: crate::link::MigrateMode::DryRun
            })
        );
        assert_eq!(
            parse(args(&[
                "link",
                "migrate-runtime-control",
                "--write-staging"
            ]))
            .unwrap()
            .command,
            Command::Link(LinkCommand::MigrateRuntimeControl {
                mode: crate::link::MigrateMode::WriteStaging
            })
        );
        assert_eq!(
            parse(args(&["link", "migrate-runtime-control", "--apply"]))
                .unwrap()
                .command,
            Command::Link(LinkCommand::MigrateRuntimeControl {
                mode: crate::link::MigrateMode::Apply
            })
        );
        assert_eq!(
            parse(args(&["native-host", "install"])).unwrap().command,
            Command::NativeHost(NativeHostCommand::Install {
                user_data_dirs: Vec::new()
            })
        );
        assert_eq!(
            parse(args(&[
                "native-host",
                "install",
                "--user-data-dir",
                "/home/box/chrome-profile/Fork-2",
                "--user-data-dir=/home/box/chrome-profile/Fork-3"
            ]))
            .unwrap()
            .command,
            Command::NativeHost(NativeHostCommand::Install {
                user_data_dirs: vec![
                    "/home/box/chrome-profile/Fork-2".to_owned(),
                    "/home/box/chrome-profile/Fork-3".to_owned()
                ]
            })
        );
        assert!(parse(args(&["native-host", "install", "--user-data-dir"])).is_err());
        assert!(
            parse(args(&[
                "native-host",
                "status",
                "--user-data-dir",
                "/home/box/chrome-profile/Fork-2"
            ]))
            .unwrap_err()
            .contains("only valid for native-host install and native-host use")
        );
        assert_eq!(
            parse(args(&["native-host", "status"])).unwrap().command,
            Command::NativeHost(NativeHostCommand::Status)
        );
        assert_eq!(
            parse(args(&["native-host", "uninstall"])).unwrap().command,
            Command::NativeHost(NativeHostCommand::Uninstall)
        );
        assert_eq!(
            parse(args(&["native-host", "rollback"])).unwrap().command,
            Command::NativeHost(NativeHostCommand::Rollback)
        );
        assert_eq!(
            parse(args(&["native-host", "dev", "enable"]))
                .unwrap()
                .command,
            Command::NativeHost(NativeHostCommand::DevEnable { path: None })
        );
        assert_eq!(
            parse(args(&["native-host", "dev", "enable", "./extension"]))
                .unwrap()
                .command,
            Command::NativeHost(NativeHostCommand::DevEnable {
                path: Some("./extension".to_owned())
            })
        );
        assert_eq!(
            parse(args(&["native-host", "dev", "disable"]))
                .unwrap()
                .command,
            Command::NativeHost(NativeHostCommand::DevDisable)
        );
        assert_eq!(
            parse(args(&["native-host", "use", "store"]))
                .unwrap()
                .command,
            Command::NativeHost(NativeHostCommand::UseStore {
                user_data_dirs: Vec::new()
            })
        );
        assert_eq!(
            parse(args(&[
                "native-host",
                "use",
                "standalone",
                "--user-data-dir",
                "/home/box/chrome-profile/Fork-2"
            ]))
            .unwrap()
            .command,
            Command::NativeHost(NativeHostCommand::UseStandalone {
                user_data_dirs: vec!["/home/box/chrome-profile/Fork-2".to_owned()]
            })
        );
        assert_eq!(
            parse(args(&["native-host", "use", "standalone"]))
                .unwrap()
                .command,
            Command::NativeHost(NativeHostCommand::UseStandalone {
                user_data_dirs: Vec::new()
            })
        );
        assert_eq!(
            parse(args(&["native-host", "use", "dev"])).unwrap().command,
            Command::NativeHost(NativeHostCommand::UseDev {
                user_data_dirs: Vec::new()
            })
        );
        assert!(
            parse(args(&[
                "native-host",
                "dev",
                "enable",
                "--user-data-dir",
                "/tmp/profile"
            ]))
            .is_err()
        );
        assert_eq!(
            parse(args(&["extension", "standalone", "install"]))
                .unwrap()
                .command,
            Command::Extension(ExtensionCommand::StandaloneInstall {
                reference: None,
                path: None,
            })
        );
        assert_eq!(
            parse(args(&[
                "extension",
                "standalone",
                "install",
                "--ref",
                "main"
            ]))
            .unwrap()
            .command,
            Command::Extension(ExtensionCommand::StandaloneInstall {
                reference: Some("main".to_owned()),
                path: None,
            })
        );
        assert_eq!(
            parse(args(&[
                "extension",
                "standalone",
                "install",
                "--path",
                "~/Documents/herdr-mcp/extension",
                "--ref",
                "extension-v0.1.91"
            ]))
            .unwrap()
            .command,
            Command::Extension(ExtensionCommand::StandaloneInstall {
                reference: Some("extension-v0.1.91".to_owned()),
                path: Some("~/Documents/herdr-mcp/extension".to_owned()),
            })
        );
        assert!(parse(args(&["extension", "standalone", "install", "--path"])).is_err());
        assert!(
            parse(args(&[
                "extension",
                "standalone",
                "install",
                "--path",
                "one",
                "--path",
                "two"
            ]))
            .is_err()
        );
        assert_eq!(
            parse(args(&["extension", "standalone", "status"]))
                .unwrap()
                .command,
            Command::Extension(ExtensionCommand::StandaloneStatus)
        );
        assert_eq!(
            parse(args(&["extension-host"])).unwrap().command,
            Command::ExtensionHost {
                caller_origin: String::new()
            }
        );
        assert_eq!(
            parse(args(&[
                "extension-host",
                "chrome-extension://abcdefghijklmnop/"
            ]))
            .unwrap()
            .command,
            Command::ExtensionHost {
                caller_origin: "chrome-extension://abcdefghijklmnop/".to_owned()
            }
        );
        assert_eq!(
            parse(args(&[
                "artifact",
                "import",
                "--url",
                "https://edge.example/artifacts/abc",
                "--path",
                "/tmp/project/image.png",
                "--sha256",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "--confirm-busy"
            ]))
            .unwrap()
            .command,
            Command::ArtifactImport(crate::artifact_import::ImportArgs {
                url: "https://edge.example/artifacts/abc".to_owned(),
                path: "/tmp/project/image.png".to_owned(),
                expected_sha256: Some(
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()
                ),
                capability_env: "HERDR_ARTIFACT_CAPABILITY".to_owned(),
                signed_url: false,
                overwrite: false,
                confirm_dirty: false,
                confirm_busy: true,
            })
        );
        assert_eq!(
            parse(args(&[
                "artifact",
                "import",
                "--url",
                "https://signed.example/image.png?sig=abc",
                "--path",
                "/tmp/project/image.png",
                "--signed-url"
            ]))
            .unwrap()
            .command,
            Command::ArtifactImport(crate::artifact_import::ImportArgs {
                url: "https://signed.example/image.png?sig=abc".to_owned(),
                path: "/tmp/project/image.png".to_owned(),
                expected_sha256: None,
                capability_env: "HERDR_ARTIFACT_CAPABILITY".to_owned(),
                signed_url: true,
                overwrite: false,
                confirm_dirty: false,
                confirm_busy: false,
            })
        );
        assert!(
            parse(args(&[
                "artifact",
                "import",
                "--url",
                "https://signed.example/image.png?sig=abc",
                "--path",
                "/tmp/project/image.png",
                "--signed-url",
                "--capability-env",
                "CUSTOM_CAPABILITY"
            ]))
            .is_err()
        );
    }

    #[test]
    fn rejects_unknown_arguments() {
        assert!(parse(args(&["dev", "--legacy"])).is_err());
        assert!(parse(args(&["config", "legacy"])).is_err());
        assert!(parse(args(&["candidate", "--port", "0"])).is_err());
        assert!(parse(args(&["service"])).is_err());
        assert!(parse(args(&["service", "install", "--force"])).is_err());
        assert!(parse(args(&["install", "--adopt-node"])).is_err());
        assert_eq!(
            parse(args(&["update"])).unwrap().command,
            Command::Update(UpdateCommand::Apply {
                manifest_url: None,
                with_worker: false,
                force: false,
            })
        );
        assert_eq!(
            parse(args(&["update", "apply", "--with-worker"]))
                .unwrap()
                .command,
            Command::Update(UpdateCommand::Apply {
                manifest_url: None,
                with_worker: true,
                force: false,
            })
        );
        assert_eq!(
            parse(args(&["update", "--with-worker"])).unwrap().command,
            Command::Update(UpdateCommand::Apply {
                manifest_url: None,
                with_worker: true,
                force: false,
            })
        );
        assert_eq!(
            parse(args(&[
                "update",
                "apply",
                "--manifest",
                "https://example.test/runtime-manifest.json",
                "--with-worker",
            ]))
            .unwrap()
            .command,
            Command::Update(UpdateCommand::Apply {
                manifest_url: Some("https://example.test/runtime-manifest.json".to_owned()),
                with_worker: true,
                force: false,
            })
        );
        assert_eq!(
            parse(args(&["update", "apply", "--force"]))
                .unwrap()
                .command,
            Command::Update(UpdateCommand::Apply {
                manifest_url: None,
                with_worker: false,
                force: true,
            })
        );
        assert!(parse(args(&["update", "apply", "--force", "--force"])).is_err());
        assert!(parse(args(&["update", "auto", "--force"])).is_err());
        assert!(parse(args(&["update", "apply", "--with-worker", "--with-worker"])).is_err());
        assert!(parse(args(&["update", "apply", "--manifest"])).is_err());
        assert!(parse(args(&["update", "check", "--with-worker"])).is_err());
        assert!(parse(args(&["native-host"])).is_err());
        assert!(parse(args(&["native-host", "legacy"])).is_err());
        assert!(parse(args(&["native-host", "dev", "disable", "extra"])).is_err());
        assert!(parse(args(&["native-host", "use", "preview"])).is_err());
        assert!(parse(args(&["link"])).is_err());
        assert!(parse(args(&["link", "cutover", "--force"])).is_err());
        assert!(parse(args(&["link", "cutover", "--dry-run", "--execute"])).is_err());
        assert!(
            parse(args(&[
                "link",
                "migrate-runtime-control",
                "--dry-run",
                "--apply"
            ]))
            .is_err()
        );
        assert!(parse(args(&["link", "migrate-runtime-control", "--force"])).is_err());
        assert!(parse(args(&["link", "status", "extra"])).is_err());
        assert!(parse(args(&["extension-host", "https://example.com/"])).is_err());
        assert!(parse(args(&["artifact"])).is_err());
        assert!(
            parse(args(&[
                "artifact",
                "import",
                "--url",
                "https://example.com"
            ]))
            .is_err()
        );
        assert!(
            parse(args(&[
                "artifact",
                "import",
                "--url",
                "https://example.com/a",
                "--path",
                "/tmp/a.png",
                "--capability-env",
                "bad-name"
            ]))
            .is_err()
        );
        assert!(parse(args(&["status", "extra"])).is_err());
        assert!(parse(args(&["scan", "--force"])).is_err());
        assert!(parse(args(&["scan", "--json", "--json"])).is_err());
        assert!(parse(args(&["unknown"])).is_err());
    }

    #[test]
    fn parses_connector_owner_approval_without_accepting_code_on_argv() {
        assert_eq!(
            parse(args(&["connector", "approve", "req_abc"]))
                .unwrap()
                .command,
            Command::Worker(WorkerCommand::ConnectorApprove {
                request_id: "req_abc".to_owned(),
            })
        );
        let leading_dash_request_id = "--4OKVqQqj6DQtUeZnHCeFI7k5GIZSb3gLyVZu_GmVs";
        assert_eq!(
            parse(args(&["connector", "approve", leading_dash_request_id]))
                .unwrap()
                .command,
            Command::Worker(WorkerCommand::ConnectorApprove {
                request_id: leading_dash_request_id.to_owned(),
            })
        );
        assert_eq!(
            parse(args(&["connector", "cancel", leading_dash_request_id]))
                .unwrap()
                .command,
            Command::Worker(WorkerCommand::ConnectorCancel {
                request_id: leading_dash_request_id.to_owned(),
            })
        );
        assert!(parse(args(&["connector", "approve", "bad/request"])).is_err());
        assert!(parse(args(&["connector", "cancel", "bad request"])).is_err());
        assert_eq!(
            parse(args(&["connector", "list"])).unwrap().command,
            Command::Worker(WorkerCommand::ConnectorList { include_all: false })
        );
        assert_eq!(
            parse(args(&["connector", "list", "--all"]))
                .unwrap()
                .command,
            Command::Worker(WorkerCommand::ConnectorList { include_all: true })
        );
        assert_eq!(
            parse(args(&["connector", "cancel", "req_abc"]))
                .unwrap()
                .command,
            Command::Worker(WorkerCommand::ConnectorCancel {
                request_id: "req_abc".to_owned(),
            })
        );
        assert_eq!(
            parse(args(&[
                "connector",
                "revoke",
                "conn_abc123XYZ",
                "--confirm"
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::ConnectorRevoke {
                connector_id: "conn_abc123XYZ".to_owned(),
            })
        );
        assert_eq!(
            parse(args(&[
                "connector",
                "revoke-client",
                "https://legacy.example/oauth/client-metadata.json",
                "--confirm"
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::ConnectorClientRevoke {
                client_id: "https://legacy.example/oauth/client-metadata.json".to_owned(),
            })
        );
        assert_eq!(
            parse(args(&[
                "connector",
                "webchat-control",
                "allow",
                "conn_webchat_test_1",
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "chatgpt",
                "br_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "--confirm"
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::ConnectorWebChatControl {
                connector_id: "conn_webchat_test_1".to_owned(),
                device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                endpoint_ref: "be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    .to_owned(),
                provider: "chatgpt".to_owned(),
                account_ref: "br_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                    .to_owned(),
                allowed: true,
                device_wide: false,
            })
        );
        for (command, allowed) in [("allow-device", true), ("deny-device", false)] {
            assert_eq!(
                parse(args(&[
                    "connector",
                    "webchat-control",
                    command,
                    "conn_webchat_test_1",
                    "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                    "--confirm",
                ]))
                .unwrap()
                .command,
                Command::Worker(WorkerCommand::ConnectorWebChatControl {
                    connector_id: "conn_webchat_test_1".to_owned(),
                    device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                    endpoint_ref: "*".to_owned(),
                    provider: "*".to_owned(),
                    account_ref: "*".to_owned(),
                    allowed,
                    device_wide: true,
                })
            );
        }
        assert!(
            parse(args(&[
                "connector",
                "webchat-control",
                "allow-device",
                "conn_webchat_test_1",
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            ]))
            .is_err()
        );
        assert!(
            parse(args(&[
                "connector",
                "webchat-control",
                "allow",
                "conn_webchat_test_1",
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "*",
                "*",
                "--confirm",
            ]))
            .is_err()
        );
        assert_eq!(
            parse(args(&[
                "connector",
                "webchat-control",
                "allow-device",
                "demo-operator@example.com",
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "--confirm"
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::ConnectorWebChatControl {
                connector_id: "demo-operator@example.com".to_owned(),
                device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                endpoint_ref: "*".to_owned(),
                provider: "*".to_owned(),
                account_ref: "*".to_owned(),
                allowed: true,
                device_wide: true,
            })
        );
        assert!(
            parse(args(&[
                "connector",
                "webchat-control",
                "deny-device",
                "conn_webchat_test_1",
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            ]))
            .is_err()
        );
        assert_eq!(
            parse(args(&[
                "connector",
                "label",
                "conn_webchat_test_1",
                "ChatGPT-Whshang1@gmail.com"
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::ConnectorLabel {
                connector_id: "conn_webchat_test_1".to_owned(),
                platform_account: Some("chatgpt-whshang1@gmail.com".to_owned()),
            })
        );
        assert_eq!(
            parse(args(&[
                "connector",
                "label",
                "conn_webchat_test_1",
                "--clear"
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::ConnectorLabel {
                connector_id: "conn_webchat_test_1".to_owned(),
                platform_account: None,
            })
        );
        assert!(
            parse(args(&[
                "connector",
                "label",
                "conn_webchat_test_1",
                "Cursor"
            ]))
            .is_err()
        );
        assert_eq!(
            parse(args(&[
                "connector",
                "page-assist",
                "allow",
                "conn_pageassist_test_1",
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "--confirm"
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::ConnectorPageAssist {
                connector_id: "conn_pageassist_test_1".to_owned(),
                device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                endpoint_ref: "be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    .to_owned(),
                allowed: true,
            })
        );
        assert_eq!(
            parse(args(&["device", "list"])).unwrap().command,
            Command::Worker(WorkerCommand::List)
        );
        assert_eq!(
            parse(args(&["worker", "list"])).unwrap().command,
            Command::Worker(WorkerCommand::List)
        );
        assert!(parse(args(&["connector", "approve", "req_abc", "123456"])).is_err());
        assert!(parse(args(&["connector", "approve", "--code", "123456"])).is_err());
        assert!(parse(args(&["connector", "revoke", "conn_abc", "--confirm"])).is_err());
        assert!(parse(args(&["connector", "revoke", "dcr-client", "--confirm"])).is_err());
        assert!(parse(args(&["connector", "revoke", "conn_abc", "--nope"])).is_err());
        assert!(parse(args(&["connector", "revoke", "conn_abc"])).is_err());
        assert!(parse(args(&["connector", "revoke-client", "legacy"])).is_err());
        assert!(parse(args(&["connector", "list", "--unknown"])).is_err());
    }

    #[test]
    fn parses_connector_page_assist_orphans_and_migrate_dry_run() {
        assert_eq!(
            parse(args(&["connector", "page-assist", "orphans"]))
                .unwrap()
                .command,
            Command::Worker(WorkerCommand::ConnectorPageAssistOrphans {
                from: None,
                to: None,
                device_id: None
            })
        );
        assert_eq!(
            parse(args(&["connector", "page-assist", "orphans", "list"]))
                .unwrap()
                .command,
            Command::Worker(WorkerCommand::ConnectorPageAssistOrphans {
                from: None,
                to: None,
                device_id: None
            })
        );
        assert_eq!(
            parse(args(&[
                "connector",
                "page-assist",
                "migrate",
                "--from",
                "conn_old000000001",
                "--to",
                "conn_new000000001"
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::ConnectorPageAssistOrphans {
                from: Some("conn_old000000001".to_owned()),
                to: Some("conn_new000000001".to_owned()),
                device_id: None,
            })
        );
        // --confirm now runs the device-scoped write path; an explicit key rides along.
        assert_eq!(
            parse(args(&[
                "connector",
                "page-assist",
                "migrate",
                "--from",
                "conn_old000000001",
                "--to",
                "conn_new000000001",
                "--confirm",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::ConnectorPageAssistMigrate {
                from: "conn_old000000001".to_owned(),
                to: "conn_new000000001".to_owned(),
                idempotency_key: None,
                plan_digest: None,
            })
        );
        assert_eq!(
            parse(args(&[
                "connector",
                "page-assist",
                "migrate",
                "--from",
                "conn_old000000001",
                "--to",
                "conn_new000000001",
                "--idempotency-key",
                "cli-key-000000000001",
                "--confirm",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::ConnectorPageAssistMigrate {
                from: "conn_old000000001".to_owned(),
                to: "conn_new000000001".to_owned(),
                idempotency_key: Some("cli-key-000000000001".to_owned()),
                plan_digest: None,
            })
        );
        // Missing selectors or a malformed idempotency key fail closed.
        for bad in [
            &[
                "connector",
                "page-assist",
                "migrate",
                "--from",
                "conn_old000000001",
            ][..],
            &[
                "connector",
                "page-assist",
                "migrate",
                "--to",
                "conn_new000000001",
            ][..],
            &["connector", "page-assist", "migrate"][..],
            &[
                "connector",
                "page-assist",
                "migrate",
                "--from",
                "conn_old000000001",
                "--to",
                "conn_new000000001",
                "--idempotency-key",
                "short",
                "--confirm",
            ][..],
        ] {
            assert!(parse(args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parses_connector_and_worker_help_success() {
        assert_eq!(
            parse(args(&["connector", "--help"])).unwrap().command,
            Command::Help {
                section: HelpSection::Connector,
            }
        );
        assert_eq!(
            parse(args(&["connector", "-h"])).unwrap().command,
            Command::Help {
                section: HelpSection::Connector,
            }
        );
        assert_eq!(
            parse(args(&["connector", "list", "--help"]))
                .unwrap()
                .command,
            Command::Help {
                section: HelpSection::Connector,
            }
        );
        assert_eq!(
            parse(args(&["worker", "--help"])).unwrap().command,
            Command::Help {
                section: HelpSection::Worker,
            }
        );
        assert_eq!(
            parse(args(&["automation", "--help"])).unwrap().command,
            Command::Help {
                section: HelpSection::Automation,
            }
        );
    }

    #[test]
    fn parses_automation_service_principal_lifecycle() {
        assert_eq!(
            parse(args(&[
                "automation",
                "create",
                "--name",
                "gitlab:group/project:prod",
                "--device",
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::AutomationCreate {
                name: "gitlab:group/project:prod".to_owned(),
                device: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            })
        );
        // --device may precede --name.
        assert_eq!(
            parse(args(&[
                "automation",
                "create",
                "--device",
                "build-runner-01",
                "--name",
                "gitlab:ci:pipeline",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::AutomationCreate {
                name: "gitlab:ci:pipeline".to_owned(),
                device: "build-runner-01".to_owned(),
            })
        );
        assert_eq!(
            parse(args(&["automation", "list"])).unwrap().command,
            Command::Worker(WorkerCommand::AutomationList)
        );
        assert_eq!(
            parse(args(&[
                "automation",
                "rotate",
                "svc_abcdefgh1234",
                "--confirm",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::AutomationRotate {
                client_id: "svc_abcdefgh1234".to_owned(),
            })
        );
        assert_eq!(
            parse(args(&[
                "automation",
                "revoke",
                "svc_abcdefgh1234",
                "--confirm",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::AutomationRevoke {
                client_id: "svc_abcdefgh1234".to_owned(),
            })
        );
        // --device is required; a device must never be silently chosen.
        assert!(parse(args(&["automation", "create", "gitlab"])).is_err());
        assert!(parse(args(&["automation", "create", "--name", "gitlab:ci"])).is_err());
        assert!(
            parse(args(&[
                "automation",
                "create",
                "--device",
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
            ]))
            .is_err()
        );
        assert!(parse(args(&["automation", "rotate", "svc_abcdefgh1234"])).is_err());
        assert!(parse(args(&["automation", "revoke", "dcr-client", "--confirm"])).is_err());
        assert!(parse(args(&["connector", "approve", "req_abc", "123456"])).is_err());
        assert!(parse(args(&["connector", "approve", "--code", "123456"])).is_err());
        assert!(parse(args(&["connector", "revoke", "dcr-client"])).is_err());
        assert!(
            parse(args(&[
                "connector",
                "webchat-control",
                "allow",
                "conn_webchat_test_1",
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "chatgpt",
                "br_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            ]))
            .is_err()
        );
        assert!(
            parse(args(&[
                "connector",
                "page-assist",
                "allow",
                "conn_pageassist_test_1",
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            ]))
            .is_err()
        );
    }

    /// user owner | Given a wildcard Page Assist endpoint | When the command is parsed | Then it is rejected, because a pre-#713 Edge derives device-wide WebChat control from that row
    #[test]
    fn user_owner_given_wildcard_page_assist_endpoint_when_parsed_then_rejected() {
        for action in ["allow", "deny"] {
            let error = parse(args(&[
                "connector",
                "page-assist",
                action,
                "conn_pageassist_test_1",
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "*",
                "--confirm",
            ]))
            .unwrap_err();
            assert!(
                error.contains("concrete endpoint ref"),
                "{action} must refuse a wildcard endpoint: {error}"
            );
        }
        // A concrete endpoint still parses.
        assert!(
            parse(args(&[
                "connector",
                "page-assist",
                "allow",
                "conn_pageassist_test_1",
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "--confirm",
            ]))
            .is_ok()
        );
    }

    #[test]
    fn parses_instance_flag_before_command() {
        let parsed = parse(args(&["--instance", "uat", "status"])).unwrap();
        assert_eq!(parsed.instance.as_deref(), Some("uat"));
        assert_eq!(
            parsed.command,
            Command::Status {
                verbose: false,
                json: false
            }
        );
        let parsed = parse(args(&["-i", "clean", "doctor"])).unwrap();
        assert_eq!(parsed.instance.as_deref(), Some("clean"));
        assert_eq!(
            parsed.command,
            Command::Doctor {
                verbose: false,
                json: false,
                local: false,
            }
        );
        assert!(parse(args(&["--instance", "server", "status"])).is_err());
        assert!(
            parse(args(&[
                "--instance",
                "uat",
                "--instance",
                "clean",
                "status"
            ]))
            .is_err()
        );
        assert_eq!(
            parse(args(&["instance", "list"])).unwrap().command,
            Command::Instance(InstanceCommand::List)
        );
        assert_eq!(
            parse(args(&["instance", "reap", "uat043", "--confirm"]))
                .unwrap()
                .command,
            Command::Instance(InstanceCommand::Reap {
                name: "uat043".to_owned(),
            })
        );
        assert!(parse(args(&["instance", "reap", "uat043"])).is_err());
        assert!(parse(args(&["--instance", "uat", "instance", "list"])).is_err());
    }

    #[test]
    fn parses_qualification_generation_lock_commands() {
        assert_eq!(
            parse(args(&["qualification", "lock"])).unwrap().command,
            Command::Qualification(QualificationCommand::Lock)
        );
        assert_eq!(
            parse(args(&["qualification", "status"])).unwrap().command,
            Command::Qualification(QualificationCommand::Status)
        );
        assert_eq!(
            parse(args(&["qualification", "unlock"])).unwrap().command,
            Command::Qualification(QualificationCommand::Unlock)
        );
        assert_eq!(
            parse(args(&["qualification", "--help"])).unwrap().command,
            Command::Help {
                section: HelpSection::Qualification,
            }
        );
        assert!(parse(args(&["qualification"])).is_err());
        assert!(parse(args(&["qualification", "pause"])).is_err());
    }

    #[test]
    fn help_documents_user_path_ahead_of_service() {
        let text = help();
        for needle in [
            "herdr-mcp install",
            "herdr-mcp status",
            "herdr-mcp doctor",
            "herdr-mcp permissions",
            "herdr-mcp scan",
            "herdr-mcp instance list",
            "herdr-mcp qualification <lock|unlock|status>",
            "herdr-mcp connector list",
            "herdr-mcp connector approve",
            "herdr-mcp connector revoke",
            "herdr-mcp connector webchat-control",
            "herdr-mcp connector page-assist",
            "herdr-mcp automation create",
            "herdr-mcp automation list",
            "herdr-mcp connector revoke <connector-id> --confirm",
            "herdr-mcp automation create --name NAME --device <device-id-or-unique-name>",
            "herdr-mcp update",
            "herdr-mcp rollback",
            "herdr-mcp uninstall",
        ] {
            assert!(
                text.contains(needle),
                "help missing user-path command: {needle}"
            );
        }
        assert!(text.contains("herdr-mcp status [--verbose|--json]"));
        assert!(text.contains("herdr-mcp doctor [--verbose|--json|--local]"));
        assert!(text.contains("default is concise"));
        assert!(text.contains(
            "herdr-mcp doctor --local  (read-only metadata snapshot: allow-listed processes, loopback ports and config file mtimes"
        ));
        assert!(text.contains("never file contents, environment values or secrets"));
        assert!(text.contains("worker bootstrap  (macOS/Linux/Windows first device"));
        assert!(text.contains(
            "worker connect <pairing-address> [--name NAME] [--pairing-via-relay | --direct-only]  (macOS/Linux/Windows"
        ));
        assert!(text.contains("worker credential-repair prepare|apply|finalize"));
        let worker = worker_help();
        assert!(worker.contains(
            "worker pair [--ttl-seconds 600] [--name NAME] [--recover-device DEVICE_ID]"
        ));
        assert!(worker.contains("worker credential-repair prepare"));
        assert!(
            worker
                .contains("worker credential-repair apply <device-id> <sha256-verifier> --confirm")
        );
        assert!(worker.contains("worker credential-repair finalize --confirm"));
        assert!(worker.contains("device secret never crosses machines"));
        assert!(worker.contains("Enrolls this machine on macOS, Linux, or Windows"));
        assert!(text.contains(
            "connector approve <approval-request-id>  (macOS/Linux/Windows enrolled device"
        ));
        assert!(!text.contains("worker connect <pairing-address> [--name NAME]  (macOS only"));
        assert!(text.contains("User path:"));
        assert!(text.contains("Advanced / internal:"));
        assert!(text.contains("herdr-mcp link status"));
        assert!(text.contains("herdr-mcp link run"));
        assert!(text.contains("herdr-mcp link install"));
        assert!(text.contains("herdr-mcp link uninstall"));
        assert!(text.contains("herdr-mcp link cutover"));
        assert!(text.contains("herdr-mcp link migrate-runtime-control"));
        assert!(text.contains("dev.herdr-mcp.link-rust-candidate"));
        assert!(text.contains("dry-run plan/validate only"));
        assert!(text.contains("HERDR_LINK_MIGRATE_RUNTIME_CONTROL=1"));
        let install = text.find("herdr-mcp install").expect("install");
        let service = text.find("herdr-mcp service").expect("service");
        assert!(
            install < service,
            "user-path install must appear before advanced service"
        );
        let user_slice = &text[..service];
        assert!(
            !user_slice.contains("herdr-mcp service install"),
            "user path must not require service install"
        );
    }

    #[test]
    fn connector_help_discloses_page_assist_derived_wildcard_and_prune_stale() {
        let help = connector_help();
        assert!(help.contains("herdr-mcp connector page-assist <allow|deny>"));
        assert!(help.contains("provider `*`"));
        assert!(help.contains("herdr-mcp connector page-assist orphans"));
        assert!(help.contains("herdr-mcp connector prune-stale"));
        assert!(help.contains("herdr-mcp connector client create"));
        assert!(help.contains("herdr-mcp connector inspect <connector-id|approval-request-id>"));
    }

    #[test]
    fn parses_connector_client_lifecycle_and_inspect_commands() {
        let google_cb = "https://vertexaisearch.cloud.google.com/oauth-redirect";
        let extra_cb = "https://example.com/oauth/callback?tenant=team";
        assert_eq!(
            parse(args(&[
                "connector",
                "client",
                "create",
                "--name",
                "gemini-team",
                "--redirect-uri",
                google_cb,
                "--redirect-uri",
                extra_cb,
                "--redirect-uri",
                google_cb,
                "--token-auth",
                "client_secret_basic",
                "--json",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::ConnectorClientCreate {
                name: "gemini-team".to_owned(),
                redirect_uris: vec![google_cb.to_owned(), extra_cb.to_owned()],
                token_auth: "client_secret_basic".to_owned(),
                json: true,
            })
        );
        for invalid_uri in [
            "http://example.com/oauth/callback",
            "https://example.com/oauth/callback#frag",
            "https://user:pass@example.com/oauth/callback",
            "https://*.example.com/oauth/callback",
            "https://example.com/oauth/*",
        ] {
            assert!(
                parse(args(&[
                    "connector",
                    "client",
                    "create",
                    "--name",
                    "gemini-team",
                    "--redirect-uri",
                    invalid_uri,
                ]))
                .is_err(),
                "expected invalid redirect_uri {invalid_uri} to fail"
            );
        }
        assert!(
            parse(args(&[
                "connector",
                "client",
                "create",
                "--name",
                "gemini-team",
                "--redirect-uri",
                google_cb,
                "--token-auth",
                "none",
            ]))
            .is_err()
        );
        assert_eq!(
            parse(args(&["connector", "client", "list", "--all", "--json"]))
                .unwrap()
                .command,
            Command::Worker(WorkerCommand::ConnectorClientList {
                include_all: true,
                json: true,
            })
        );
        assert_eq!(
            parse(args(&[
                "connector",
                "client",
                "inspect",
                "ocl_1234567890abcdef",
                "--json"
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::ConnectorClientInspect {
                client_id: "ocl_1234567890abcdef".to_owned(),
                json: true,
            })
        );
        assert!(
            parse(args(&[
                "connector",
                "client",
                "rotate",
                "ocl_1234567890abcdef"
            ]))
            .is_err()
        );
        assert_eq!(
            parse(args(&[
                "connector",
                "client",
                "rotate",
                "ocl_1234567890abcdef",
                "--confirm",
                "--json",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::ConnectorClientRotate {
                client_id: "ocl_1234567890abcdef".to_owned(),
                json: true,
            })
        );
        assert!(
            parse(args(&[
                "connector",
                "client",
                "revoke",
                "ocl_1234567890abcdef"
            ]))
            .is_err()
        );
        assert_eq!(
            parse(args(&[
                "connector",
                "client",
                "revoke",
                "ocl_1234567890abcdef",
                "--confirm",
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::ConnectorClientRevokeManaged {
                client_id: "ocl_1234567890abcdef".to_owned(),
                json: false,
            })
        );
        assert_eq!(
            parse(args(&[
                "connector",
                "inspect",
                "conn_1234567890abcdef",
                "--json"
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::ConnectorInspect {
                target_id: "conn_1234567890abcdef".to_owned(),
                json: true,
            })
        );
        assert_eq!(
            parse(args(&["connector", "inspect", "req_approval_12345"]))
                .unwrap()
                .command,
            Command::Worker(WorkerCommand::ConnectorInspect {
                target_id: "req_approval_12345".to_owned(),
                json: false,
            })
        );
        assert!(parse(args(&["connector", "inspect", "conn_short"])).is_err());
    }

    #[test]
    fn parses_connector_prune_stale_flags() {
        assert_eq!(
            parse(args(&["connector", "prune-stale"])).unwrap().command,
            Command::Worker(WorkerCommand::ConnectorPruneStale {
                confirm: false,
                idle_days: 14,
            })
        );
        assert_eq!(
            parse(args(&[
                "connector",
                "prune-stale",
                "--dry-run",
                "--idle-days",
                "7"
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::ConnectorPruneStale {
                confirm: false,
                idle_days: 7,
            })
        );
        assert_eq!(
            parse(args(&["connector", "prune-stale", "--confirm"]))
                .unwrap()
                .command,
            Command::Worker(WorkerCommand::ConnectorPruneStale {
                confirm: true,
                idle_days: 14,
            })
        );
        assert!(
            parse(args(&[
                "connector",
                "prune-stale",
                "--dry-run",
                "--confirm"
            ]))
            .is_err()
        );
    }

    #[test]
    fn parses_host_migrate_flags_and_rejects_conflicts() {
        assert_eq!(
            parse(args(&["host", "migrate"])).unwrap().command,
            Command::Host(HostCommand::Migrate {
                execute: false,
                force_tcc: false,
                restore_split: false,
                restore_bare: false,
                app: false,
            })
        );
        assert_eq!(
            parse(args(&["host", "migrate", "--dry-run"]))
                .unwrap()
                .command,
            Command::Host(HostCommand::Migrate {
                execute: false,
                force_tcc: false,
                restore_split: false,
                restore_bare: false,
                app: false,
            })
        );
        assert_eq!(
            parse(args(&["host", "migrate", "--execute"]))
                .unwrap()
                .command,
            Command::Host(HostCommand::Migrate {
                execute: true,
                force_tcc: false,
                restore_split: false,
                restore_bare: false,
                app: false,
            })
        );
        assert_eq!(
            parse(args(&["host", "migrate", "--execute", "--force"]))
                .unwrap()
                .command,
            Command::Host(HostCommand::Migrate {
                execute: true,
                force_tcc: true,
                restore_split: false,
                restore_bare: false,
                app: false,
            })
        );
        assert_eq!(
            parse(args(&["host", "migrate", "--execute", "--app"]))
                .unwrap()
                .command,
            Command::Host(HostCommand::Migrate {
                execute: true,
                force_tcc: false,
                restore_split: false,
                restore_bare: false,
                app: true,
            })
        );
        assert_eq!(
            parse(args(&["host", "migrate", "--restore-split"]))
                .unwrap()
                .command,
            Command::Host(HostCommand::Migrate {
                execute: false,
                force_tcc: false,
                restore_split: true,
                restore_bare: false,
                app: false,
            })
        );
        assert_eq!(
            parse(args(&["host", "migrate", "--dry-run", "--execute"])).unwrap_err(),
            "host migrate --dry-run cannot be combined with --execute or --force"
        );
        assert!(parse(args(&["host", "migrate", "--dry-run", "--app"])).is_err());
        assert_eq!(
            parse(args(&["host", "migrate", "--restore-split", "--execute"])).unwrap_err(),
            "host migrate --restore-split cannot be combined with --dry-run, --execute, or --force"
        );
        assert!(parse(args(&["host", "migrate", "--restore-split", "--app"])).is_err());
        assert_eq!(
            parse(args(&["host", "migrate", "--force"])).unwrap_err(),
            "host migrate --force requires --execute"
        );
        assert!(parse(args(&["host", "migrate", "--app"])).is_err());
        assert!(parse(args(&["host", "migrate", "--execute", "--force", "--app"])).is_err());
        assert!(parse(args(&["host", "migrate", "--unknown"])).is_err());
        assert!(help().contains("herdr-mcp host migrate"));
        assert!(help().contains("--execute [--force | --app]"));
    }

    #[test]
    fn host_migrate_restore_bare_parses_and_rejects_conflicting_flags() {
        assert_eq!(
            parse(args(&["host", "migrate", "--restore-bare"]))
                .unwrap()
                .command,
            Command::Host(HostCommand::Migrate {
                execute: false,
                force_tcc: false,
                restore_split: false,
                restore_bare: true,
                app: false,
            })
        );
        for conflict in [
            vec!["host", "migrate", "--restore-bare", "--dry-run"],
            vec!["host", "migrate", "--restore-bare", "--execute"],
            vec!["host", "migrate", "--restore-bare", "--force"],
            vec!["host", "migrate", "--restore-bare", "--app"],
            vec!["host", "migrate", "--restore-bare", "--restore-split"],
        ] {
            let err = parse(args(&conflict)).unwrap_err();
            assert_eq!(
                err,
                "host migrate --restore-bare cannot be combined with --dry-run, --execute, --force, --app, or --restore-split"
            );
        }
        assert!(help().contains("--restore-bare"));
        assert!(help().contains("--execute [--force | --app]"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn dev_activate_single_host_worker_parses_and_rejects_invalid_args() {
        assert_eq!(
            parse(args(&[
                "dev",
                "activate-single-host-worker",
                "--payload",
                "/tmp/herdr-mcp",
                "--version",
                "1.5.1-dev",
                "--trigger",
                "dev_sync",
                "--source-commit",
                "0123456789abcdef"
            ]))
            .unwrap()
            .command,
            Command::Dev(DevCommand::ActivateSingleHostWorker {
                payload: std::path::PathBuf::from("/tmp/herdr-mcp"),
                version: "1.5.1-dev".to_owned(),
                source_commit: Some("0123456789abcdef".to_owned()),
                trigger: "dev_sync".to_owned(),
            })
        );
        assert_eq!(
            parse(args(&[
                "dev",
                "activate-single-host-worker",
                "--payload",
                "/tmp/prod",
                "--version",
                "1.5.1",
                "--trigger",
                "dev_rollback",
            ]))
            .unwrap()
            .command,
            Command::Dev(DevCommand::ActivateSingleHostWorker {
                payload: std::path::PathBuf::from("/tmp/prod"),
                version: "1.5.1".to_owned(),
                source_commit: None,
                trigger: "dev_rollback".to_owned(),
            })
        );
        assert!(
            parse(args(&[
                "dev",
                "activate-single-host-worker",
                "--payload",
                "/tmp/bin",
                "--version",
                "1.5.1-dev",
                "--trigger",
                "service_install",
            ]))
            .is_err()
        );
        assert!(
            parse(args(&[
                "dev",
                "activate-single-host-worker",
                "--version",
                "1.5.1-dev",
                "--trigger",
                "dev_sync",
            ]))
            .is_err()
        );
        assert!(!help().contains("activate-single-host-worker"));
    }

    #[test]
    fn every_top_level_command_accepts_help_and_webchat_send_rejects_required_app() {
        for cmd in [
            "status",
            "doctor",
            "config",
            "service",
            "link",
            "update",
            "permissions",
            "scan",
            "profile",
            "agent",
            "agent-skill",
            "browser-page",
            "dev",
            "host",
            "candidate",
            "extension",
            "native-host",
            "tcc-broker",
            "herdr-supervisor",
            "artifact",
            "network",
            "mcp-stdio",
            "lang",
            "version",
            "install",
            "rollback",
            "reinstall",
            "uninstall",
            "device",
            "git-filter",
        ] {
            let parsed = parse(args(&[cmd, "--help"]))
                .unwrap_or_else(|e| panic!("{cmd} --help failed: {e}"));
            assert!(
                matches!(parsed.command, Command::Help { .. }),
                "{cmd} --help must parse as Command::Help, got {:?}",
                parsed.command
            );
            let help_cmd =
                parse(args(&["help", cmd])).unwrap_or_else(|e| panic!("help {cmd} failed: {e}"));
            assert!(
                matches!(help_cmd.command, Command::Help { .. }),
                "help {cmd} must parse as Command::Help, got {:?}",
                help_cmd.command
            );
        }

        // `webchat send --required-app` is rejected on the wire; CLI must reject it too.
        let send_err = parse(args(&[
            "webchat",
            "send",
            "--session-ref",
            "br_session",
            "--message",
            "hello",
            "--expected-generation",
            "7",
            "--idempotency-key",
            "k1",
            "--required-app",
            "herdr",
        ]))
        .unwrap_err();
        assert!(send_err.contains("webchat create"), "{send_err}");
        let send_help_line = webchat_help()
            .lines()
            .find(|l| l.contains("herdr-mcp webchat send "))
            .expect("webchat send line in webchat_help");
        assert!(
            !send_help_line.contains("--required-app"),
            "webchat_help must not advertise send --required-app: {send_help_line}"
        );
        assert!(webchat_help().contains("dispatch-status --work-chain-id"));

        // `status --json` & `version --json`
        assert!(parse(args(&["status", "--json"])).is_ok());
        assert!(parse(args(&["status", "--json", "--verbose"])).is_err());
        assert!(parse(args(&["version", "--json"])).is_ok());

        // English & zh/ja help alignment + brand consistency
        let en = help();
        assert!(en.contains("herdr-mcp lang"));
        assert!(en.contains("herdr-mcp network repair"));
        assert!(en.contains("herdr-mcp mcp-stdio"));
        assert!(en.contains("herdr-mcp permissions <status [--json]|grant|"));
        for loc in [crate::locale::Locale::ZhCn, crate::locale::Locale::Ja] {
            let localized = crate::locale::help(HelpSection::General, loc);
            assert!(localized.contains("permissions <status [--json]|grant|"));
            assert!(localized.contains("herdr-mcp mcp-stdio"));
            assert!(localized.contains("herdr-mcp agent"));
            assert!(localized.contains("herdr-mcp worker enroll"));
            assert!(localized.contains("herdr-mcp host "));
            assert!(localized.contains("herdr-mcp service rollback --restore-split"));
            assert!(localized.contains("herdr-mcp browser-page"));
            assert!(!localized.contains("Herdr-MCP"));
        }
    }

    #[test]
    fn parses_worker_direct_only_and_self_claim_flags() {
        assert_eq!(
            parse(args(&["worker", "pair", "--direct-only"]))
                .unwrap()
                .command,
            Command::Worker(WorkerCommand::Pair {
                ttl_seconds: 600,
                name: None,
                recover_device_id: None,
                direct_only: true,
            })
        );
        assert_eq!(
            parse(args(&[
                "worker",
                "connect",
                "https://edge.example/pair#pair_abc",
                "--direct-only"
            ]))
            .unwrap()
            .command,
            Command::Worker(WorkerCommand::Connect {
                pairing_address: Some("https://edge.example/pair#pair_abc".to_owned()),
                pairing_stdin: false,
                name: None,
                pairing_via_relay: false,
                direct_only: true,
                isolated_config_dir: None,
            })
        );
        assert!(
            parse(args(&[
                "worker",
                "connect",
                "https://edge.example/pair#pair_abc",
                "--direct-only",
                "--pairing-via-relay"
            ]))
            .is_err()
        );
        assert!(
            parse(args(&[
                "worker",
                "enroll",
                "--on",
                "mac-mini",
                "--direct-only",
                "--pairing-via-relay"
            ]))
            .is_err()
        );
        assert_eq!(
            parse(args(&["worker", "self-claim", "--json"]))
                .unwrap()
                .command,
            Command::Worker(WorkerCommand::SelfClaim { json: true })
        );
    }
}
