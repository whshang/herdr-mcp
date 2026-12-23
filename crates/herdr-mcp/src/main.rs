mod agent_gate_cli;
mod agent_visibility;
mod artifact_import;
mod bootstrap_recovery;
mod browser_control;
mod browser_extension_identity;
mod capability_inventory;
mod capability_probe;
mod capability_resolver;
mod capability_scan;
mod child_process;
mod cleanup_preview;
mod cli;
mod codex_history;
mod codex_paths;
mod config;
mod contract;
mod core_terminal;
mod core_topology;
mod credential_store;
mod cross_device_pool;
mod dev;
mod device_auth;
mod device_name;
mod device_refs;
mod durable_request_ledger;
mod events;
mod exec_compact;
mod exec_evidence;
mod exec_sessions;
mod exec_tools;
mod extension_ipc;
mod fs_mutation;
mod fs_patch;
mod fs_security;
mod fs_tools;
mod git_tools;
mod github_status;
mod grant_migration;
mod herdr;
mod herdr_core;
mod herdr_dependency;
mod herdr_native;
mod herdr_supervisor;
mod hm;
mod hm_attach;
mod hm_attach_tailnet;
mod host;
mod inspect;
mod instance;
mod instance_admin;
mod link;
#[cfg(any(target_os = "linux", all(unix, test)))]
mod linux_service_manager;
mod local_agent_cli;
mod local_agent_skill;
mod local_diagnostics;
mod local_signing_identity;
mod local_skills;
mod locale;
mod log_rotate;
mod macos_credential_helper;
mod macos_keychain;
mod macos_permissions;
mod macos_privacy;
mod mcp;
mod mcp_http;
mod mcp_stdio_shim;
mod migration_journal;
mod model_alias;
mod mutation;
mod native_host;
mod native_host_install;
mod native_host_log;
// Origin-check diagnostics serve native-host status on macOS and Linux, plus
// the cross-platform unit tests. Windows has no native-host installer.
#[cfg(any(unix, test))]
mod native_host_origin_check;
mod native_tools;
mod observability;
mod pane_width;
mod patch;
mod paths;
// Read-only process observation for the macOS compatibility bridge. Standalone:
// the bridge integrator wires it into `updater::legacy_pair` later.
#[cfg(target_os = "macos")]
mod platform_observe_macos;
mod product_lifecycle;
mod progressive_skills;
mod projects;
mod prompt;
mod pty_terminal;
mod qualification;
use herdr_relay as relay;
mod machine_router;
mod release_trust;
mod request_ledger;
mod residue;
mod rex_terminal;
mod runtime_adapter;
mod runtime_meta;
mod schema;
mod semantic;
mod semantic_cli;
mod service_lifecycle;
mod service_manager;
mod single_host;
mod skill;
pub mod skill_dispatch;
mod snapshot;
mod standalone_extension;
mod state_cache;
mod state_store;
mod status;
mod tailnet_auth;
mod tailnet_localapi;
mod tailnet_sync;
mod tcc_auth;
mod tcc_broker;
mod terminal_candidates;
mod terminal_metadata;
mod terminal_ops;
mod terminal_router;
#[cfg(test)]
mod test_env;
#[cfg(test)]
mod test_source_scan;
mod text_transfer;
mod tmux_terminal;
mod tui_terminal;
mod update_scheduler;
mod updater;
mod updater_store;
#[cfg(any(target_os = "windows", test))]
mod windows_rollback;
#[cfg(target_os = "windows")]
mod windows_service_manager;
mod work_tailers;
mod workstation_profile;
// The stable PATH link is a Unix ownership primitive shared by launchd and
// systemd-user installations; on Windows it is a stable `%USERPROFILE%` user
// entry plus current-user PATH registration owned by the same module.
#[cfg(any(unix, windows, test))]
mod user_cli;
mod utility_exec;
mod web_artifact_cache;
mod webchat_grants;
mod work_capture;
mod work_compactor;
mod worker;
mod worker_bootstrap;
mod workstation;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{any::Any, io::IsTerminal, panic, process::ExitCode};

fn main() -> ExitCode {
    let default_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        if !panic_payload_is_broken_pipe(info.payload()) {
            default_hook(info);
        }
    }));
    match panic::catch_unwind(main_inner) {
        Ok(code) => code,
        Err(payload) if panic_payload_is_broken_pipe(payload.as_ref()) => ExitCode::SUCCESS,
        Err(payload) => panic::resume_unwind(payload),
    }
}

fn panic_payload_is_broken_pipe(payload: &(dyn Any + Send)) -> bool {
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied());
    message
        .is_some_and(|message| message.contains("Broken pipe") || message.contains("os error 32"))
}

fn main_inner() -> ExitCode {
    // Pin runtime start evidence at process entry so later cursor-reset
    // attribution is measured against the actual process lifetime, not the
    // first diagnostics call that happens to request build metadata.
    let _ = runtime_meta::runtime_started_at_ms();
    let raw_args = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let wants_json = raw_args
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| arg == "--json");
    match run() {
        Ok(code) => code,
        Err(error) => {
            if wants_json {
                let envelope = serde_json::json!({
                    "ok": false,
                    "code": "cli_error",
                    "message": error,
                });
                println!("{envelope}");
            } else {
                eprintln!("herdr-mcp: {error}");
            }
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode, String> {
    let mut raw_args = std::env::args_os();
    let argv0 = raw_args.next();
    let args = raw_args
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    match hm::resolve_dispatch(argv0.as_deref(), &args) {
        hm::Dispatch::Hm(hm_args) => Ok(hm::run(&hm_args, std::io::stdout().is_terminal())),
        hm::Dispatch::Public => run_public_argv(args, |_| Ok(())),
    }
}

fn run_public_argv(
    argv: impl IntoIterator<Item = String>,
    observe: impl FnOnce(service_manager::lifecycle_probe::LifecycleRequest<'_>) -> Result<(), String>,
) -> Result<ExitCode, String> {
    let parsed = cli::parse(argv)?;
    if let Some(name) = parsed.instance.as_deref() {
        // SSOT for path/label/port discovery in this process.
        unsafe { std::env::set_var("HERDR_MCP_INSTANCE", name) };
    }
    if let Some(request) =
        service_manager::lifecycle_probe::LifecycleRequest::from_public(&parsed.command)
    {
        observe(request)?;
    }
    let language = locale::resolve(parsed.lang);
    match parsed.command {
        cli::Command::Help { section } => {
            let text = locale::help(section, language);
            print!("{text}");
            Ok(ExitCode::SUCCESS)
        }
        cli::Command::Lang { preference } => {
            if let Some(value) = preference {
                locale::save_preference(&locale::preference_path()?, &value)?;
            }
            println!("{}", locale::resolve(parsed.lang).code());
            Ok(ExitCode::SUCCESS)
        }
        cli::Command::Version { json } => {
            let contract = contract::identity()?;
            if json {
                let payload = serde_json::json!({
                    "ok": true,
                    "version": runtime_meta::runtime_version(),
                    "channel": runtime_meta::runtime_channel(),
                    "contract_epoch": contract.epoch,
                    "tool_count": contract.tool_count,
                    "state_schema": state_store::SCHEMA_VERSION,
                    "contract_hash": contract.hash,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload)
                        .map_err(|e| format!("cannot serialize version: {e}"))?
                );
            } else {
                println!("herdr-mcp {}", runtime_meta::runtime_version());
                println!(
                    "contract epoch {} / {} tools",
                    contract.epoch, contract.tool_count
                );
                println!("state schema {}", state_store::SCHEMA_VERSION);
                println!("contract hash {}", contract.hash);
            }
            Ok(ExitCode::SUCCESS)
        }
        cli::Command::McpStdio { print_config } => mcp_stdio_shim::run(print_config),
        cli::Command::Status { verbose, json } => {
            let paths = paths::RuntimePaths::discover()?;
            let config = config::Config::load_for_instance(&paths.config_file, &paths.instance)?;
            if json {
                status::print_status_json(&paths, &config);
            } else {
                status::print_status(&paths, &config, language, verbose);
            }
            Ok(ExitCode::SUCCESS)
        }
        cli::Command::Doctor {
            verbose,
            json,
            local,
        } => {
            let paths = paths::RuntimePaths::discover()?;
            // 1.2 S7: a local diagnostic snapshot only needs the instance config
            // directory, so it never depends on a readable/valid config file.
            if local {
                return Ok(
                    if local_diagnostics::print_local_snapshot(&paths.config_dir) {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::from(2)
                    },
                );
            }
            let config = config::Config::load_for_instance(&paths.config_file, &paths.instance)?;
            Ok(
                if status::print_doctor(&paths, &config, language, verbose, json) {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(2)
                },
            )
        }
        cli::Command::Network(cli::NetworkCommand::Repair) => {
            let paths = paths::RuntimePaths::discover()?;
            let config = config::Config::load_for_instance(&paths.config_file, &paths.instance)?;
            let edge_origin = config.link_upstream_origin().ok_or_else(|| {
                "no Edge origin is configured; configure or bootstrap a Worker first".to_owned()
            })?;
            worker_bootstrap::repair_workers_dev_hosts_interactive(edge_origin, language)?;
            Ok(ExitCode::SUCCESS)
        }
        cli::Command::Uninstall => product_lifecycle::uninstall(),
        cli::Command::Reinstall => product_lifecycle::reinstall(),
        #[cfg(target_os = "macos")]
        cli::Command::FirstAppFdaProbe => {
            // The disclaimed FDA helper receives an empty environment. Resolve the account home.
            let home = std::env::home_dir().ok_or("missing account home")?;
            Ok(
                if tcc_auth::probe_fda_directories_sync(&home)
                    == tcc_auth::BoundedProbeOutcome::Granted
                {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(77)
                },
            )
        }
        cli::Command::DocumentsProbe => Ok(macos_privacy::run_documents_probe_child()),
        cli::Command::DocumentsAliasEnsure(path, expected) => {
            Ok(macos_privacy::run_documents_alias_ensure_child(
                std::path::Path::new(&path),
                std::path::Path::new(&expected),
            ))
        }
        cli::Command::DocumentsAliasProbe(path, expected) => {
            Ok(macos_privacy::run_documents_alias_probe_child(
                std::path::Path::new(&path),
                std::path::Path::new(&expected),
            ))
        }
        cli::Command::TccBrokerRun => Ok(tcc_broker::run_broker_once()),
        cli::Command::TccBrokerStreamRun => Ok(tcc_broker::run_broker_stream()),
        cli::Command::TccHerdrHost => tcc_broker::run_herdr_host(),
        cli::Command::CredentialHelperRun => Ok(macos_credential_helper::run_once()),
        cli::Command::TccBroker(command) => tcc_broker::run_cli(command),
        cli::Command::Permissions(command) => macos_permissions::run_cli(command, language),
        cli::Command::HerdrSupervisor(command) => herdr_supervisor::run(command),
        cli::Command::Scan {
            json,
            refresh,
            probe,
        } => capability_scan::run(capability_scan::ScanOptions {
            json,
            refresh,
            probe,
        }),
        cli::Command::Config(command) => {
            let paths = paths::RuntimePaths::discover()?;
            match command {
                cli::ConfigCommand::Path => println!("{}", paths.config_file.display()),
                cli::ConfigCommand::Show => {
                    let config =
                        config::Config::load_for_instance(&paths.config_file, &paths.instance)?;
                    print!("{}", config.render_redacted());
                }
                cli::ConfigCommand::Init { edge_origin } => {
                    let legacy_config = paths.config_file.with_file_name("config.toml");
                    if paths.config_file.exists() || legacy_config.exists() {
                        let _ =
                            config::Config::load_for_instance(&paths.config_file, &paths.instance)?;
                        return Err(format!(
                            "config already exists: {}",
                            paths.config_file.display()
                        ));
                    }
                    std::fs::create_dir_all(&paths.config_dir).map_err(|error| {
                        format!(
                            "cannot create config directory {}: {error}",
                            paths.config_dir.display()
                        )
                    })?;
                    let mut config =
                        config::Config::fresh_install_default_for_instance(&paths.instance);
                    if let Some(origin) = edge_origin {
                        config.set_edge_public_origin(&origin)?;
                    }
                    std::fs::write(&paths.config_file, config.render()).map_err(|error| {
                        format!(
                            "cannot write config {}: {error}",
                            paths.config_file.display()
                        )
                    })?;
                    #[cfg(unix)]
                    std::fs::set_permissions(
                        &paths.config_file,
                        std::fs::Permissions::from_mode(0o600),
                    )
                    .map_err(|error| {
                        format!(
                            "cannot secure config {}: {error}",
                            paths.config_file.display()
                        )
                    })?;
                    println!("created {}", paths.config_file.display());
                }
                cli::ConfigCommand::SetEdgeOrigin { edge_origin } => {
                    std::fs::create_dir_all(&paths.config_dir).map_err(|error| {
                        format!(
                            "cannot create config directory {}: {error}",
                            paths.config_dir.display()
                        )
                    })?;
                    let mut config =
                        config::Config::load_for_instance(&paths.config_file, &paths.instance)?;
                    config.set_edge_public_origin(&edge_origin)?;
                    std::fs::write(&paths.config_file, config.render()).map_err(|error| {
                        format!(
                            "cannot write config {}: {error}",
                            paths.config_file.display()
                        )
                    })?;
                    #[cfg(unix)]
                    std::fs::set_permissions(
                        &paths.config_file,
                        std::fs::Permissions::from_mode(0o600),
                    )
                    .map_err(|error| {
                        format!(
                            "cannot secure config {}: {error}",
                            paths.config_file.display()
                        )
                    })?;
                    println!("updated {}", paths.config_file.display());
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        cli::Command::Semantic(command) => semantic_cli::run(command, language),
        cli::Command::Instance(command) => instance_admin::run(command),
        cli::Command::Qualification(command) => qualification::run(command),
        cli::Command::Worker(command) => worker::run(command, language),
        cli::Command::AgentSkill(command) => local_agent_skill::run(command),
        cli::Command::Continuity(command) => local_agent_cli::run_continuity(command),
        cli::Command::Memory(command) => local_agent_cli::run_memory(command),
        cli::Command::Agent(command) => local_agent_cli::run_agent(command),
        cli::Command::WebChat(command) => local_agent_cli::run_webchat(command),
        cli::Command::BrowserPage(command) => local_agent_cli::run_browser_page(command),
        cli::Command::Dev(command) => dev::run(command),
        cli::Command::ProfileCheck { file } => workstation_profile::check(&file),
        cli::Command::Candidate { port } => {
            #[cfg(target_os = "macos")]
            {
                let p = paths::RuntimePaths::discover()?;
                service_manager::precheck_standalone_candidate(
                    &p.config_dir,
                    &p.effective_candidate_state_dir(),
                )?;
            }
            // An explicit `--port` wins. Otherwise only an explicit
            // `runtime.port` in config.json moves the standalone default, so a
            // bare `candidate` never lands on a live production runtime's port.
            // `resolve_runtime_port` is the same resolution `link run` uses, so
            // an isolated topology cannot split the two.
            let port = match port {
                Some(port) => port,
                None => {
                    let paths = paths::RuntimePaths::discover()?;
                    let configured = config::Config::explicit_runtime_port(&paths.config_file)?;
                    config::resolve_runtime_port(configured, cli::DEFAULT_CANDIDATE_PORT)
                }
            };
            #[cfg(target_os = "windows")]
            windows_service_manager::prepare_candidate_environment(port)?;
            let selection = runtime_adapter::resolve_process_backend_selection();
            candidate_startup(
                selection,
                || {
                    eprintln!("{}", child_process::reap_confirmed_orphans_on_boot());
                },
                |admitted| mcp_http::serve_candidate(port, admitted),
            )
        }
        cli::Command::Host(cli::HostCommand::Run { port }) => {
            #[cfg(target_os = "windows")]
            windows_service_manager::prepare_candidate_environment(port)?;
            let selection = runtime_adapter::resolve_process_backend_selection();
            let skip_boot_reap = std::cell::Cell::new(false);
            candidate_startup_with_precheck(
                selection,
                || {
                    #[cfg(target_os = "macos")]
                    {
                        let p = paths::RuntimePaths::discover()?;
                        if matches!(
                            service_manager::precheck_app_journal_before_host_reap_disposition(
                                &p.config_dir,
                                &p.effective_candidate_state_dir(),
                            )?,
                            Some(
                                service_manager::PrecommitHostDisposition::PrecommitHealthOnly { .. }
                            )
                        ) {
                            skip_boot_reap.set(true);
                        }
                    }
                    Ok(())
                },
                || {
                    if !skip_boot_reap.get() {
                        eprintln!("{}", child_process::reap_confirmed_orphans_on_boot());
                    }
                },
                |admitted| host::run_host(port, admitted),
            )
        }
        cli::Command::Host(cli::HostCommand::Migrate {
            execute,
            force_tcc,
            restore_split,
            restore_bare,
            app,
        }) => {
            #[cfg(target_os = "macos")]
            {
                service_manager::run_host_migrate(
                    execute,
                    force_tcc,
                    restore_split,
                    restore_bare,
                    app,
                )
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (execute, force_tcc, restore_split, restore_bare, app);
                Err("host migrate is only supported on macOS".to_owned())
            }
        }
        cli::Command::Service(command) => {
            let refresh_agent_skill = matches!(
                command,
                cli::ServiceCommand::Install { .. } | cli::ServiceCommand::Rollback
            );
            let result = service_lifecycle::run_with_locale(command, language)?;
            if refresh_agent_skill && result == ExitCode::SUCCESS {
                local_agent_skill::sync_after_install_best_effort();
            }
            Ok(result)
        }
        cli::Command::Update(command) => {
            let trigger = match &command {
                cli::UpdateCommand::Auto => Some("auto_update"),
                cli::UpdateCommand::Apply { .. } => Some("manual_update"),
                cli::UpdateCommand::MajorApply => Some("major_update"),
                _ => None,
            };
            if let Some(trigger) = trigger {
                // Fail before update network/discovery/download work. The
                // service manager re-checks under its mutation lease before
                // any generation replacement, so this early gate improves
                // latency while the service boundary remains authoritative.
                qualification::ensure_generation_change_allowed(trigger)?;
                // Detached update workers inherit this non-secret attribution
                // tag and the candidate service-install records it durably.
                unsafe { std::env::set_var("HERDR_MCP_GENERATION_TRIGGER", trigger) };
            }
            updater::run(command)
        }
        cli::Command::Extension(command) => match command {
            cli::ExtensionCommand::StandaloneInstall { reference, path } => {
                standalone_extension::run_install(standalone_extension::StandaloneInstallOptions {
                    reference,
                    load_path: path,
                })
            }
            cli::ExtensionCommand::StandaloneStatus => standalone_extension::run_status(),
        },
        cli::Command::NativeHost(command) => native_host_install::run(command),
        cli::Command::ExtensionHost { caller_origin } => native_host::run(&caller_origin),
        cli::Command::ArtifactImport(args) => artifact_import::run(args),
        // Internal clean filter wired into local Git config by write_handoff:
        // stdin → stdout, always exit 0, nothing else on stdout.
        cli::Command::GitFilterStripHandoff => Ok(work_compactor::run_git_filter_strip_handoff()),
        cli::Command::Link(command) => match command {
            cli::LinkCommand::Status => {
                #[cfg(target_os = "windows")]
                {
                    windows_service_manager::print_link_status()
                }
                #[cfg(target_os = "linux")]
                {
                    linux_service_manager::print_link_status()
                }
                #[cfg(target_os = "macos")]
                {
                    link::run_link_status()
                }
            }
            cli::LinkCommand::Run => link::run_link(),
            cli::LinkCommand::Install => {
                #[cfg(target_os = "windows")]
                {
                    windows_service_manager::install_link()?;
                    Ok(ExitCode::SUCCESS)
                }
                #[cfg(not(target_os = "windows"))]
                {
                    link::run_link_install()
                }
            }
            cli::LinkCommand::Uninstall => {
                #[cfg(target_os = "windows")]
                {
                    windows_service_manager::uninstall_link()?;
                    Ok(ExitCode::SUCCESS)
                }
                #[cfg(not(target_os = "windows"))]
                {
                    link::run_link_uninstall()
                }
            }
            cli::LinkCommand::Cutover { mode } => link::run_link_cutover(mode),
            cli::LinkCommand::Seal { mode } => link::run_link_seal(mode),
            cli::LinkCommand::MigrateRuntimeControl { mode } => {
                link::run_link_migrate_runtime_control(mode)
            }
        },
    }
}

// Admit the startup backend selection once and pass it straight into
// `serve_candidate` so every subsequent request stays pinned on it (#936, #768).
// On Unix, `herdr-core` starts with TUI workers/client detached and TUI routes
// fail-closed (`CandidateWorkerPlan::for_backend(HerdrCore)` + #973/#975/#978).
// Non-Unix platforms still refuse `herdr-core` before any startup work until
// Windows Core IPC and ACLs are verified.
fn candidate_startup<T>(
    selection: Result<runtime_adapter::RuntimeBackendSelection, String>,
    reap: impl FnOnce(),
    serve: impl FnOnce(runtime_adapter::RuntimeBackendSelection) -> Result<T, String>,
) -> Result<T, String> {
    candidate_startup_with_precheck(selection, || Ok(()), reap, serve)
}

fn candidate_startup_with_precheck<T>(
    selection: Result<runtime_adapter::RuntimeBackendSelection, String>,
    precheck: impl FnOnce() -> Result<(), String>,
    reap: impl FnOnce(),
    serve: impl FnOnce(runtime_adapter::RuntimeBackendSelection) -> Result<T, String>,
) -> Result<T, String> {
    let selection = selection?;
    if selection.backend == runtime_adapter::RuntimeBackend::HerdrCore {
        #[cfg(not(unix))]
        {
            return Err(
                "herdr_core_windows_ipc_unverified: candidate startup for herdr-core is unavailable on non-Unix platforms"
                    .to_owned(),
            );
        }
        #[cfg(unix)]
        if selection.herdr_core_socket.is_none() {
            return Err(
                "herdr_core_socket_unconfigured: candidate startup for herdr-core requires a resolved socket path"
                    .to_owned(),
            );
        }
    }
    // A known incomplete macOS transaction must not trigger startup cleanup.
    // The journal is checked again at the actual recovery/mutation boundary.
    precheck()?;
    reap();
    serve(selection)
}

#[cfg(test)]
mod candidate_startup_tests {
    use super::*;
    use std::cell::Cell;

    fn selection(
        backend: runtime_adapter::RuntimeBackend,
        herdr_core_socket: Option<std::path::PathBuf>,
    ) -> runtime_adapter::RuntimeBackendSelection {
        runtime_adapter::RuntimeBackendSelection {
            backend,
            source: "test",
            herdr_core_socket,
        }
    }

    #[test]
    fn invalid_or_unconfigured_core_selection_stops_before_reap_and_serve() {
        for selected in [
            Ok(selection(runtime_adapter::RuntimeBackend::HerdrCore, None)),
            Err("invalid backend".to_owned()),
        ] {
            let reaped = Cell::new(false);
            let served = Cell::new(false);
            let result = candidate_startup(
                selected,
                || reaped.set(true),
                |_| {
                    served.set(true);
                    Ok(())
                },
            );
            assert!(result.is_err());
            assert!(!reaped.get());
            assert!(!served.get());
        }
    }

    #[cfg(unix)]
    #[test]
    fn configured_core_selection_runs_on_unix_and_preserves_admitted_backend() {
        let reaped = Cell::new(false);
        let socket = std::path::PathBuf::from("/tmp/hc-startup-test.sock");
        let result = candidate_startup(
            Ok(selection(
                runtime_adapter::RuntimeBackend::HerdrCore,
                Some(socket.clone()),
            )),
            || reaped.set(true),
            |admitted| {
                assert!(reaped.get());
                assert_eq!(admitted.backend, runtime_adapter::RuntimeBackend::HerdrCore);
                assert_eq!(
                    admitted.herdr_core_socket.as_deref(),
                    Some(socket.as_path())
                );
                Ok(7)
            },
        );
        assert_eq!(result.unwrap(), 7);
    }

    #[cfg(not(unix))]
    #[test]
    fn core_selection_remains_blocked_before_reap_on_non_unix() {
        let reaped = Cell::new(false);
        let served = Cell::new(false);
        let result = candidate_startup(
            Ok(selection(
                runtime_adapter::RuntimeBackend::HerdrCore,
                Some(std::path::PathBuf::from("hc.sock")),
            )),
            || reaped.set(true),
            |_| {
                served.set(true);
                Ok(())
            },
        );
        assert!(
            result
                .unwrap_err()
                .contains("herdr_core_windows_ipc_unverified")
        );
        assert!(!reaped.get());
        assert!(!served.get());
    }

    #[test]
    fn tui_runs_reap_before_serve_and_preserves_result() {
        let reaped = Cell::new(false);
        let result = candidate_startup(
            Ok(selection(runtime_adapter::RuntimeBackend::Tui, None)),
            || reaped.set(true),
            |admitted| {
                assert!(reaped.get());
                assert_eq!(admitted.backend, runtime_adapter::RuntimeBackend::Tui);
                Ok(42)
            },
        );
        assert_eq!(result.unwrap(), 42);
    }
}

#[cfg(test)]
mod broken_pipe_tests {
    use super::panic_payload_is_broken_pipe;

    #[test]
    fn broken_pipe_detection_is_narrow() {
        let broken = "failed printing to stdout: Broken pipe (os error 32)".to_owned();
        let ordinary = "ordinary panic".to_owned();
        assert!(panic_payload_is_broken_pipe(&broken));
        assert!(!panic_payload_is_broken_pipe(&ordinary));
    }
}
#[cfg(all(test, target_os = "macos"))]
fn lifecycle_test_home(tag: &str) -> std::path::PathBuf {
    let h = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    let tmp = std::fs::canonicalize(std::env::temp_dir()).unwrap();
    assert_eq!(h.parent(), Some(tmp.as_path()));
    assert!(
        h.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(&format!("h3-public-{tag}-"))
    );
    assert_eq!(std::fs::canonicalize(&h).unwrap(), h);
    assert_eq!(
        std::env::var_os("HERDR_MCP_CONFIG_DIR").as_deref(),
        Some(h.join("primary").as_os_str())
    );
    assert!(std::env::var_os("HERDR_MCP_STATE_DIR").is_none());
    h
}

#[cfg(all(test, target_os = "macos"))]
fn lifecycle_public_child(test: &str, tag: &str, redirect: bool, material: &str) {
    let root = std::fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(format!(
            "h3-public-{tag}-{}-{}-{material}",
            std::process::id(),
            redirect
        ));
    assert!(!root.exists());
    std::fs::create_dir(&root).unwrap();
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", test, "--nocapture"])
        .env("H3_PUBLIC_CASE", material)
        .env("HOME", &root)
        .env("HERDR_MCP_CONFIG_DIR", root.join("primary"))
        .env_remove("HERDR_MCP_STATE_DIR")
        .env_remove("HERDR_MCP_INSTANCE")
        .env(
            "HERDR_MCP_GUI_WORKER_RESULT_FILE",
            root.join("gui-result.json"),
        )
        .env("HERDR_MCP_EXEC_ID", "test-no-service")
        .env("HERDR_MCP_GENERATION_TRIGGER", "original-attribution")
        .env_remove("HERDR_MCP_DEV_STATE_DIR");
    if redirect {
        cmd.env("HERDR_MCP_DEV_STATE_DIR", root.join("redirected-devstate"));
    }
    let result = cmd.output().unwrap();
    std::fs::remove_dir_all(root).unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        String::from_utf8_lossy(&result.stdout).contains("1 passed"),
        "child filter must run the real named test"
    );
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn lifecycle_public_parent_default_candidate_existing_ledger_is_not_fresh() {
    use service_manager::lifecycle_probe::{LifecycleIntent as I, LifecycleRequest as R};
    use std::os::unix::fs::PermissionsExt;
    let Ok(case) = std::env::var("H3_PUBLIC_CASE") else {
        for redirected in [false, true] {
            for material in ["state.db", "state.db-wal", "fresh"] {
                lifecycle_public_child(
                    "lifecycle_public_parent_default_candidate_existing_ledger_is_not_fresh",
                    "candidate",
                    redirected,
                    material,
                );
            }
        }
        return;
    };
    let home = lifecycle_test_home("candidate");
    let source = std::env::var_os("HERDR_MCP_DEV_STATE_DIR").map(std::path::PathBuf::from);
    assert!(
        source
            .as_ref()
            .is_none_or(|s| s == &home.join("redirected-devstate"))
    );
    let alt = source
        .unwrap_or_else(|| home.join(".config/herdr-mcp-dev"))
        .join("candidate");
    assert!(["state.db", "state.db-wal", "fresh"].contains(&case.as_str()));
    let file = alt.join(&case);
    if case != "fresh" {
        std::fs::create_dir_all(&alt).unwrap();
        std::fs::write(&file, b"standalone candidate bytes").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
    }
    let observed = R::DirectInstall {
        override_payload: Some(std::path::Path::new("/usr/bin/true")),
    }
    .project();
    if case == "fresh" {
        assert!(matches!(observed, I::FreshOnDisk { .. }), "{observed:?}");
        assert!(!alt.exists());
    } else {
        assert_eq!(
            observed,
            I::Unknown("standalone_candidate_contains_ledger_or_sidecar")
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"standalone candidate bytes");
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o640
        );
        let names: Vec<_> = std::fs::read_dir(alt)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(case)]);
    }
    assert!(!home.join("primary").exists());
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn lifecycle_public_update_apply_and_dev_rollback_stop_before_public_dispatch() {
    use service_manager::lifecycle_probe::{
        LifecycleIntent as I, LifecycleRequest as R, PendingOperation as P,
    };
    use std::os::unix::fs::PermissionsExt;
    if std::env::var_os("H3_PUBLIC_CASE").is_none() {
        for receipts in ["none", "existing"] {
            lifecycle_public_child(
                "lifecycle_public_update_apply_and_dev_rollback_stop_before_public_dispatch",
                "argv",
                false,
                receipts,
            );
        }
        return;
    }
    let home = lifecycle_test_home("argv");
    let config = home.join("primary");
    std::fs::create_dir_all(config.join("update")).unwrap();
    std::fs::create_dir(config.join("qualification")).unwrap();
    // Independent tripwire: never attempt a download if the public observer regresses.
    std::fs::write(
        config.join("qualification/lock.json"),
        b"invalid qualification sentinel",
    )
    .unwrap();
    let receipts = std::env::var("H3_PUBLIC_CASE").unwrap();
    assert!(["none", "existing"].contains(&receipts.as_str()));
    let jobs = config.join("update/jobs");
    let gui = home.join("gui-result.json");
    let staged = jobs.join("previous-job/payload");
    let mut files = vec![config.join("state.db"), config.join("update/state.db")];
    if receipts == "existing" {
        std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
        files.extend([staged.clone(), gui.clone()]);
    }
    for file in &files {
        std::fs::write(file, b"untouched fixture bytes").unwrap();
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o640)).unwrap();
    }
    for (argv, kind) in [
        (&["update", "apply", "--force"][..], P::UpdateApply),
        (&["dev", "rollback"][..], P::DevRollback),
    ] {
        let mut seen = 0;
        let result = run_public_argv(argv.iter().map(|s| s.to_string()), |r| {
            seen += 1;
            assert_eq!(r, R::Pending(kind));
            assert_eq!(r.project(), I::Unknown("public_target_not_yet_resolved"));
            Err("stopped by read-only observer".to_owned())
        });
        assert_eq!(result.unwrap_err(), "stopped by read-only observer");
        assert_eq!(seen, 1);
        assert_eq!(
            std::env::var("HERDR_MCP_GENERATION_TRIGGER").unwrap(),
            "original-attribution"
        );
        for file in &files {
            assert_eq!(std::fs::read(file).unwrap(), b"untouched fixture bytes");
            assert_eq!(
                std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o640
            );
            for suffix in ["-wal", "-shm", "-journal"] {
                assert!(!std::path::PathBuf::from(format!("{}{suffix}", file.display())).exists());
            }
        }
        if receipts == "existing" {
            let entries: Vec<_> = std::fs::read_dir(&jobs)
                .unwrap()
                .map(|x| x.unwrap().file_name())
                .collect();
            assert_eq!(entries, vec![std::ffi::OsString::from("previous-job")]);
        } else {
            assert!(!jobs.exists() && !gui.exists());
        }
        assert!(!config.join("runtime").exists() && !home.join("Library/LaunchAgents").exists());
        assert!(!home.join("Applications").exists());
    }
}
