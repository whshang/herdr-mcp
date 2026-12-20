use crate::config::Config;
use crate::herdr::HerdrClient;
use crate::herdr_native;
use crate::herdr_supervisor;
use crate::macos_privacy;
use crate::native_host_install;
use crate::native_tools;
use crate::paths::RuntimePaths;
use crate::service_manager;
use crate::snapshot;
use crate::state_cache::{EventCache, EventCacheHealth};
use crate::updater_store::UpdateStore;
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, PermissionsExt};

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum RuntimeHealth {
    Healthy(u16),
    UnexpectedHttp(u16),
    Unreachable,
}

#[derive(Debug)]
struct StatusReport {
    runtime: RuntimeHealth,
    herdr_transport_reachable: bool,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum DiagnosticState {
    Pass,
    Fail,
    NotProbed,
}

impl DiagnosticState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::NotProbed => "not_probed",
        }
    }
}

#[derive(Debug, Clone)]
struct AuthenticatedMcpProbe {
    state: DiagnosticState,
    detail: String,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum OverallReadiness {
    Fail,
    NotProven,
}

impl OverallReadiness {
    fn as_str(self) -> &'static str {
        match self {
            Self::Fail => "fail",
            Self::NotProven => "not_proven",
        }
    }
}

#[derive(Debug)]
struct EventCacheProbe {
    healthy: bool,
    mode: &'static str,
    cursor: u64,
    digest_events: usize,
    agents: usize,
    workspaces: usize,
    snapshot_panes: usize,
    stream_events: u64,
    last_event_at: Option<String>,
    needs_reconcile: bool,
    error: Option<String>,
}

/// #926: read-only view of active single-writer `mutation_leases` (#923) for
/// `herdr-mcp doctor` and `herdr-mcp status --verbose`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationLeaseView {
    pub project_root: String,
    pub lane_key: String,
    pub holder_id: String,
    pub lease_epoch: i64,
    pub workspace_id: Option<String>,
    pub pane_id: Option<String>,
    pub branch: Option<String>,
    pub acquired_at: i64,
    pub expires_at: i64,
    pub intent: String,
    pub readers: Vec<crate::state_store::mutation_leases::MutationLeaseReader>,
}

#[derive(serde::Deserialize)]
struct StatusStoredReader {
    #[serde(flatten)]
    reader: crate::state_store::mutation_leases::MutationLeaseReader,
    token_sha256: String,
    #[serde(rename = "updated_at")]
    _updated_at: i64,
    epoch: i64,
}

impl StatusStoredReader {
    fn valid_for_epoch(&self, epoch: i64) -> bool {
        let valid_id = |value: &str| {
            !value.is_empty()
                && value == value.trim()
                && value.len() <= crate::state_store::mutation_leases::MAX_MUTATION_LEASE_ID_BYTES
                && !value.chars().any(char::is_control)
        };
        self.epoch == epoch
            && valid_id(&self.reader.holder_id)
            && [
                &self.reader.device_id,
                &self.reader.workspace_id,
                &self.reader.pane_id,
                &self.reader.branch,
            ]
            .into_iter()
            .all(|value| value.as_deref().is_none_or(valid_id))
            && self.token_sha256.len() == 64
            && self.token_sha256.chars().all(|c| c.is_ascii_hexdigit())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutationLeasesProbe {
    /// `state.db` does not exist; doctor must not create it.
    Absent,
    /// The store predates #923 and has no `mutation_leases` table yet.
    Uninitialized,
    /// Rows exist but none is currently active (all expired or released).
    Idle,
    Active(Vec<MutationLeaseView>),
    /// Present but unreadable; observational only, never fails doctor.
    Unreadable,
}

impl MutationLeasesProbe {
    pub fn state(&self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Uninitialized => "uninitialized",
            Self::Idle => "idle",
            Self::Active(_) => "active",
            Self::Unreadable => "unreadable",
        }
    }

    pub fn active_count(&self) -> usize {
        match self {
            Self::Active(leases) => leases.len(),
            _ => 0,
        }
    }
}

/// #926: observe active `mutation_leases` without creating, migrating or
/// locking the state database for writes.
///
/// Mirrors `probe_continuity_journal` (#834): a missing file reports `Absent`
/// (never created), a store without the auxiliary `mutation_leases` table
/// (pre-#923 schema) reports `Uninitialized`, and any open/read failure stays
/// a non-fatal `Unreadable`. Active rows are filtered with the same predicate
/// the store uses (`released_at IS NULL AND expires_at > now_ms`) and bounded
/// to 32 rows so a pathological lane explosion cannot flood doctor output.
pub fn probe_mutation_leases(state_db_path: &Path, now_ms: i64) -> MutationLeasesProbe {
    if !state_db_path.is_file() {
        return MutationLeasesProbe::Absent;
    }
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        state_db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return MutationLeasesProbe::Unreadable;
    };
    if conn.busy_timeout(Duration::from_millis(250)).is_err() {
        return MutationLeasesProbe::Unreadable;
    }
    let table_exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'mutation_leases')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if !table_exists {
        return MutationLeasesProbe::Uninitialized;
    }
    // Older binaries may have created the table without either auxiliary column.
    let has_column = |name: &str| -> rusqlite::Result<bool> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('mutation_leases') WHERE name = ?1)",
            [name],
            |row| row.get(0),
        )
    };
    let (Ok(has_intent), Ok(has_readers)) = (has_column("intent"), has_column("readers_json"))
    else {
        return MutationLeasesProbe::Unreadable;
    };
    let sql = format!(
        "SELECT project_root, lane_key, holder_id, lease_epoch,
                workspace_id, pane_id, branch, acquired_at, expires_at, {}, {}
           FROM mutation_leases
          WHERE released_at IS NULL AND expires_at > ?1
          ORDER BY project_root, lane_key
          LIMIT 32",
        if has_intent { "intent" } else { "NULL" },
        if has_readers { "readers_json" } else { "NULL" },
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(stmt) => stmt,
        Err(_) => return MutationLeasesProbe::Unreadable,
    };
    let leases = match stmt.query_map([now_ms], |row| {
        let lease_epoch: i64 = row.get(3)?;
        let intent: Option<String> = row.get(9)?;
        let intent = if intent.as_deref() == Some("read") {
            "read"
        } else {
            "write"
        };
        let readers_json: Option<String> = row.get(10)?;
        let readers = if intent == "read" {
            let stored: Vec<StatusStoredReader> =
                serde_json::from_str(readers_json.as_deref().unwrap_or("[]")).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        10,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?;
            stored
                .into_iter()
                .filter(|entry| entry.valid_for_epoch(lease_epoch))
                .take(64)
                .filter(|entry| entry.reader.expires_at > now_ms)
                .map(|entry| entry.reader)
                .collect()
        } else {
            Vec::new()
        };
        Ok(MutationLeaseView {
            project_root: row.get(0)?,
            lane_key: row.get(1)?,
            holder_id: row.get(2)?,
            lease_epoch,
            workspace_id: row.get(4)?,
            pane_id: row.get(5)?,
            branch: row.get(6)?,
            acquired_at: row.get(7)?,
            expires_at: row.get(8)?,
            intent: intent.to_owned(),
            readers,
        })
    }) {
        Ok(rows) => match rows.collect::<rusqlite::Result<Vec<_>>>() {
            Ok(leases) => leases,
            Err(_) => return MutationLeasesProbe::Unreadable,
        },
        Err(_) => return MutationLeasesProbe::Unreadable,
    };
    if leases.is_empty() {
        MutationLeasesProbe::Idle
    } else {
        MutationLeasesProbe::Active(leases)
    }
}

fn collect(paths: &RuntimePaths, config: &Config) -> StatusReport {
    let probe_herdr = crate::runtime_adapter::resolve_backend_selection(config)
        .map(|sel| sel.backend != crate::runtime_adapter::RuntimeBackend::None)
        .unwrap_or(true);
    StatusReport {
        runtime: probe_runtime(config.runtime_port),
        herdr_transport_reachable: probe_herdr && probe_herdr_transport(paths),
    }
}

pub fn print_status(
    paths: &RuntimePaths,
    config: &Config,
    language: crate::locale::Locale,
    verbose: bool,
) {
    if verbose {
        print_status_verbose(paths, config, language);
        return;
    }

    let report = collect(paths, config);
    let cli_probe = herdr_native::probe_cli();
    let server_version = paths
        .herdr_socket
        .as_ref()
        .and_then(|socket| HerdrClient::new(socket).ping().ok())
        .and_then(|pong| {
            pong.get("version")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    let native_runtime = herdr_native::project_runtime(&cli_probe, server_version.as_deref(), 0);
    let tcc = crate::tcc_broker::upgrade_status(&paths.config_dir);
    let tcc_summary =
        if crate::tcc_broker::status_line(&paths.config_dir).starts_with("not installed") {
            language
                .text("not installed", "未安装", "未インストール")
                .to_owned()
        } else if tcc.metadata_invalid.is_some() {
            language
                .text("needs repair", "需要修复", "修復が必要")
                .to_owned()
        } else if tcc.update_available {
            if tcc.update_requires_reauthorization {
                language
                    .text(
                        "update available · macOS authorization required",
                        "可更新 · 需要重新授权 macOS 权限",
                        "更新あり · macOS の再認証が必要",
                    )
                    .to_owned()
            } else {
                language
                    .text("update available", "可更新", "更新あり")
                    .to_owned()
            }
        } else {
            "OK".to_owned()
        };
    let scheduler = crate::update_scheduler::status_line();
    let scheduler = if scheduler.starts_with("daily,") {
        language.text("daily background", "每日后台", "毎日バックグラウンド")
    } else {
        scheduler.as_str()
    };

    let admission = probe_runtime_admission(config.runtime_port);
    let runtime_backend_json =
        crate::runtime_adapter::doctor_report_json_with_admission(config, admission.as_ref());
    let selected_backend = runtime_backend_json["selected"]
        .as_str()
        .unwrap_or("invalid");
    let backend_source = runtime_backend_json["source"].as_str().unwrap_or("unknown");
    let backend_admission = runtime_backend_json["process_admission"]
        .as_str()
        .unwrap_or("not_observed");
    let herdr_core = crate::herdr_core::probe();

    println!(
        "Herdr MCP {} · {}",
        crate::runtime_meta::runtime_version(),
        crate::runtime_meta::runtime_channel()
    );
    println!(
        "{}: {} · http://127.0.0.1:{}/mcp (loopback open)",
        language.text("Runtime", "运行时", "ランタイム"),
        if matches!(report.runtime, RuntimeHealth::Healthy(_)) {
            "OK"
        } else {
            "FAIL"
        },
        config.runtime_port
    );
    println!(
        "{}: {} · source={} · admission={}",
        language.text("Backend", "后端", "バックエンド"),
        selected_backend,
        backend_source,
        backend_admission
    );
    if selected_backend == "herdr-core" {
        let session_ok = runtime_backend_json
            .pointer("/herdr_core_session/ok")
            .and_then(Value::as_bool)
            == Some(true);
        let core_version = runtime_backend_json
            .pointer("/herdr_core_session/version")
            .and_then(Value::as_str)
            .or(herdr_core.version.as_deref())
            .unwrap_or("unknown");
        let live = runtime_backend_json
            .pointer("/herdr_core_session/live_terminals")
            .and_then(Value::as_u64);
        let finished = runtime_backend_json
            .pointer("/herdr_core_session/finished_terminals")
            .and_then(Value::as_u64);
        if let (Some(live), Some(finished)) = (live, finished) {
            println!(
                "Herdr Core: {} · {} · terminals live={} finished={}",
                if session_ok { "OK" } else { "FAIL" },
                core_version,
                live,
                finished
            );
        } else {
            let reason = runtime_backend_json
                .pointer("/herdr_core_session/code")
                .and_then(Value::as_str)
                .unwrap_or("unreachable");
            let detail = runtime_backend_json
                .pointer("/herdr_core_session/detail")
                .and_then(Value::as_str);
            let socket_path = runtime_backend_json
                .pointer("/herdr_core_session/socket_path")
                .and_then(Value::as_str);
            println!(
                "Herdr Core: {} · {} · {}{}",
                if session_ok { "OK" } else { "FAIL" },
                core_version,
                reason,
                format_herdr_core_status_failure_suffix(detail, socket_path)
            );
        }
    } else if selected_backend == "none" {
        println!(
            "{}: not_configured",
            language.text("Terminal", "终端", "ターミナル")
        );
    } else {
        println!(
            "Herdr: {} · CLI {} · server {}",
            if report.herdr_transport_reachable {
                "OK"
            } else {
                "FAIL"
            },
            native_runtime["cli_version"].as_str().unwrap_or("unknown"),
            native_runtime["server_version"]
                .as_str()
                .unwrap_or("unknown")
        );
        if selected_backend == "tui" && herdr_core.present {
            println!("{}", crate::herdr_core::warning_line(&herdr_core, language));
        }
    }
    if backend_admission == "drifted" {
        println!(
            "WARN runtime_backend_drift: {}",
            language.text(
                "running process admitted a different backend/socket than current config — run `herdr-mcp service restart` to apply changes",
                "运行中进程已准入的后端/socket 与当前配置不一致 — 请运行 `herdr-mcp service restart` 使配置生效",
                "実行中プロセスが承認したバックエンド/socket が現在の設定と一致しません — `herdr-mcp service restart` を実行してください",
            )
        );
    }
    println!(
        "{}: {} · {scheduler}",
        language.text("Updates", "更新", "更新"),
        if config.update_check {
            config.update_channel.as_str()
        } else {
            language.text("disabled", "已关闭", "無効")
        }
    );
    if let Some(pause) = crate::tcc_auth::persisted_tcc_update_pause(&paths.config_dir) {
        println!(
            "Update paused (TCC re-authorization): target={} reason={} · next: {}",
            pause.target_version, pause.reason, pause.one_command_guidance
        );
    }
    let runtime_tcc_auth =
        crate::tcc_auth::collect_managed_host_tcc_status(&paths.config_dir, config.runtime_port);
    println!(
        "TCC: {}",
        crate::tcc_auth::format_status_tcc_line(&runtime_tcc_auth, &tcc_summary, language)
    );
    println!("{}", semantic_status_line(language));
    let webchat_grants = crate::webchat_grants::snapshot(paths);
    println!("{}", webchat_grants.one_line_summary(language));
    let device_auth =
        crate::device_auth::inspect_device_auth_observability(&paths.config_dir, config);
    println!(
        "{}",
        format_device_auth_status_line(&device_auth, false, language)
    );
    println!();
    println!(
        "{}: herdr-mcp status --verbose | --json",
        language.text("Details", "详细信息", "詳細")
    );
}

fn format_device_auth_status_line(
    obs: &crate::device_auth::DeviceAuthObservability,
    verbose: bool,
    language: crate::locale::Locale,
) -> String {
    let label = language.text("Device auth", "设备鉴权", "デバイス認証");
    match obs.public_key_fingerprint.as_deref() {
        Some(fp) => {
            let shown = if verbose { fp } else { &fp[..fp.len().min(16)] };
            format!("{label}: {} (pubkey_fp={shown})", obs.mode)
        }
        None => format!("{label}: {}", obs.mode),
    }
}

pub(crate) fn print_status_json(paths: &RuntimePaths, config: &Config) {
    let report = collect(paths, config);
    let admission = probe_runtime_admission(config.runtime_port);
    let runtime_backend_json =
        crate::runtime_adapter::doctor_report_json_with_admission(config, admission.as_ref());
    let runtime_tcc_auth =
        crate::tcc_auth::collect_managed_host_tcc_status(&paths.config_dir, config.runtime_port);
    let webchat_grants = crate::webchat_grants::snapshot(paths);
    let device_auth =
        crate::device_auth::inspect_device_auth_observability(&paths.config_dir, config);
    let payload = json!({
        "ok": matches!(report.runtime, RuntimeHealth::Healthy(_)),
        "version": crate::runtime_meta::runtime_version(),
        "channel": crate::runtime_meta::runtime_channel(),
        "runtime_port": config.runtime_port,
        "runtime_healthy": matches!(report.runtime, RuntimeHealth::Healthy(_)),
        "herdr_transport_reachable": report.herdr_transport_reachable,
        "runtime_backend": runtime_backend_json,
        "tcc_authorization": runtime_tcc_auth.as_health_json(),
        "webchat_grants": webchat_grants.as_json(),
        "device_auth": device_auth.as_json(),
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_owned())
    );
}

fn print_status_verbose(paths: &RuntimePaths, config: &Config, language: crate::locale::Locale) {
    let report = collect(paths, config);
    let admission = probe_runtime_admission(config.runtime_port);
    let runtime_backend_json =
        crate::runtime_adapter::doctor_report_json_with_admission(config, admission.as_ref());
    let selected_backend = runtime_backend_json["selected"]
        .as_str()
        .unwrap_or("invalid");
    let cli_probe = herdr_native::probe_cli();
    let server_version = if selected_backend != "none" {
        paths
            .herdr_socket
            .as_ref()
            .and_then(|socket| HerdrClient::new(socket).ping().ok())
            .and_then(|pong| {
                pong.get("version")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
    } else {
        None
    };
    let native_runtime = herdr_native::project_runtime(&cli_probe, server_version.as_deref(), 0);
    println!("Herdr MCP {}", crate::runtime_meta::runtime_version());
    println!(
        "{}: {}",
        language.text("runtime channel", "运行通道", "ランタイムチャネル"),
        crate::runtime_meta::runtime_channel()
    );
    println!(
        "{}: {}{}",
        language.text("runtime source", "运行源码", "ランタイムソース"),
        crate::runtime_meta::compiled_source_commit().unwrap_or("release"),
        if crate::runtime_meta::compiled_source_dirty() {
            " (dirty)"
        } else {
            ""
        }
    );
    println!(
        "{}: {}",
        language.text("config", "配置", "設定"),
        paths.config_file.display()
    );
    println!(
        "{}: {}",
        language.text("runtime", "运行时", "ランタイム"),
        runtime_label(report.runtime, config.runtime_port)
    );
    println!(
        "mcp: http://127.0.0.1:{}/mcp (local_auth=loopback_open)",
        config.runtime_port
    );
    if selected_backend == "none" {
        println!(
            "{}: not_configured",
            language.text("terminal", "终端", "ターミナル")
        );
    } else {
        println!(
            "{}: {}",
            language.text("herdr transport", "Herdr 本地传输", "Herdr ローカル通信"),
            if report.herdr_transport_reachable {
                language.text("reachable", "可达", "到達可能")
            } else {
                language.text("unreachable", "不可达", "到達不可")
            }
        );
    }
    println!(
        "{}: cli={} server={} state={} machine_forwarding={} saved_machines={}",
        language.text("herdr native", "Herdr 原生运行时", "Herdr ネイティブ"),
        native_runtime["cli_version"].as_str().unwrap_or("unknown"),
        native_runtime["server_version"]
            .as_str()
            .unwrap_or("unknown"),
        native_runtime["version_state"]
            .as_str()
            .unwrap_or("unknown"),
        native_runtime["machine_forwarding"]
            .as_bool()
            .map(|value| if value { "true" } else { "false" })
            .unwrap_or("unknown"),
        native_runtime["saved_machine_count"]
            .as_u64()
            .map(|value| value.to_string())
            .as_deref()
            .unwrap_or("unknown")
    );
    println!(
        "{}: {}",
        language.text("tcc broker", "TCC broker", "TCC broker"),
        crate::tcc_broker::status_line(&paths.config_dir)
    );
    let runtime_tcc_auth =
        crate::tcc_auth::collect_managed_host_tcc_status(&paths.config_dir, config.runtime_port);
    println!(
        "{}: {}",
        language.text("tcc authorization", "TCC 授权状态", "TCC 認可状態"),
        crate::tcc_auth::format_status_tcc_verbose_line(&runtime_tcc_auth)
    );
    println!(
        "{}: {} (admission={})",
        language.text("runtime backend", "运行时后端", "ランタイムバックエンド"),
        crate::runtime_adapter::status_line(config),
        runtime_backend_json["process_admission"]
            .as_str()
            .unwrap_or("not_observed"),
    );
    if runtime_backend_json["selected"].as_str() == Some("herdr-core")
        && let Some(session) = runtime_backend_json.get("herdr_core_session")
    {
        println!(
            "{}: {}",
            language.text(
                "herdr core session",
                "Herdr Core 会话",
                "Herdr Core セッション"
            ),
            format_herdr_core_verbose_session_fields(session),
        );
    }
    println!(
        "{}: {}",
        language.text("update channel", "更新通道", "更新チャネル"),
        config.update_channel.as_str()
    );
    println!(
        "{}: {}",
        language.text("update checks", "更新检查", "更新チェック"),
        if config.update_check {
            language.text("enabled", "已启用", "有効")
        } else {
            language.text("disabled", "已关闭", "無効")
        }
    );
    println!("{}", semantic_status_line(language));
    println!(
        "{}: {}",
        language.text(
            "auto update scheduler",
            "自动更新调度",
            "自動更新スケジューラ"
        ),
        crate::update_scheduler::status_line()
    );
    if let Some(pause) = crate::tcc_auth::persisted_tcc_update_pause(&paths.config_dir) {
        println!(
            "{}: paused=true target={} reason={} command=`{}` next_action={}",
            language.text("update tcc pause", "更新 TCC 暂停", "更新 TCC 一時停止"),
            pause.target_version,
            pause.reason,
            pause.one_command_guidance,
            pause.next_action
        );
    }
    println!(
        "{}: {}",
        language.text("lifecycle residue", "生命周期残留", "ライフサイクル残留"),
        crate::residue::status_line()
    );
    // #926: surface active single-writer mutation leases beside the other
    // observational state lines. Read-only; never affects health verdicts.
    let mutation_leases_state_dir = std::env::var_os("HERDR_MCP_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| paths.config_dir.clone());
    let mutation_leases =
        probe_mutation_leases(&mutation_leases_state_dir.join("state.db"), unix_now_ms());
    println!(
        "{}",
        mutation_leases_status_line(&mutation_leases, language)
    );
    println!(
        "{}: {}",
        language.text("relay pool", "Relay 池", "Relay プール"),
        crate::link::relay_manifest::status_line(paths, unix_now_seconds())
    );
    println!(
        "{}: {}",
        language.text("relay use", "Relay 用途", "Relay 用途"),
        crate::link::RELAY_POLICY_DESCRIPTION
    );
    println!(
        "{}: {}",
        language.text(
            "local agent skill",
            "本地 Agent Skill",
            "ローカル Agent Skill"
        ),
        crate::local_agent_skill::status_line()
    );
    let webchat_grants = crate::webchat_grants::snapshot(paths);
    println!(
        "{}",
        crate::webchat_grants::summary_line(&webchat_grants, language)
    );
    let grants_hint = webchat_grants.hint(language);
    // `concise_lines()` starts with the `state=` rollup line, already printed
    // above as `summary_line`; skip it so detail lines are not duplicated.
    for line in webchat_grants.concise_lines(language).iter().skip(1) {
        println!("{line}");
    }
    println!("{grants_hint}");
    let device_auth =
        crate::device_auth::inspect_device_auth_observability(&paths.config_dir, config);
    println!(
        "{}",
        format_device_auth_status_line(&device_auth, true, language)
    );
    let herdr_core = crate::herdr_core::probe();
    let tui_selected = crate::runtime_adapter::resolve_backend_selection(config)
        .map(|sel| sel.backend == crate::runtime_adapter::RuntimeBackend::Tui)
        .unwrap_or(false);
    if tui_selected && herdr_core.present {
        println!("{}", crate::herdr_core::warning_line(&herdr_core, language));
    }
}

fn format_herdr_core_status_failure_suffix(
    detail: Option<&str>,
    socket_path: Option<&str>,
) -> String {
    match (detail, socket_path) {
        (Some(detail), Some(socket_path)) => format!(" ({detail} · {socket_path})"),
        (Some(detail), None) => format!(" ({detail})"),
        (None, Some(socket_path)) => format!(" ({socket_path})"),
        (None, None) => String::new(),
    }
}

fn format_herdr_core_verbose_session_fields(session: &Value) -> String {
    let ok = session["ok"].as_bool().unwrap_or(false);
    let version = session["version"].as_str().unwrap_or("unknown");
    let live = session["live_terminals"]
        .as_u64()
        .map(|value| value.to_string());
    let finished = session["finished_terminals"]
        .as_u64()
        .map(|value| value.to_string());
    let base = format!(
        "ok={ok} version={version} live={} finished={}",
        live.as_deref().unwrap_or("unknown"),
        finished.as_deref().unwrap_or("unknown"),
    );
    if ok {
        return base;
    }
    let mut extras = Vec::new();
    if let Some(code) = session["code"].as_str() {
        extras.push(format!("code={code}"));
    }
    if let Some(detail) = session["detail"].as_str() {
        extras.push(format!("detail={detail}"));
    }
    if let Some(socket) = session["socket_path"].as_str() {
        extras.push(format!("socket={socket}"));
    }
    if extras.is_empty() {
        base
    } else {
        format!("{base} {}", extras.join(" "))
    }
}

fn format_herdr_core_doctor_failure_label(
    base_label: &str,
    code: Option<&str>,
    detail: Option<&str>,
    socket_path: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    if let Some(code) = code {
        parts.push(format!("code={code}"));
    }
    if let Some(detail) = detail {
        parts.push(format!("detail={detail}"));
    }
    if let Some(socket_path) = socket_path {
        parts.push(format!("socket={socket_path}"));
    }
    if parts.is_empty() {
        base_label.to_owned()
    } else {
        format!("{base_label} ({})", parts.join(" "))
    }
}

fn semantic_status_line(language: crate::locale::Locale) -> String {
    let semantic = crate::semantic::SemanticService::from_config().capability_json();
    let configured = semantic["chat_available"].as_bool().unwrap_or(false);
    let degraded = semantic["provider_state"].as_str() == Some("degraded");
    let has_retired = semantic["retired_routes"]
        .as_array()
        .is_some_and(|routes| !routes.is_empty());
    if !configured {
        let base = language.text(
            "Semantic: optional (not configured; run 'herdr-mcp semantic setup --help')",
            "语义对话：可选（尚未配置；可运行 'herdr-mcp semantic setup --help'）",
            "セマンティックチャット：任意（未設定；'herdr-mcp semantic setup --help' で設定可能）",
        );
        return if has_retired {
            format!(
                "{base} ({})",
                language.text(
                    "retired decision routes ignored",
                    "已忽略已退役的 decision route",
                    "廃止された decision route は無視されます"
                )
            )
        } else {
            base.to_owned()
        };
    }

    let chat_ready = language.text("chat ready", "chat 就绪", "chat 利用可能");
    if degraded {
        format!(
            "{}: {} · {chat_ready}",
            language.text("Semantic", "语义对话", "セマンティックチャット"),
            language.text("degraded", "降级", "DEGRADED")
        )
    } else {
        format!(
            "{}: {} · {chat_ready}",
            language.text("Semantic", "语义对话", "セマンティックチャット"),
            language.text("ready", "就绪", "READY")
        )
    }
}

pub fn print_doctor(
    paths: &RuntimePaths,
    config: &Config,
    language: crate::locale::Locale,
    verbose: bool,
    json_only: bool,
) -> bool {
    macro_rules! println {
        ($($arg:tt)*) => {
            if verbose {
                std::println!($($arg)*);
            }
        };
    }
    let print_check = |label: &str, pass: bool| {
        if verbose {
            std::println!("{} {label}", if pass { "PASS" } else { "FAIL" });
        }
    };
    let print_tui_check = |label: &str, pass: bool, backend: &str| {
        if verbose {
            if backend == "herdr-core" {
                std::println!("SKIP {label} (not_applicable on herdr-core)");
            } else if backend == "none" {
                std::println!("SKIP {label} (not_configured)");
            } else {
                std::println!("{} {label}", if pass { "PASS" } else { "FAIL" });
            }
        }
    };

    let report = collect(paths, config);
    let runtime_healthy = matches!(report.runtime, RuntimeHealth::Healthy(_));
    let (admission, live_single_host) = probe_runtime_health(config.runtime_port);
    let runtime_backend_json =
        crate::runtime_adapter::doctor_report_json_with_admission(config, admission.as_ref());
    let selected_backend = runtime_backend_json["selected"]
        .as_str()
        .unwrap_or("invalid");
    let tui_backend_selected = selected_backend == "tui";
    let core_backend_selected = selected_backend == "herdr-core";
    let admission_drifted = runtime_backend_json["process_admission"].as_str() == Some("drifted");
    let core_session_healthy = runtime_backend_json
        .pointer("/herdr_core_session/ok")
        .and_then(Value::as_bool)
        == Some(true);
    let methods_result = if tui_backend_selected {
        native_tools::methods("")
    } else {
        json!({"ok": true, "skipped": selected_backend})
    };
    // `native_tools::methods` can still return the local progressive-method
    // registry when live Herdr schema reflection is unavailable. Doctor must
    // prove the live schema itself rather than letting that local fallback
    // mask a broken Herdr executable lookup.
    let schema_healthy = if tui_backend_selected {
        crate::schema::list_methods("").is_ok()
    } else {
        false
    };
    let native_call_result = if tui_backend_selected {
        paths
            .herdr_socket
            .as_ref()
            .map(|socket| native_tools::call(&HerdrClient::new(socket), "ping", json!({})))
            .unwrap_or_else(|| json!({"ok": false}))
    } else {
        json!({"ok": false})
    };
    let native_call_healthy = native_call_result["ok"].as_bool() == Some(true);
    let snapshot_result = if tui_backend_selected {
        match paths.herdr_socket.as_ref() {
            Some(socket) => snapshot::fetch(&HerdrClient::new(socket)),
            None => Err("Herdr local transport is unavailable".to_owned()),
        }
    } else if selected_backend == "none" {
        Err("not_configured".to_owned())
    } else {
        Err("not_applicable on herdr-core".to_owned())
    };
    let snapshot_healthy = snapshot_result.is_ok();
    let inspect_result = if tui_backend_selected {
        paths
            .herdr_socket
            .as_ref()
            .map(|socket| native_tools::inspect(&HerdrClient::new(socket), None, None))
            .unwrap_or_else(|| json!({"ok": false}))
    } else {
        json!({"ok": false})
    };
    let inspect_healthy = inspect_result["ok"].as_bool() == Some(true);
    let cli_probe = herdr_native::probe_cli();
    let server_version = if selected_backend != "none" {
        paths
            .herdr_socket
            .as_ref()
            .and_then(|socket| HerdrClient::new(socket).ping().ok())
            .and_then(|pong| {
                pong.get("version")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
    } else {
        None
    };
    let pane_count = snapshot_result
        .as_ref()
        .ok()
        .map(|snapshot| snapshot::collection_count(&snapshot.value, "panes"))
        .unwrap_or_default();
    let native_runtime =
        herdr_native::project_runtime(&cli_probe, server_version.as_deref(), pane_count);
    let event_cache = if tui_backend_selected {
        probe_event_cache(paths)
    } else {
        EventCacheProbe {
            healthy: false,
            mode: "not_applicable",
            cursor: 0,
            digest_events: 0,
            agents: 0,
            workspaces: 0,
            snapshot_panes: 0,
            stream_events: 0,
            last_event_at: None,
            needs_reconcile: false,
            error: None,
        }
    };
    let runtime_tcc_auth =
        crate::tcc_auth::collect_managed_host_tcc_status(&paths.config_dir, config.runtime_port);
    let documents_permission =
        crate::macos_permissions::documents_permission_from_snapshot(&runtime_tcc_auth);
    let code_identity = macos_privacy::probe_code_identity();
    let authenticated_local_mcp = probe_authenticated_local_mcp(config.runtime_port);
    let standalone_browser = crate::standalone_extension::doctor_report(&paths.config_dir);
    let local_agent_skill = crate::local_agent_skill::status_summary();
    let local_agent_skill_json = crate::local_agent_skill::status_json().ok();
    let tcc_broker_upgrade =
        cfg!(target_os = "macos").then(|| crate::tcc_broker::upgrade_status(&paths.config_dir));
    let tcc_broker_pending_backup = cfg!(target_os = "macos")
        && crate::tcc_broker::has_pending_migration_backup(&paths.config_dir);
    let link_status_report = collect_doctor_link_status_report(paths);
    let major_upgrade_backup = crate::updater::inspect_major_upgrade_backup(paths);
    let repair_guide = build_doctor_repair_guide(
        &DoctorRepairInputs {
            is_macos: cfg!(target_os = "macos"),
            tcc_broker_upgrade: tcc_broker_upgrade.as_ref(),
            tcc_broker_pending_backup,
            agent_skill_status: local_agent_skill_json.as_ref(),
            link_status_report: link_status_report.as_ref(),
            major_upgrade_backup: &major_upgrade_backup,
        },
        language,
    );
    // #834: the durable continuity journal is what ChatGPT 接力 needs. UAT could
    // only see its absence by querying state.db by hand, so doctor reports the
    // last journal write here. Read-only: doctor never creates or migrates state.
    let continuity_state_dir = std::env::var_os("HERDR_MCP_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| paths.config_dir.clone());
    let continuity_journal =
        crate::state_store::probe_continuity_journal(&continuity_state_dir.join("state.db"));
    // #926: active single-writer mutation leases are invisible to operators
    // without hand-querying state.db. Same read-only rule as the continuity
    // journal probe above: doctor never creates or migrates state.
    let mutation_leases =
        probe_mutation_leases(&continuity_state_dir.join("state.db"), unix_now_ms());
    // #865: a first-Worker bootstrap that stalled mid-phase leaves only the
    // durable journal under config_dir. Report it read-only so recovery can be
    // diagnosed without re-running a mutating bootstrap.
    let bootstrap_journal = crate::worker_bootstrap::probe_bootstrap_journal(paths);
    // Read-only herdr-core / Herdr app detection (#765) and WebChat grant
    // snapshot (#772). Neither affects Result.
    let herdr_core = crate::herdr_core::probe();
    let webchat_grants = crate::webchat_grants::snapshot(paths);
    let windows_service_healthy = if cfg!(target_os = "windows") {
        service_manager::doctor_status()
            .ok()
            .and_then(|status| status.get("ok").and_then(Value::as_bool))
            == Some(true)
    } else {
        true
    };
    println!("Herdr MCP {}", language.text("doctor", "诊断", "診断"));
    println!(
        "{}: channel={} version={} source={}{}",
        language.text("runtime provenance", "运行来源", "ランタイム由来"),
        crate::runtime_meta::runtime_channel(),
        crate::runtime_meta::runtime_version(),
        crate::runtime_meta::compiled_source_commit().unwrap_or("release"),
        if crate::runtime_meta::compiled_source_dirty() {
            " dirty"
        } else {
            ""
        }
    );
    print_check(
        language.text("runtime endpoint", "运行端点", "ランタイムエンドポイント"),
        runtime_healthy,
    );
    if core_backend_selected {
        let base_label = language.text(
            "herdr-core session",
            "herdr-core 会话",
            "herdr-core セッション",
        );
        if core_session_healthy {
            print_check(base_label, true);
        } else {
            let label = format_herdr_core_doctor_failure_label(
                base_label,
                runtime_backend_json
                    .pointer("/herdr_core_session/code")
                    .and_then(Value::as_str),
                runtime_backend_json
                    .pointer("/herdr_core_session/detail")
                    .and_then(Value::as_str),
                runtime_backend_json
                    .pointer("/herdr_core_session/socket_path")
                    .and_then(Value::as_str),
            );
            print_check(&label, false);
        }
    }
    print_tui_check(
        language.text(
            "Herdr local transport",
            "Herdr 本地传输",
            "Herdr ローカル通信",
        ),
        report.herdr_transport_reachable,
        selected_backend,
    );
    print_tui_check(
        language.text("Herdr API schema", "Herdr API schema", "Herdr API schema"),
        schema_healthy,
        selected_backend,
    );
    print_tui_check(
        language.text(
            "validated Herdr RPC",
            "已验证 Herdr RPC",
            "検証済み Herdr RPC",
        ),
        native_call_healthy,
        selected_backend,
    );
    print_tui_check(
        language.text(
            "Herdr snapshot state",
            "Herdr 快照状态",
            "Herdr スナップショット状態",
        ),
        snapshot_healthy,
        selected_backend,
    );
    print_tui_check(
        language.text(
            "Herdr inspect projection",
            "Herdr inspect 投影",
            "Herdr inspect 投影",
        ),
        inspect_healthy,
        selected_backend,
    );
    print_tui_check(
        language.text(
            "Herdr event cache",
            "Herdr 事件缓存",
            "Herdr イベントキャッシュ",
        ),
        event_cache.healthy,
        selected_backend,
    );
    let macos_permissions = Ok(crate::macos_permissions::permission_report_from_snapshot(
        &paths.config_dir,
        &runtime_tcc_auth,
    ));
    println!("{}", documents_permission.doctor_line());
    if documents_permission.tcc_prompt_pending() {
        // #844: a pending macOS Documents prompt is what stalls every control
        // request. Name the state, and point at the post-update record only when
        // one actually exists: this line comes from the live probe, so citing a
        // file that is not there would be a false trail.
        let record = crate::macos_privacy::tcc_preflight_path(&paths.config_dir);
        if record.is_file() {
            println!(
                "WARN tcc_prompt_pending probe=pending — answer the macOS Documents prompt; the post-update preflight record is {}",
                record.display()
            );
        } else {
            println!(
                "WARN tcc_prompt_pending probe=pending — answer the macOS Documents prompt; control requests stay responsive once it is answered"
            );
        }
    }
    println!(
        "{}",
        crate::macos_permissions::doctor_layer_from(&macos_permissions)
    );
    println!("{}", crate::tcc_broker::doctor_line(&paths.config_dir));
    println!("{}", code_identity.doctor_line());
    println!("{}", herdr_supervisor::doctor_line());
    println!(
        "LAYER herdr-native cli={} server={} state={} machine_forwarding={} saved_machines={} handoff_blocked_reason={}",
        native_runtime["cli_version"].as_str().unwrap_or("unknown"),
        native_runtime["server_version"]
            .as_str()
            .unwrap_or("unknown"),
        native_runtime["version_state"]
            .as_str()
            .unwrap_or("unknown"),
        native_runtime["machine_forwarding"]
            .as_bool()
            .map(|value| if value { "true" } else { "false" })
            .unwrap_or("unknown"),
        native_runtime["saved_machine_count"]
            .as_u64()
            .map(|value| value.to_string())
            .as_deref()
            .unwrap_or("unknown"),
        native_runtime["handoff_blocked_reason"]
            .as_str()
            .unwrap_or("none")
    );
    println!("{}", crate::child_process::doctor_line());
    println!("{}", standalone_browser.doctor_line());
    println!("{}", standalone_browser.version_line());
    let semantic = crate::semantic::SemanticService::from_config().capability_json();
    let semantic_configured = semantic["chat_available"].as_bool().unwrap_or(false);
    let semantic_degraded = semantic["provider_state"].as_str() == Some("degraded");
    let chat_result = semantic["trace"]["chat_semantic"]["result_class"].as_str();
    let capability_state = |configured: bool, result: Option<&str>| {
        if !configured {
            "OPTIONAL"
        } else if matches!(
            result,
            Some("timeout" | "invalid_response" | "provider_error")
        ) {
            "DEGRADED"
        } else {
            "PASS"
        }
    };
    println!(
        "{}",
        language.text(
            if !semantic_configured {
                "CHECK Semantic chat: OPTIONAL · Herdr works normally without a provider · run 'herdr-mcp semantic setup --help' to configure"
            } else if semantic_degraded {
                "CHECK Semantic chat: DEGRADED · provider fallback is active · deterministic behavior is preserved"
            } else {
                "CHECK Semantic chat: READY · openai-chat advisory summaries are available · deterministic checks stay authoritative"
            },
            if !semantic_configured {
                "检查 语义对话：可选 · 未配置 Provider 不影响 Herdr 正常工作 · 可运行 'herdr-mcp semantic setup --help' 配置"
            } else if semantic_degraded {
                "检查 语义对话：降级 · Provider fallback 已启用 · 确定性行为保持不变"
            } else {
                "检查 语义对话：就绪 · openai-chat 辅助摘要可用 · 确定性检查仍保持权威"
            },
            if !semantic_configured {
                "確認 セマンティックチャット：任意 · Provider 未設定でも Herdr は通常動作 · 'herdr-mcp semantic setup --help' で設定可能"
            } else if semantic_degraded {
                "確認 セマンティックチャット：DEGRADED · Provider fallback が有効 · 決定論的動作は維持"
            } else {
                "確認 セマンティックチャット：READY · openai-chat 補助要約が利用可能 · 決定論的チェックが引き続き権威"
            }
        )
    );
    println!(
        "LAYER semantic-acceleration state={} chat={} policy={} fallback={} provider_state={} fallback_active={} chat_reason={}",
        if !semantic_configured {
            "OPTIONAL"
        } else if semantic_degraded {
            "DEGRADED"
        } else {
            "READY"
        },
        capability_state(semantic_configured, chat_result),
        semantic["policy"].as_str().unwrap_or("unknown"),
        semantic["fallback"].as_str().unwrap_or("unknown"),
        semantic["provider_state"].as_str().unwrap_or("unknown"),
        semantic_degraded,
        semantic["trace"]["chat_semantic"]["fallback_reason"]
            .as_str()
            .unwrap_or("none"),
    );
    print_check(
        language.text(
            "local agent Skill",
            "本地 Agent Skill",
            "ローカル Agent Skill",
        ),
        local_agent_skill.0,
    );
    println!("LAYER local-agent-skill {}", local_agent_skill.1);
    let admission_state = runtime_backend_json["process_admission"]
        .as_str()
        .unwrap_or("not_observed");
    let admission_scope = if admission_state == "not_observed" {
        "configured"
    } else {
        "observed"
    };
    println!(
        "LAYER runtime-backend selected={} source={} fallback=disabled scope={} admission={}",
        selected_backend,
        runtime_backend_json["source"].as_str().unwrap_or("unknown"),
        admission_scope,
        admission_state,
    );
    if tui_backend_selected && herdr_core.present {
        println!("{}", crate::herdr_core::warning_line(&herdr_core, language));
    }
    println!(
        "LAYER webchat-grants-summary {}",
        crate::webchat_grants::summary_line(&webchat_grants, language)
    );
    let device_auth =
        crate::device_auth::inspect_device_auth_observability(&paths.config_dir, config);
    println!(
        "LAYER device-auth mode={} source={} pubkey_fp={}",
        device_auth.mode,
        device_auth.source,
        device_auth
            .public_key_fingerprint
            .as_deref()
            .unwrap_or("none"),
    );
    println!("{}", continuity_journal_layer(&continuity_journal));
    println!("{}", bootstrap_journal_layer(&bootstrap_journal));
    println!("{}", mutation_leases_layer(&mutation_leases));
    println!("{}", major_upgrade_backup_layer(&major_upgrade_backup));
    println!("{}", webchat_grants.doctor_line(language));
    let orphan_candidates = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .map(|home| crate::residue::scan_orphan_candidates(&home))
        .unwrap_or_default();
    println!(
        "{}",
        crate::residue::orphan_candidates_doctor_line(&orphan_candidates)
    );
    for warn_line in crate::residue::orphan_candidates_warning_lines(&orphan_candidates) {
        println!("{warn_line}");
    }
    let remote = print_layer_ownership(paths, config, &report, verbose);
    println!(
        "LAYER authenticated-local-mcp {}",
        authenticated_local_mcp.detail
    );
    println!("LAYER authenticated-remote-mcp not_probed reason=no-connector-oauth-credential");
    let permissions_healthy = documents_permission.doctor_pass()
        && macos_permissions
            .as_ref()
            .map(crate::macos_permissions::report_doctor_pass)
            .unwrap_or(true);
    let tui_layers_healthy = report.herdr_transport_reachable
        && schema_healthy
        && native_call_healthy
        && snapshot_healthy
        && inspect_healthy
        && event_cache.healthy;
    let service_health = compute_doctor_service_health(
        selected_backend,
        windows_service_healthy,
        runtime_healthy,
        admission_drifted,
        tui_layers_healthy,
        core_session_healthy,
        permissions_healthy,
    );
    let readiness = overall_readiness(service_health, authenticated_local_mcp.state, &remote);
    println!(
        "READINESS service_health={} authenticated_local_mcp={} authenticated_remote_mcp=not_probed overall={}",
        if service_health { "pass" } else { "fail" },
        authenticated_local_mcp.state.as_str(),
        readiness.as_str()
    );
    for line in format_repair_guide_verbose_lines(&repair_guide) {
        println!("{line}");
    }
    let service_status = service_manager::doctor_status().ok();
    // A legacy `herdr-mcp.exe` / `hm.exe` that shadows the managed `.cmd` shim
    // is invisible in every other layer: the old binary answers while the
    // service is healthy. Compute the read-only diagnosis here, once, instead
    // of inside `doctor_status()` (a dozen callers would re-scan PATH and
    // re-hash the runtime binary on each).
    let user_cli_diagnosis = {
        #[cfg(target_os = "windows")]
        {
            service_manager::user_cli_diagnosis()
        }
        #[cfg(not(target_os = "windows"))]
        {
            None::<crate::user_cli::UserCliDiagnosis>
        }
    };
    if let Some(diagnosis) = user_cli_diagnosis.as_ref() {
        for warning in &diagnosis.warnings {
            println!("{}", warning.doctor_line());
        }
    }

    let single_host = crate::single_host::collect_doctor_inventory(
        paths,
        config,
        runtime_healthy,
        service_status.as_ref(),
        link_status_report.as_ref(),
        &macos_permissions,
        &documents_permission,
        &runtime_tcc_auth,
        live_single_host.as_ref(),
    );
    let doctor_json = json!({
        "service_health": if service_health { "pass" } else { "fail" },
        "authenticated_local_mcp": authenticated_local_mcp.state.as_str(),
        "authenticated_remote_mcp": "not_probed",
        "edge_reachable": remote.edge_state.as_str(),
        "oauth_metadata": remote.oauth_state.as_str(),
        "mcp_surface": remote.mcp_surface_state.as_str(),
        "standalone_extension": standalone_browser.as_json(),
        "runtime_backend": runtime_backend_json,
        "herdr_native": native_runtime,
        "herdr_core": crate::herdr_core::probe_json(&herdr_core),
        "warnings": if tui_backend_selected {
            crate::herdr_core::warnings_json(&herdr_core)
        } else {
            json!([])
        },
        "webchat_grants": webchat_grants.as_json(),
        "device_auth": device_auth.as_json(),
        "continuity_journal": continuity_journal_json(&continuity_journal),
        "bootstrap_journal": bootstrap_journal_json(&bootstrap_journal),
        "mutation_leases": mutation_leases_json(&mutation_leases),
        "major_upgrade_backup": major_upgrade_backup_json(&major_upgrade_backup),
        "repair_guide": repair_guide_json(&repair_guide),
        "orphan_candidates": crate::residue::orphan_candidates_json(&orphan_candidates),
        "tcc_authorization": runtime_tcc_auth.as_health_json(),
        "single_host": single_host,
        "overall": readiness.as_str(),
    });
    #[cfg(target_os = "linux")]
    let doctor_json = {
        let mut report = doctor_json;
        report["linux_service"] = service_status
            .unwrap_or_else(|| json!({"ok": false, "reason": "linux_service_owner_unverified"}));
        report
    };
    #[cfg(target_os = "windows")]
    let doctor_json = {
        let mut report = doctor_json;
        if let Some(diagnosis) = user_cli_diagnosis.as_ref() {
            report["user_cli"] = diagnosis.json();
        }
        report
    };
    println!("DOCTOR_JSON {doctor_json}");
    println!("INFO config {}", paths.config_file.display());
    println!("INFO state {}", paths.config_dir.display());
    println!("INFO dev-state {}", paths.dev_state_dir.display());
    if let Some(socket) = &paths.herdr_socket {
        println!("INFO herdr-socket {}", socket.display());
    }
    println!("INFO update-channel {}", config.update_channel.as_str());
    if let Some(count) = methods_result["count"].as_u64() {
        println!("INFO herdr-methods {count}");
    }
    if let Ok(snapshot_result) = &snapshot_result {
        println!("INFO snapshot-source {}", snapshot_result.source.as_str());
        println!(
            "INFO snapshot-counts workspaces={} panes={} agents={}",
            snapshot::collection_count(&snapshot_result.value, "workspaces"),
            snapshot::collection_count(&snapshot_result.value, "panes"),
            snapshot::collection_count(&snapshot_result.value, "agents")
        );
    }
    println!(
        "INFO event-cache cursor={} events={} agents={} workspaces={} panes={} stream-events={} reconcile={} mode={}",
        event_cache.cursor,
        event_cache.digest_events,
        event_cache.agents,
        event_cache.workspaces,
        event_cache.snapshot_panes,
        event_cache.stream_events,
        event_cache.needs_reconcile,
        event_cache.mode
    );
    if let Some(last_event_at) = &event_cache.last_event_at {
        println!("INFO event-cache-last-event {last_event_at}");
    }
    if let Some(error) = &event_cache.error {
        println!("WARN event-cache {error}");
    }

    if json_only {
        std::println!("{doctor_json}");
    } else if !verbose {
        let remote_summary = if remote.edge_state == DiagnosticState::Fail
            || remote.oauth_state == DiagnosticState::Fail
            || remote.mcp_surface_state == DiagnosticState::Fail
        {
            DiagnosticState::Fail
        } else if remote.edge_state == DiagnosticState::Pass
            && remote.oauth_state == DiagnosticState::Pass
            && remote.mcp_surface_state == DiagnosticState::Pass
        {
            DiagnosticState::Pass
        } else {
            DiagnosticState::NotProbed
        };
        let edge_host = resolve_edge_config(config)
            .map(|edge| edge.host)
            .unwrap_or_else(|| {
                language
                    .text("not configured", "未配置", "未設定")
                    .to_owned()
            });
        let local_failures = local_failure_items(
            selected_backend,
            windows_service_healthy,
            runtime_healthy,
            admission_drifted,
            core_session_healthy,
            report.herdr_transport_reachable,
            schema_healthy,
            native_call_healthy,
            snapshot_healthy,
            inspect_healthy,
            event_cache.healthy,
            permissions_healthy,
        );
        let overall_fail = !service_health || readiness == OverallReadiness::Fail;
        let mut top_reasons: Vec<&str> = local_failures.clone();
        if authenticated_local_mcp.state == DiagnosticState::Fail {
            top_reasons.push("local_mcp");
        }
        if remote_summary == DiagnosticState::Fail {
            top_reasons.push("edge");
        }
        if overall_fail {
            let reason_str = if top_reasons.is_empty() {
                "checked_layer_failed".to_owned()
            } else {
                top_reasons.join(", ")
            };
            std::println!(
                "Herdr MCP {} — FAIL ({reason_str})",
                language.text("doctor", "诊断", "診断")
            );
        } else {
            std::println!(
                "Herdr MCP {} — PASS",
                language.text("doctor", "诊断", "診断")
            );
        }
        if service_health {
            std::println!(
                "{}: PASS · {}",
                language.text("Local", "本机", "ローカル"),
                language.text(
                    "runtime, Herdr and local control checks",
                    "运行时、Herdr 与本地控制检查",
                    "runtime、Herdr、ローカル制御チェック"
                )
            );
        } else {
            let detail = if local_failures.is_empty() {
                "health_check_failed".to_owned()
            } else {
                local_failures.join(", ")
            };
            std::println!(
                "{}: FAIL ({detail})",
                language.text("Local", "本机", "ローカル")
            );
        }
        std::println!(
            "{}: {}",
            language.text("Local MCP", "本地 MCP", "ローカル MCP"),
            diagnostic_label(authenticated_local_mcp.state)
        );
        std::println!("Edge: {} · {edge_host}", diagnostic_label(remote_summary));
        std::println!("{}", webchat_grants.one_line_summary(language));
        std::println!(
            "{}",
            format_device_auth_status_line(&device_auth, false, language)
        );
        std::println!(
            "{}: SKIP ({})",
            language.text("Remote MCP auth", "远程 MCP 认证", "リモート MCP 認証"),
            language.text(
                "no Connector OAuth credential",
                "无 Connector OAuth 凭据",
                "Connector OAuth 資格情報なし"
            )
        );

        let has_tcc_repair = repair_guide.iter().any(|item| item.id == "tcc_broker");
        let has_skill_repair = repair_guide.iter().any(|item| item.id == "agent_skill");
        let mut attention = Vec::new();
        if authenticated_local_mcp.state == DiagnosticState::Fail {
            attention.push(
                language
                    .text(
                        "Authenticated local MCP check failed",
                        "本地 MCP 认证检查失败",
                        "ローカル MCP 認証チェックに失敗しました",
                    )
                    .to_owned(),
            );
        }
        if remote_summary == DiagnosticState::Fail {
            attention.push(
                language
                    .text(
                        "Edge or public MCP endpoint check failed",
                        "Edge 或公开 MCP 端点检查失败",
                        "Edge または公開 MCP endpoint のチェックに失敗しました",
                    )
                    .to_owned(),
            );
        }
        if !has_tcc_repair && let Some(tcc) = tcc_broker_upgrade.as_ref() {
            if tcc.metadata_invalid.is_some() {
                attention.push(
                    language
                        .text(
                            "TCC broker metadata needs repair",
                            "TCC broker 元数据需要修复",
                            "TCC broker metadata の修復が必要です",
                        )
                        .to_owned(),
                );
            } else if tcc.update_available {
                attention.push(
                    language
                        .text(
                            "TCC broker update available",
                            "TCC broker 有可用更新",
                            "TCC broker の更新があります",
                        )
                        .to_owned(),
                );
            }
        }
        if doctor_json
            .pointer("/standalone_extension/state")
            .and_then(Value::as_str)
            == Some("drift")
        {
            attention.push(
                language
                    .text(
                        "standalone extension load path has drifted",
                        "standalone 扩展加载路径已漂移",
                        "standalone 拡張の読み込みパスがずれています",
                    )
                    .to_owned(),
            );
        }
        match doctor_json
            .pointer("/standalone_extension/version/state")
            .and_then(Value::as_str)
        {
            Some("reload_pending") => attention.push(
                language
                    .text(
                        "the browser extension was staged for this release but the browser still runs the old build · click Reload on chrome://extensions",
                        "浏览器扩展已为本版本就位，但浏览器仍在运行旧版本 · 请在 chrome://extensions 点击 Reload",
                        "ブラウザ拡張はこのリリース用に配置済みですが、ブラウザは旧ビルドのままです · chrome://extensions で Reload をクリックしてください",
                    )
                    .to_owned(),
            ),
            Some("extension_stale") => attention.push(
                language
                    .text(
                        "the staged browser extension does not match this runtime release · run herdr-mcp extension standalone install",
                        "已就位的浏览器扩展与当前运行时版本不一致 · 请运行 herdr-mcp extension standalone install",
                        "配置済みのブラウザ拡張がこのランタイムリリースと一致しません · herdr-mcp extension standalone install を実行してください",
                    )
                    .to_owned(),
            ),
            _ => {}
        }
        if !has_skill_repair && !local_agent_skill.0 {
            attention.push(format!(
                "{}: {}",
                language.text(
                    "Local Agent Skill needs attention",
                    "本地 Agent Skill 需要处理",
                    "ローカル Agent Skill の確認が必要です",
                ),
                local_agent_skill.1
            ));
        }
        if admission_drifted {
            attention.push(
                language
                    .text(
                        "running process admitted a different runtime backend/socket than current config — run `herdr-mcp service restart` to apply changes",
                        "运行中进程已准入的运行时后端/socket 与当前配置不一致 — 请运行 `herdr-mcp service restart` 使配置生效",
                        "実行中プロセスが承認したランタイムバックエンド/socket が現在の設定と一致しません — `herdr-mcp service restart` を実行してください",
                    )
                    .to_owned(),
            );
        }
        if tui_backend_selected && herdr_core.present {
            attention.push(
                language
                    .text(
                        "herdr-core / Herdr app detected; active backend is Herdr TUI (https://herdr.dev/tui/docs/) — agents started in the app are not visible to herdr-mcp (switch explicitly via runtime.backend or HERDR_MCP_RUNTIME_BACKEND, no silent fallback)",
                        "检测到 herdr-core / Herdr app；当前后端为 Herdr TUI（https://herdr.dev/tui/docs/）— 在 app 中启动的 Agent 对 herdr-mcp 不可见（如需切换请显式配置 runtime.backend 或 HERDR_MCP_RUNTIME_BACKEND，零静默回退）",
                        "herdr-core / Herdr app を検出。現在のバックエンドは Herdr TUI（https://herdr.dev/tui/docs/）— app で起動した Agent は herdr-mcp から見えません（切り替える場合は runtime.backend または HERDR_MCP_RUNTIME_BACKEND を明示設定してください）",
                    )
                    .to_owned(),
            );
        }
        attention.extend(crate::residue::orphan_candidates_attention_lines(
            &orphan_candidates,
            language,
        ));
        if let Some(diagnosis) = user_cli_diagnosis.as_ref() {
            for warning in &diagnosis.warnings {
                attention.push(format!(
                    "{}: {} - {}",
                    language.text("Legacy CLI shadow", "旧 CLI 遮蔽", "レガシー CLI の隠蔽"),
                    warning.detail,
                    user_cli_shadow_attention_hint(warning, language),
                ));
            }
            if !diagnosis.pending_moves.is_empty() {
                attention.push(
                    language
                        .text(
                            "a verified legacy herdr-mcp.exe is awaiting rename; run `{cmd}` to finish the repair",
                            "已验证的旧 herdr-mcp.exe 正在等待改名；运行 `{cmd}` 完成修复",
                            "検証済みの旧 herdr-mcp.exe が改名待ちです。修復を完了するには `{cmd}` を実行してください",
                        )
                        .replace(
                            "{cmd}",
                            &format!(
                                "& {} service install",
                                crate::user_cli::ps_literal(&diagnosis.path.to_string_lossy())
                            ),
                        ),
                );
            }
        }
        if !attention.is_empty() {
            std::println!();
            std::println!("{}:", language.text("Attention", "需要处理", "要確認"));
            for item in attention {
                std::println!("  - {item}");
            }
        }
        if !repair_guide.is_empty() {
            std::println!();
            for line in format_repair_guide_concise_lines(&repair_guide, language) {
                std::println!("{line}");
            }
        }
        std::println!();
        std::println!(
            "{}: herdr-mcp doctor --verbose | --json",
            language.text("Details", "详细信息", "詳細")
        );
    }

    service_health && readiness != OverallReadiness::Fail
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DoctorRepairItem {
    id: &'static str,
    status: &'static str,
    summary: String,
    command: String,
    consequence: Option<String>,
}

struct DoctorRepairInputs<'a> {
    is_macos: bool,
    tcc_broker_upgrade: Option<&'a crate::tcc_broker::BrokerUpgradeStatus>,
    tcc_broker_pending_backup: bool,
    agent_skill_status: Option<&'a Value>,
    link_status_report: Option<&'a Value>,
    major_upgrade_backup: &'a crate::updater::MajorUpgradeBackupState,
}

fn collect_doctor_link_status_report(paths: &RuntimePaths) -> Option<Value> {
    #[cfg(target_os = "linux")]
    {
        let _ = paths;
        crate::linux_service_manager::link_status_report().ok()
    }
    #[cfg(target_os = "macos")]
    {
        let home = home_dir().unwrap_or_else(|| PathBuf::from("."));
        Some(crate::link::ownership::collect_status_report(
            &home,
            &paths.config_dir,
        ))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = paths;
        None
    }
}

fn major_upgrade_backup_layer(state: &crate::updater::MajorUpgradeBackupState) -> String {
    match state {
        crate::updater::MajorUpgradeBackupState::Absent => {
            "LAYER major-upgrade-backup state=absent".to_owned()
        }
        crate::updater::MajorUpgradeBackupState::Stale {
            source_state_schema,
            target_state_schema,
            live_state_schema,
        } => format!(
            "LAYER major-upgrade-backup state=stale source_schema={} target_schema={} live_schema={}",
            source_state_schema
                .map(|value| value.to_string())
                .unwrap_or_else(|| "none".to_owned()),
            target_state_schema
                .map(|value| value.to_string())
                .unwrap_or_else(|| "none".to_owned()),
            live_state_schema
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unknown".to_owned()),
        ),
        crate::updater::MajorUpgradeBackupState::ActiveRollbackPoint {
            source_state_schema,
            target_state_schema,
            live_state_schema,
        } => format!(
            "LAYER major-upgrade-backup state=active_rollback_point source_schema={source_state_schema} target_schema={target_state_schema} live_schema={live_state_schema}"
        ),
        crate::updater::MajorUpgradeBackupState::Unverifiable { reason } => format!(
            "LAYER major-upgrade-backup state=unverifiable reason={}",
            compact_detail(reason)
        ),
    }
}

fn major_upgrade_backup_json(state: &crate::updater::MajorUpgradeBackupState) -> Value {
    match state {
        crate::updater::MajorUpgradeBackupState::Absent => json!({
            "state": "absent",
        }),
        crate::updater::MajorUpgradeBackupState::Stale {
            source_state_schema,
            target_state_schema,
            live_state_schema,
        } => json!({
            "state": "stale",
            "source_state_schema": source_state_schema,
            "target_state_schema": target_state_schema,
            "live_state_schema": live_state_schema,
        }),
        crate::updater::MajorUpgradeBackupState::ActiveRollbackPoint {
            source_state_schema,
            target_state_schema,
            live_state_schema,
        } => json!({
            "state": "active_rollback_point",
            "source_state_schema": source_state_schema,
            "target_state_schema": target_state_schema,
            "live_state_schema": live_state_schema,
        }),
        crate::updater::MajorUpgradeBackupState::Unverifiable { reason } => json!({
            "state": "unverifiable",
            "reason": compact_detail(reason),
        }),
    }
}

/// Aggregate per-item executable repair commands for the covered maintenance
/// conditions (TCC broker, agent-skill links, Link generation drift, and
/// stale/active major-upgrade backups). Read-only: doctor never executes any
/// command and never proposes a blind `--all` batch action.
fn build_doctor_repair_guide(
    inputs: &DoctorRepairInputs<'_>,
    language: crate::locale::Locale,
) -> Vec<DoctorRepairItem> {
    let mut items = Vec::new();

    if inputs.is_macos {
        if inputs.tcc_broker_pending_backup {
            items.push(DoctorRepairItem {
                id: "tcc_broker",
                status: "pending_migration_backup",
                summary: language
                    .text(
                        "TCC broker has a pending migration backup that must be verified first",
                        "TCC broker 存在待确认的迁移备份，需先验证再继续升级",
                        "TCC broker に未完了の移行バックアップがあります。先に検証してください",
                    )
                    .to_owned(),
                command: "herdr-mcp permissions verify".to_owned(),
                consequence: Some(
                    language
                        .text(
                            "Finalizes the previous broker migration; if a broker update is still available afterwards, run `herdr-mcp permissions setup --upgrade-broker` next.",
                            "完成上一次 broker 迁移清理；若之后仍有可用更新，再执行 `herdr-mcp permissions setup --upgrade-broker`。",
                            "前回の broker 移行を確定します。更新が残る場合は続けて `herdr-mcp permissions setup --upgrade-broker` を実行してください。",
                        )
                        .to_owned(),
                ),
            });
        } else if let Some(tcc) = inputs.tcc_broker_upgrade {
            if tcc.metadata_invalid.is_some() {
                items.push(DoctorRepairItem {
                    id: "tcc_broker",
                    status: "metadata_invalid",
                    summary: language
                        .text(
                            "TCC broker metadata is invalid and needs inspection before changing the broker identity",
                            "TCC broker 元数据无效，修改 broker 身份前需先检查状态",
                            "TCC broker の metadata が不正です。変更前に状態を確認してください",
                        )
                        .to_owned(),
                    command: "herdr-mcp tcc-broker status".to_owned(),
                    consequence: Some(
                        language
                            .text(
                                "Read-only inspection. If replacing the broken broker identity is intended, run `herdr-mcp tcc-broker uninstall` and then `herdr-mcp permissions grant` (requires macOS TCC reauthorization).",
                                "只读检查；若确认需要重置损坏的 broker 身份，请依次运行 `herdr-mcp tcc-broker uninstall` 与 `herdr-mcp permissions grant`（需要重新授予 macOS TCC 权限）。",
                                "読み取り専用の確認です。破損した broker ID を置き換える場合は `herdr-mcp tcc-broker uninstall` の後に `herdr-mcp permissions grant` を実行してください（macOS TCC の再許可が必要）。",
                            )
                            .to_owned(),
                    ),
                });
            } else if tcc.installed_identity.is_none() && tcc.installed_revision.is_none() {
                items.push(DoctorRepairItem {
                    id: "tcc_broker",
                    status: "not_installed",
                    summary: language
                        .text(
                            "macOS TCC broker is not installed",
                            "macOS TCC broker 尚未安装",
                            "macOS TCC broker が未インストールです",
                        )
                        .to_owned(),
                    command: "herdr-mcp tcc-broker install".to_owned(),
                    consequence: Some(
                        language
                            .text(
                                "Installs the stable TCC broker binary; if protected-folder access is needed, follow with `herdr-mcp permissions grant`.",
                                "安装稳定的 TCC broker 二进制；如需受保护目录访问权限，请继续运行 `herdr-mcp permissions grant`。",
                                "安定した TCC broker をインストールします。保護フォルダへのアクセスが必要な場合は続けて `herdr-mcp permissions grant` を実行してください。",
                            )
                            .to_owned(),
                    ),
                });
            } else if tcc.update_available {
                let consequence = if tcc.update_requires_reauthorization {
                    Some(
                        language
                            .text(
                                "Replaces the broker identity and requires macOS TCC reauthorization followed by `herdr-mcp permissions verify`.",
                                "将替换 broker 代码身份，需要重新完成 macOS TCC 授权并运行 `herdr-mcp permissions verify`。",
                                "broker のコード ID を更新するため、macOS TCC の再許可と `herdr-mcp permissions verify` が必要です。",
                            )
                            .to_owned(),
                    )
                } else {
                    None
                };
                items.push(DoctorRepairItem {
                    id: "tcc_broker",
                    status: "update_available",
                    summary: language
                        .text(
                            "TCC broker revision is behind this runtime",
                            "TCC broker 版本落后于当前运行时",
                            "TCC broker のリビジョンが現在のランタイムより古いです",
                        )
                        .to_owned(),
                    command: "herdr-mcp permissions setup --upgrade-broker".to_owned(),
                    consequence,
                });
            }
        }
    }

    if let Some(skill) = inputs.agent_skill_status {
        let current = skill.get("current").and_then(Value::as_bool) == Some(true);
        let state = skill
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let symlinks = skill
            .get("symlinks")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let drifted_links = symlinks
            .iter()
            .filter(|entry| {
                !matches!(
                    entry.get("state").and_then(Value::as_str),
                    Some("linked" | "covered_by_dir_link")
                )
            })
            .count();
        if drifted_links > 0 {
            let status = if !current {
                "skill_and_links_drifted"
            } else {
                "links_drifted"
            };
            items.push(DoctorRepairItem {
                id: "agent_skill",
                status,
                summary: match language {
                    crate::locale::Locale::ZhCn => {
                        format!("本地 Agent Skill 存在 {drifted_links} 条缺失或漂移软链")
                    }
                    crate::locale::Locale::Ja => {
                        format!(
                            "ローカル Agent Skill に {drifted_links} 件の欠落またはドリフトしたリンクがあります"
                        )
                    }
                    crate::locale::Locale::En => {
                        format!("{drifted_links} local agent-skill link(s) are missing or drifted")
                    }
                },
                command: "herdr-mcp agent-skill sync".to_owned(),
                consequence: None,
            });
        } else if !current {
            if state == "runtime_unavailable" {
                items.push(DoctorRepairItem {
                    id: "agent_skill",
                    status: "runtime_unavailable",
                    summary: language
                        .text(
                            "Local agent Skill could not be verified because the runtime is unavailable",
                            "运行时不可达，无法核对本地 Agent Skill 来源身份",
                            "ランタイムに接続できないためローカル Agent Skill を検証できません",
                        )
                        .to_owned(),
                    command: "herdr-mcp agent-skill status".to_owned(),
                    consequence: Some(
                        language
                            .text(
                                "Recheck once the runtime is healthy, then run `herdr-mcp agent-skill sync` if drift remains.",
                                "待运行时恢复后复查；如仍存在漂移，再执行 `herdr-mcp agent-skill sync`。",
                                "ランタイム復旧後に再確認し、ドリフトが残る場合は `herdr-mcp agent-skill sync` を実行してください。",
                            )
                            .to_owned(),
                    ),
                });
            } else {
                items.push(DoctorRepairItem {
                    id: "agent_skill",
                    status: "drift",
                    summary: match language {
                        crate::locale::Locale::ZhCn => {
                            format!("本地 Agent Skill 状态为 {state}，需要与当前运行时同步")
                        }
                        crate::locale::Locale::Ja => {
                            format!(
                                "ローカル Agent Skill の状態が {state} のためランタイムと同期が必要です"
                            )
                        }
                        crate::locale::Locale::En => {
                            format!("Local agent Skill state is {state} and needs synchronization")
                        }
                    },
                    command: "herdr-mcp agent-skill sync".to_owned(),
                    consequence: None,
                });
            }
        }
    }

    if let Some(link_report) = inputs.link_status_report {
        let owner = link_report
            .get("production_owner")
            .and_then(Value::as_str)
            .unwrap_or("absent");
        if owner != "absent"
            && let Some(alignment) = link_report.get("production_runtime_alignment")
        {
            let loaded_stale = alignment
                .get("loaded_environment_stale")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let current_gen = alignment.get("current_generation").and_then(Value::as_str);
            let desired_matches = alignment
                .get("desired_matches_current")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let active_matches = alignment
                .get("runtime_control_active_matches_current")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let drifted =
                loaded_stale || (current_gen.is_some() && (!desired_matches || !active_matches));
            if drifted {
                let status = if loaded_stale {
                    "loaded_environment_stale"
                } else {
                    "generation_drift"
                };
                let command = if inputs.is_macos {
                    "herdr-mcp reinstall"
                } else {
                    "herdr-mcp link install"
                };
                items.push(DoctorRepairItem {
                    id: "link_generation",
                    status,
                    summary: language
                        .text(
                            "Production Link generation has drifted from runtime/current",
                            "生产 Link 运行代次与 runtime/current 不一致",
                            "本番 Link の世代が runtime/current と一致していません",
                        )
                        .to_owned(),
                    command: command.to_owned(),
                    consequence: Some(
                        language
                            .text(
                                "Run from an independent terminal (not inside a managed `herdr_exec` session); reconciles and reloads production Link onto `runtime/current`.",
                                "请在独立终端执行（不要在受管 `herdr_exec` 会话内运行）；该命令会将生产 Link 重新对齐并重载到 `runtime/current`。",
                                "独立したターミナルから実行してください（管理下の `herdr_exec` 内では不可）。本番 Link を `runtime/current` に再同期して再読み込みします。",
                            )
                            .to_owned(),
                    ),
                });
            }
        }
    }

    match inputs.major_upgrade_backup {
        crate::updater::MajorUpgradeBackupState::Absent => {}
        crate::updater::MajorUpgradeBackupState::Stale { .. } => {
            items.push(DoctorRepairItem {
                id: "major_upgrade_backup",
                status: "stale",
                summary: language
                    .text(
                        "Obsolete `backups/major-upgrade-v1` material will block future major/schema upgrades",
                        "过期的大版本备份 `backups/major-upgrade-v1` 会阻塞后续跨代/schema 升级",
                        "古いメジャーアップグレードバックアップ `backups/major-upgrade-v1` が今後のアップグレードを阻害します",
                    )
                    .to_owned(),
                command: "herdr-mcp update cleanup-major-backup".to_owned(),
                consequence: Some(
                    language
                        .text(
                            "Archives obsolete backup by rename (no deletion). Note: if a backup still represents an active rollback point, `--confirm` is required and relinquishes automatic `herdr-mcp update major-rollback`.",
                            "仅以重命名方式归档过期备份（不静默删除）；注意：若遇到仍有效的回滚点，需加 `--confirm`，且 `--confirm` 会放弃 `herdr-mcp update major-rollback` 自动回滚能力。",
                            "古いバックアップを削除せずリネームしてアーカイブします。なお有効なロールバック点の場合は `--confirm` が必要となり、`herdr-mcp update major-rollback` による自動ロールバックを放棄します。",
                        )
                        .to_owned(),
                ),
            });
        }
        crate::updater::MajorUpgradeBackupState::ActiveRollbackPoint {
            source_state_schema,
            target_state_schema,
            ..
        } => {
            items.push(DoctorRepairItem {
                id: "major_upgrade_backup",
                status: "active_rollback_point",
                summary: match language {
                    crate::locale::Locale::ZhCn => format!(
                        "`backups/major-upgrade-v1` 保存着仍有效的回滚点（schema {source_state_schema} → {target_state_schema}），会阻塞下一次跨 schema 升级"
                    ),
                    crate::locale::Locale::Ja => format!(
                        "`backups/major-upgrade-v1` には有効なロールバック点（schema {source_state_schema} → {target_state_schema}）が保持されており、次のスキーマ移行をブロックします"
                    ),
                    crate::locale::Locale::En => format!(
                        "`backups/major-upgrade-v1` holds an active rollback point (schema {source_state_schema} -> {target_state_schema}) and will block the next schema migration"
                    ),
                },
                command: "herdr-mcp update cleanup-major-backup --confirm".to_owned(),
                consequence: Some(
                    language
                        .text(
                            "Passing `--confirm` archives the backup and gives up automatic rollback (`herdr-mcp update major-rollback` will no longer restore pre-upgrade state). Run `herdr-mcp update major-rollback` instead if you still want to roll back.",
                            "传入 `--confirm` 会归档该备份并放弃自动回滚（之后将无法通过 `herdr-mcp update major-rollback` 恢复升级前状态）。如仍需回滚，请改运行 `herdr-mcp update major-rollback`。",
                            "`--confirm` を付けるとバックアップをアーカイブし、自動ロールバック（`herdr-mcp update major-rollback`）を放棄します。ロールバックしたい場合は代わりに `herdr-mcp update major-rollback` を実行してください。",
                        )
                        .to_owned(),
                ),
            });
        }
        crate::updater::MajorUpgradeBackupState::Unverifiable { reason } => {
            items.push(DoctorRepairItem {
                id: "major_upgrade_backup",
                status: "unverifiable",
                summary: match language {
                    crate::locale::Locale::ZhCn => format!(
                        "`backups/major-upgrade-v1` 存在但无法校验回滚资格（{}）",
                        compact_detail(reason)
                    ),
                    crate::locale::Locale::Ja => format!(
                        "`backups/major-upgrade-v1` は存在しますがロールバック可否を検証できません（{}）",
                        compact_detail(reason)
                    ),
                    crate::locale::Locale::En => format!(
                        "`backups/major-upgrade-v1` is present but rollback eligibility could not be verified ({})",
                        compact_detail(reason)
                    ),
                },
                command: "herdr-mcp update status".to_owned(),
                consequence: Some(
                    language
                        .text(
                            "Inspect `backups/major-upgrade-v1` before running `herdr-mcp update major-rollback` or `herdr-mcp update cleanup-major-backup` (`--confirm` relinquishes automatic rollback).",
                            "在运行 `herdr-mcp update major-rollback` 或 `herdr-mcp update cleanup-major-backup` 前请先人工检查 `backups/major-upgrade-v1`（`--confirm` 会放弃自动回滚）。",
                            "`herdr-mcp update major-rollback` または `herdr-mcp update cleanup-major-backup` を実行する前に `backups/major-upgrade-v1` を確認してください（`--confirm` は自動ロールバックを放棄します）。",
                        )
                        .to_owned(),
                ),
            });
        }
    }

    items
}

fn repair_guide_json(items: &[DoctorRepairItem]) -> Value {
    Value::Array(
        items
            .iter()
            .map(|item| {
                json!({
                    "id": item.id,
                    "status": item.status,
                    "summary": item.summary,
                    "command": item.command,
                    "consequence": item.consequence,
                })
            })
            .collect(),
    )
}

fn format_repair_guide_verbose_lines(items: &[DoctorRepairItem]) -> Vec<String> {
    let mut lines = Vec::new();
    for item in items {
        lines.push(format!(
            "REPAIR {} state={} command={}",
            item.id, item.status, item.command
        ));
        if let Some(consequence) = item.consequence.as_deref() {
            lines.push(format!(
                "REPAIR_NOTE {} {} ({})",
                item.id, item.summary, consequence
            ));
        } else {
            lines.push(format!("REPAIR_NOTE {} {}", item.id, item.summary));
        }
    }
    lines
}

fn format_repair_guide_concise_lines(
    items: &[DoctorRepairItem],
    language: crate::locale::Locale,
) -> Vec<String> {
    if items.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "{}:",
        language.text(
            "Repair commands (run one at a time)",
            "逐条可执行修复命令（不自动执行）",
            "修復コマンド（1件ずつ実行）",
        )
    )];
    for item in items {
        lines.push(format!("  - [{}] {}", item.id, item.summary));
        lines.push(format!("      {}", item.command));
        if let Some(consequence) = item.consequence.as_deref() {
            lines.push(format!("      ! {consequence}"));
        }
    }
    lines
}

/// Product-layer ownership map. Local probes always run. When Edge is
/// configured locally, doctor also runs bounded credential-free HTTPS probes.
fn print_layer_ownership(
    paths: &RuntimePaths,
    config: &Config,
    report: &StatusReport,
    verbose: bool,
) -> RemoteProbeReport {
    if verbose {
        println!("LAYER herdr {}", format_herdr_layer(paths, report));
        println!(
            "LAYER local-runtime {}",
            format_local_runtime_layer(paths, config, report.runtime)
        );
        println!("LAYER service {}", format_service_layer());
        println!("LAYER local-ipc {}", format_local_ipc_layer(paths));
        println!("LAYER native-messaging {}", format_native_messaging_layer());
        println!("LAYER link {}", format_link_layer(paths));
        println!(
            "LAYER link-transport {}",
            format_link_transport_layer(paths, config)
        );
        println!(
            "LAYER relay-pool {}",
            crate::link::relay_manifest::status_line(paths, unix_now_seconds())
        );
    }
    let edge = resolve_edge_config(config);
    if verbose {
        println!("LAYER edge {}", format_edge_configured_layer(&edge, config));
    }
    let remote = edge
        .as_ref()
        .map(probe_edge_remote)
        .unwrap_or(RemoteProbeReport::absent());
    if verbose {
        println!("LAYER edge-reachable {}", remote.edge_reachable);
        println!("LAYER oauth-metadata {}", remote.oauth_metadata);
        println!("LAYER mcp-endpoint {}", remote.mcp_endpoint);
        println!("LAYER update-state {}", format_update_state_layer(paths));
        println!("{}", crate::residue::doctor_line());
    }
    remote
}

fn unix_now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

fn unix_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// #834: one doctor line for the durable continuity journal.
///
/// Only a live probe can show a stalled journal (the observed UAT symptom was
/// "no continuity write for weeks"), so the last write time is always reported
/// instead of being folded into a pass/fail check. A missing or unreadable state
/// database stays a non-fatal `unknown`/`none`: doctor must not rewrite state.
fn continuity_journal_layer(
    probe: &Result<Option<crate::state_store::ContinuityJournalProbe>, String>,
) -> String {
    match probe {
        Ok(Some(probe)) => format!(
            "LAYER continuity-journal last_write={} last_bind={} turns={} chains={}",
            continuity_journal_timestamp(probe.last_turn_at),
            continuity_journal_timestamp(probe.last_binding_at),
            probe.turn_count,
            probe.chain_count,
        ),
        Ok(None) => {
            "LAYER continuity-journal last_write=none turns=0 chains=0 reason=state_database_missing"
                .to_owned()
        }
        // The underlying error can name a filesystem path, so the layer reports
        // the condition and `DOCTOR_JSON` carries no free-form detail.
        Err(_) => {
            "LAYER continuity-journal last_write=unknown reason=state_database_unreadable"
                .to_owned()
        }
    }
}

fn continuity_journal_json(
    probe: &Result<Option<crate::state_store::ContinuityJournalProbe>, String>,
) -> Value {
    match probe {
        Ok(Some(probe)) => json!({
            "state": "observed",
            "last_write_at": probe.last_turn_at,
            "last_bind_at": probe.last_binding_at,
            "turns": probe.turn_count,
            "chains": probe.chain_count,
        }),
        Ok(None) => json!({"state": "absent"}),
        Err(_) => json!({"state": "unreadable"}),
    }
}

fn continuity_journal_timestamp(at_ms: Option<i64>) -> String {
    let Some(at_ms) = at_ms else {
        return "none".to_owned();
    };
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(at_ms) * 1_000_000)
        .ok()
        .and_then(|value| {
            value
                .format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_else(|| "unknown".to_owned())
}

/// #865: one doctor line for the first-Worker bootstrap journal.
///
/// Same contract as the continuity journal layer: purely observational, so a
/// missing or unreadable journal stays a non-fatal `absent`/`unreadable` and
/// the line never echoes a path, error text, credential, account/Worker name,
/// or device id. `release_match` uses the same release identity bootstrap
/// validates on resume (runtime version + compiled source commit), so a stale
/// journal is visible before any mutating rerun.
fn bootstrap_journal_layer(
    probe: &Result<Option<crate::worker_bootstrap::BootstrapJournalProbe>, String>,
) -> String {
    match probe {
        Ok(Some(probe)) => format!(
            "LAYER bootstrap-journal state=observed phase={} device={} recovery_upgrade={} updated={} release_match={}",
            probe.phase,
            if probe.device_enrolled {
                "enrolled"
            } else {
                "none"
            },
            probe.recovery_upgrade,
            bootstrap_journal_timestamp(probe.updated_at_ms),
            bootstrap_release_match(probe),
        ),
        Ok(None) => {
            "LAYER bootstrap-journal state=absent reason=bootstrap_journal_missing".to_owned()
        }
        Err(_) => "LAYER bootstrap-journal state=unreadable reason=bootstrap_journal_unreadable"
            .to_owned(),
    }
}

fn bootstrap_journal_json(
    probe: &Result<Option<crate::worker_bootstrap::BootstrapJournalProbe>, String>,
) -> Value {
    match probe {
        Ok(Some(probe)) => json!({
            "state": "observed",
            "phase": probe.phase,
            "device_enrolled": probe.device_enrolled,
            "recovery_upgrade": probe.recovery_upgrade,
            "updated_at_ms": probe.updated_at_ms,
            "runtime_version_mismatch": probe.journal_runtime_version
                != crate::runtime_meta::runtime_version(),
        }),
        Ok(None) => json!({"state": "absent"}),
        Err(_) => json!({"state": "unreadable"}),
    }
}

/// Same release identity `validate_journal` requires for resume: the runtime
/// version plus the compiled source commit (release builds report `release`
/// when no commit is embedded, matching the runtime provenance line).
fn bootstrap_release_match(probe: &crate::worker_bootstrap::BootstrapJournalProbe) -> bool {
    probe.journal_runtime_version == crate::runtime_meta::runtime_version()
        && probe.journal_source_commit
            == crate::runtime_meta::compiled_source_commit().unwrap_or("release")
}

fn bootstrap_journal_timestamp(updated_at_ms: u64) -> String {
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(updated_at_ms) * 1_000_000)
        .ok()
        .and_then(|value| {
            value
                .format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_else(|| "none".to_owned())
}

/// #926: one doctor line for active single-writer mutation leases.
///
/// Purely observational: lease activity (or the inability to read it) must
/// never flip `service_health` or `overall` readiness. The line carries no
/// filesystem path or free-form error, matching the continuity journal layer.
fn mutation_leases_layer(probe: &MutationLeasesProbe) -> String {
    match probe {
        MutationLeasesProbe::Absent => {
            "LAYER mutation-leases state=absent active=0 reason=state_database_missing".to_owned()
        }
        MutationLeasesProbe::Uninitialized => {
            "LAYER mutation-leases state=uninitialized active=0 reason=table_missing".to_owned()
        }
        MutationLeasesProbe::Unreadable => {
            "LAYER mutation-leases state=unreadable active=0 reason=state_database_unreadable"
                .to_owned()
        }
        MutationLeasesProbe::Idle | MutationLeasesProbe::Active(_) => format!(
            "LAYER mutation-leases state={} active={}",
            probe.state(),
            probe.active_count()
        ),
    }
}

fn mutation_leases_json(probe: &MutationLeasesProbe) -> Value {
    let leases = match probe {
        MutationLeasesProbe::Active(leases) => leases
            .iter()
            .map(|lease| {
                json!({
                    "project_root": lease.project_root,
                    "lane_key": lease.lane_key,
                    "holder_id": lease.holder_id,
                    "lease_epoch": lease.lease_epoch,
                    "workspace_id": lease.workspace_id,
                    "pane_id": lease.pane_id,
                    "branch": lease.branch,
                    "acquired_at": lease.acquired_at,
                    "expires_at": lease.expires_at,
                    "intent": lease.intent,
                    "reader_count": lease.readers.len(),
                    "readers": lease.readers,
                })
            })
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    json!({
        "state": probe.state(),
        "active_count": probe.active_count(),
        "leases": leases,
    })
}

/// Localized `herdr-mcp status --verbose` summary line for mutation leases.
fn mutation_leases_status_line(
    probe: &MutationLeasesProbe,
    language: crate::locale::Locale,
) -> String {
    let state_label = match probe {
        MutationLeasesProbe::Absent => language.text("absent", "不存在", "不在"),
        MutationLeasesProbe::Uninitialized => {
            language.text("uninitialized", "未初始化", "未初期化")
        }
        MutationLeasesProbe::Unreadable => language.text("unreadable", "不可读", "読み取り不可"),
        MutationLeasesProbe::Idle => language.text("idle", "空闲", "アイドル"),
        MutationLeasesProbe::Active(_) => language.text("active", "活跃", "アクティブ"),
    };
    let count_detail = match probe {
        MutationLeasesProbe::Active(leases) => format!(
            "{}: {}",
            language.text("active count", "活跃数量", "アクティブ数"),
            leases.len()
        ),
        _ => language
            .text("no active leases", "无活跃租约", "アクティブなリースなし")
            .to_owned(),
    };
    format!(
        "{}: {} ({})",
        language.text("mutation leases", "变更租约", "変更リース"),
        state_label,
        count_detail
    )
}

fn format_herdr_layer(paths: &RuntimePaths, report: &StatusReport) -> String {
    let sock = paths
        .herdr_socket
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "unset".to_owned());
    if report.herdr_transport_reachable {
        format!("owned reachable sock={sock}")
    } else {
        format!("unowned unreachable sock={sock}")
    }
}

fn format_local_runtime_layer(
    paths: &RuntimePaths,
    config: &Config,
    health: RuntimeHealth,
) -> String {
    let current = paths.config_dir.join("runtime").join("current");
    let generation = read_runtime_generation(&current);
    let health_label = match health {
        RuntimeHealth::Healthy(code) => format!("healthy http={code}"),
        RuntimeHealth::UnexpectedHttp(code) => format!("unexpected http={code}"),
        RuntimeHealth::Unreachable => "unreachable".to_owned(),
    };
    match generation {
        Ok(Some(generation)) => format!(
            "owned {health_label} port={} generation={generation}",
            config.runtime_port
        ),
        Ok(None) => format!(
            "unowned {health_label} port={} generation=missing",
            config.runtime_port
        ),
        Err(detail) => format!(
            "unowned {health_label} port={} generation=invalid detail={detail}",
            config.runtime_port
        ),
    }
}

fn format_service_layer() -> String {
    match service_manager::doctor_status() {
        Ok(value) => {
            let implementation = value
                .get("implementation")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let loaded = value
                .get("loaded")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let healthy = value
                .get("healthy")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let label = value
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("dev.herdr-mcp.server");
            let generation = value
                .get("generation")
                .and_then(Value::as_str)
                .unwrap_or("-");
            let ownership = if implementation.starts_with("rust") && loaded {
                "owned"
            } else if implementation == "missing" {
                "absent"
            } else {
                "unowned"
            };
            format!(
                "{ownership} implementation={implementation} loaded={loaded} healthy={healthy} label={label} generation={generation}"
            )
        }
        Err(error) => format!("error detail={}", compact_detail(&error)),
    }
}

/// Concise `doctor` hint for one shadow warning. An empty repair command means
/// we deliberately left the file alone; the hint says why instead of asking
/// the operator to move it.
fn user_cli_shadow_attention_hint(
    warning: &crate::user_cli::ShadowWarning,
    language: crate::locale::Locale,
) -> String {
    if !warning.command.is_empty() {
        return warning.command.clone();
    }
    match warning.code {
        crate::user_cli::ShadowWarningCode::ScanFailed => language
            .text(
                "no automatic repair; check access and re-run doctor",
                "无法自动修复；请检查访问权限并重新运行诊断",
                "自動修復はできません。アクセスを確認して doctor を再実行してください",
            )
            .to_owned(),
        crate::user_cli::ShadowWarningCode::InsideManagedRuntime
        | crate::user_cli::ShadowWarningCode::PathIdentityUnknown => language
            .text(
                "left in place on purpose; no rename needed",
                "按设计保留原位，无需改名",
                "意図的にそのまま保持しています。名前変更は不要です",
            )
            .to_owned(),
        crate::user_cli::ShadowWarningCode::UnprovenManagedEntry
        | crate::user_cli::ShadowWarningCode::EarlierPathEntry
        | crate::user_cli::ShadowWarningCode::MoveFailed => language
            .text(
                "no automatic repair; move the file aside manually",
                "无法自动修复；请手动移走该文件",
                "自動修復はできません。ファイルを手動で退避してください",
            )
            .to_owned(),
    }
}

fn format_local_ipc_layer(paths: &RuntimePaths) -> String {
    let path = paths.config_dir.join("extension.sock");
    match inspect_unix_socket(&path) {
        SocketView::Present { mode } => {
            format!("owned present mode={mode:04o} path={}", path.display())
        }
        SocketView::Absent => format!("absent path={}", path.display()),
        SocketView::Invalid { detail } => {
            format!("unowned invalid path={} detail={detail}", path.display())
        }
    }
}

fn format_native_messaging_layer() -> String {
    match native_host_install::doctor_status() {
        Ok(value) => {
            let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let owned = value
                .get("owned_manifest_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let wrapper_ok = value
                .get("wrapper_ok")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let runtime_ok = value
                .get("runtime_binary_ok")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let runtime_matches = value
                .get("runtime_matches_current")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let version_consistent = value
                .get("version_consistent")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let stale_runtime = value
                .get("stale_runtime")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let ownership = if ok {
                "owned"
            } else if owned == 0 && !wrapper_ok && !runtime_ok {
                "absent"
            } else {
                "unowned"
            };
            let stale = if stale_runtime { " stale-runtime" } else { "" };
            format!(
                "{ownership}{stale} manifests={owned} wrapper_ok={wrapper_ok} runtime_binary_ok={runtime_ok} runtime_matches_current={runtime_matches} version_consistent={version_consistent}"
            )
        }
        Err(error) => format!("error detail={}", compact_detail(&error)),
    }
}

fn format_link_layer(_paths: &RuntimePaths) -> String {
    #[cfg(target_os = "linux")]
    {
        match crate::linux_service_manager::link_status_report() {
            Ok(report) => format_linux_link_layer_report(&report),
            Err(error) => format!("error detail={}", compact_detail(&error)),
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        let home = home_dir().unwrap_or_else(|| PathBuf::from("."));
        crate::link::doctor_layer_summary(&home, &_paths.config_dir)
    }
}

#[cfg(any(target_os = "linux", test))]
fn format_linux_link_layer_report(report: &Value) -> String {
    let owner = report
        .get("production_owner")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let implementation = report
        .get("implementation")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let link_loaded = report
        .get("link_loaded")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let eligible = report
        .get("production_ready_eligible")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ownership = if owner == "rust" {
        "owned"
    } else if owner == "absent" {
        "absent"
    } else {
        "unowned"
    };
    format!(
        "{ownership} production_owner={owner} prod_impl=not-applicable prod_loaded=false link_impl={implementation} link_loaded={link_loaded} candidate_label=not-applicable production_ready_eligible={eligible} remote-probe=edge-layer"
    )
}

fn format_link_transport_layer(paths: &RuntimePaths, config: &Config) -> String {
    let pool = crate::link::relay_manifest::load_cached_pool(paths, unix_now_seconds());
    let evidence = crate::link::collect_transport_evidence_with_pool(
        config.edge_public_origin.as_deref(),
        config.edge_link_upstream_origin.as_deref(),
        &pool.relays,
        pool.source,
    );
    format!(
        "mcp_origin={} link_upstream={} live_transport={} configured_preferred_transport={} proxy_source={} relay={} relay_policy={} relay_selection={} pool_source={} failover_ready={}",
        evidence.mcp_origin,
        evidence.link_upstream,
        evidence.live_transport,
        evidence.configured_preferred_transport,
        evidence.proxy_source,
        evidence.relay,
        evidence.relay_policy,
        evidence.relay_selection,
        evidence.pool_source,
        evidence.failover_ready,
    )
}

fn format_edge_configured_layer(edge: &Option<EdgeConfigView>, config: &Config) -> String {
    let upstream_info = match config.edge_link_upstream_origin.as_deref() {
        Some(upstream) => format!(" upstream={upstream}"),
        None => String::new(),
    };
    match edge {
        Some(edge) => format!(
            "configured-local source={} label={} host={} origin={}{} plist={}",
            edge.source.as_str(),
            edge.label.as_deref().unwrap_or("-"),
            edge.host,
            edge.origin,
            upstream_info,
            edge.plist
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "unset".to_owned())
        ),
        None => "unconfigured reason=no-link-plist-or-HERDR_EDGE_URL".to_owned(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeConfigSource {
    ConfigFile,
    LinkProdPlist,
    LinkPlist,
    LinkCandidatePlist,
    ProcessEnv,
}

impl EdgeConfigSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::ConfigFile => "config-file",
            Self::LinkProdPlist => "link-prod-plist",
            Self::LinkPlist => "link-plist",
            Self::LinkCandidatePlist => "link-candidate-plist",
            Self::ProcessEnv => "link-env",
        }
    }
}

#[derive(Debug, Clone)]
struct EdgeConfigView {
    host: String,
    origin: String,
    plist: Option<PathBuf>,
    source: EdgeConfigSource,
    label: Option<String>,
}

#[derive(Debug, Clone)]
struct RemoteProbeReport {
    edge_reachable: String,
    oauth_metadata: String,
    mcp_endpoint: String,
    edge_state: DiagnosticState,
    oauth_state: DiagnosticState,
    mcp_surface_state: DiagnosticState,
}

impl RemoteProbeReport {
    fn absent() -> Self {
        Self {
            edge_reachable: "skipped reason=edge-unconfigured".to_owned(),
            oauth_metadata: "skipped reason=edge-unconfigured".to_owned(),
            mcp_endpoint: "skipped reason=edge-unconfigured".to_owned(),
            edge_state: DiagnosticState::NotProbed,
            oauth_state: DiagnosticState::NotProbed,
            mcp_surface_state: DiagnosticState::NotProbed,
        }
    }
}

fn resolve_edge_config(config: &Config) -> Option<EdgeConfigView> {
    let home = home_dir();

    // Check if a real link LaunchAgent plist exists
    let plist_info = home.as_ref().and_then(|h| {
        let plist_candidates = [
            ("dev.herdr-mcp.link-prod", EdgeConfigSource::LinkProdPlist),
            ("dev.herdr-mcp.link", EdgeConfigSource::LinkPlist),
            (
                "dev.herdr-mcp.link-rust-candidate",
                EdgeConfigSource::LinkCandidatePlist,
            ),
        ];
        for (label, source) in plist_candidates {
            let path = h
                .join("Library")
                .join("LaunchAgents")
                .join(format!("{label}.plist"));
            if path.is_file() {
                let host = edge_host_from_plist(&path);
                return Some((path, label.to_owned(), source, host));
            }
        }
        None
    });

    // If [edge].public_origin is configured in config.json, it is the authoritative public identity
    if let Some(public_origin) = config.edge_public_origin.as_deref()
        && let Ok(parsed) = url::Url::parse(public_origin)
        && let Some(host) = parsed.host_str()
    {
        return Some(EdgeConfigView {
            host: host.to_owned(),
            origin: public_origin.to_owned(),
            plist: plist_info.as_ref().map(|(p, _, _, _)| p.clone()),
            source: EdgeConfigSource::ConfigFile,
            label: plist_info.as_ref().map(|(_, l, _, _)| l.clone()),
        });
    }

    if let Some((path, label, source, Some(host))) = plist_info
        && let Some(origin) = https_origin_for_host(&host)
    {
        return Some(EdgeConfigView {
            host,
            origin,
            plist: Some(path),
            source,
            label: Some(label),
        });
    }

    let edge_url = std::env::var("HERDR_EDGE_URL")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())?;
    let host = edge_host(&edge_url)?;
    let origin = https_origin_for_host(&host)?;
    Some(EdgeConfigView {
        host,
        origin,
        plist: None,
        source: EdgeConfigSource::ProcessEnv,
        label: None,
    })
}

fn https_origin_for_host(host: &str) -> Option<String> {
    let host = host.trim();
    if host.is_empty() || host.contains('/') || host.contains('@') || host.contains(' ') {
        return None;
    }
    // Refuse credential-shaped hosts and keep output host-only.
    if host.contains(':') && !host.starts_with('[') {
        // allow host:port
        let (name, port) = host.split_once(':')?;
        if name.is_empty() || port.parse::<u16>().is_err() {
            return None;
        }
    }
    Some(format!("https://{host}"))
}

fn probe_edge_remote(edge: &EdgeConfigView) -> RemoteProbeReport {
    let client = match remote_probe_client() {
        Ok(client) => client,
        Err(detail) => {
            let failed = format!("error detail={}", compact_detail(&detail));
            return RemoteProbeReport {
                edge_reachable: failed.clone(),
                oauth_metadata: failed.clone(),
                mcp_endpoint: failed,
                edge_state: DiagnosticState::Fail,
                oauth_state: DiagnosticState::Fail,
                mcp_surface_state: DiagnosticState::Fail,
            };
        }
    };

    let health_url = format!("{}/health", edge.origin);
    let oauth_url = format!("{}/.well-known/oauth-authorization-server", edge.origin);
    let mcp_url = format!("{}/mcp", edge.origin);

    let (edge_reachable, edge_state) =
        match probe_https_get(&client, &health_url, RemoteExpect::Health) {
            Ok(summary) => (format!("reachable {summary}"), DiagnosticState::Pass),
            Err(detail) => (
                format!("unreachable detail={}", compact_detail(&detail)),
                DiagnosticState::Fail,
            ),
        };
    let (oauth_metadata, oauth_state) =
        match probe_https_get(&client, &oauth_url, RemoteExpect::OauthMetadata) {
            Ok(summary) => (format!("reachable {summary}"), DiagnosticState::Pass),
            Err(detail) => (
                format!("unreachable detail={}", compact_detail(&detail)),
                DiagnosticState::Fail,
            ),
        };
    let (mcp_endpoint, mcp_surface_state) =
        match probe_https_get(&client, &mcp_url, RemoteExpect::McpEndpoint) {
            Ok(summary) => (format!("reachable {summary}"), DiagnosticState::Pass),
            Err(detail) => (
                format!("unreachable detail={}", compact_detail(&detail)),
                DiagnosticState::Fail,
            ),
        };

    RemoteProbeReport {
        edge_reachable,
        oauth_metadata,
        mcp_endpoint,
        edge_state,
        oauth_state,
        mcp_surface_state,
    }
}

#[derive(Debug, Clone, Copy)]
enum RemoteExpect {
    Health,
    OauthMetadata,
    McpEndpoint,
}

const REMOTE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const REMOTE_PROBE_MAX_BYTES: usize = 64 * 1024;

fn remote_probe_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(REMOTE_PROBE_TIMEOUT)
        .connect_timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|error| format!("cannot build remote probe client: {error}"))
}

fn probe_https_get(
    client: &reqwest::blocking::Client,
    url: &str,
    expect: RemoteExpect,
) -> Result<String, String> {
    let parsed = url::Url::parse(url).map_err(|_| "invalid probe URL".to_owned())?;
    if parsed.scheme() != "https" {
        return Err("remote probe requires https".to_owned());
    }
    if parsed.username() != "" || parsed.password().is_some() {
        return Err("probe URL must not carry credentials".to_owned());
    }
    if parsed.query().is_some() {
        return Err("probe URL must not carry query credentials".to_owned());
    }

    let response = client
        .get(parsed)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .map_err(|error| format!("request failed: {error}"))?;
    let status = response.status().as_u16();
    let bytes = response
        .bytes()
        .map_err(|error| format!("read failed: {error}"))?;
    if bytes.len() > REMOTE_PROBE_MAX_BYTES {
        return Err("response exceeds probe byte budget".to_owned());
    }
    let body = String::from_utf8_lossy(&bytes);

    match expect {
        RemoteExpect::Health => {
            if status != 200 {
                return Err(format!("unexpected http={status}"));
            }
            let service =
                json_string_field(&body, "service").unwrap_or_else(|| "unknown".to_owned());
            let epoch = json_u64_field(&body, "contractEpoch")
                .map(|epoch| epoch.to_string())
                .unwrap_or_else(|| "unknown".to_owned());
            Ok(format!(
                "http={status} service={} contract_epoch={}",
                sanitize_probe_token(&service),
                sanitize_probe_token(&epoch)
            ))
        }
        RemoteExpect::OauthMetadata => {
            if status != 200 {
                return Err(format!("unexpected http={status}"));
            }
            let issuer = json_string_field(&body, "issuer")
                .and_then(|issuer| issuer_host(&issuer))
                .unwrap_or_else(|| "unknown".to_owned());
            Ok(format!(
                "http={status} issuer_host={}",
                sanitize_probe_token(&issuer)
            ))
        }
        RemoteExpect::McpEndpoint => {
            // Never send Authorization. 401 proves the public MCP surface exists.
            if matches!(status, 200 | 401) {
                Ok(format!("http={status} auth=not-sent"))
            } else {
                Err(format!("unexpected http={status}"))
            }
        }
    }
}

fn json_string_field(body: &str, key: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    value
        .get(key)
        .and_then(Value::as_str)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn json_u64_field(body: &str, key: &str) -> Option<u64> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    value.get(key).and_then(Value::as_u64)
}

fn issuer_host(issuer: &str) -> Option<String> {
    let parsed = url::Url::parse(issuer).ok()?;
    if parsed.username() != "" || parsed.password().is_some() || parsed.query().is_some() {
        return None;
    }
    parsed.host_str().map(str::to_owned)
}

pub(crate) fn sanitize_probe_token(value: &str) -> String {
    let lower = value.to_ascii_lowercase();
    if lower.contains("token")
        || lower.contains("secret")
        || lower.contains("bearer")
        || lower.contains("authorization")
        || value.contains('=')
        || value.len() > 96
    {
        return "redacted".to_owned();
    }
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | ':') {
                ch
            } else {
                '-'
            }
        })
        .take(64)
        .collect()
}

fn format_update_state_layer(paths: &RuntimePaths) -> String {
    let db = paths.config_dir.join("update").join("state.db");
    if !db.is_file() {
        return "absent db=missing".to_owned();
    }
    match UpdateStore::open(paths).and_then(|store| store.latest_update_job()) {
        Ok(Some(job)) => format!(
            "owned job={} version={} state={}",
            job.job_id, job.version, job.state
        ),
        Ok(None) => "owned job=none".to_owned(),
        Err(error) => format!("error detail={}", compact_detail(&error)),
    }
}

fn read_runtime_generation(current: &Path) -> Result<Option<String>, String> {
    match fs::symlink_metadata(current) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("cannot stat runtime/current: {error}")),
        Ok(metadata) => {
            #[cfg(target_os = "windows")]
            if metadata.is_dir() {
                let marker = current.join("generation");
                let generation = fs::read_to_string(&marker).map_err(|error| {
                    format!("cannot read runtime/current generation marker: {error}")
                })?;
                let generation = generation.trim();
                if !generation.starts_with("rust-") {
                    return Err(format!("unmanaged generation marker {generation}"));
                }
                return Ok(Some(generation.to_owned()));
            }
            if !metadata.file_type().is_symlink() {
                return Err("runtime/current is not a symlink".to_owned());
            }
            let target = fs::read_link(current)
                .map_err(|error| format!("cannot read runtime/current: {error}"))?;
            let name = target
                .file_name()
                .and_then(|value| value.to_str())
                .ok_or_else(|| "runtime/current target is not a generation id".to_owned())?;
            if !name.starts_with("rust-") {
                return Err(format!("unmanaged generation target {name}"));
            }
            Ok(Some(name.to_owned()))
        }
    }
}

#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Debug)]
enum SocketView {
    Present { mode: u32 },
    Absent,
    Invalid { detail: String },
}

fn inspect_unix_socket(path: &Path) -> SocketView {
    #[cfg(unix)]
    {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => SocketView::Absent,
            Err(error) => SocketView::Invalid {
                detail: format!("stat-failed:{error}"),
            },
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return SocketView::Invalid {
                        detail: "symlink-refused".to_owned(),
                    };
                }
                if !metadata.file_type().is_socket() {
                    return SocketView::Invalid {
                        detail: "not-a-socket".to_owned(),
                    };
                }
                SocketView::Present {
                    mode: metadata.permissions().mode() & 0o777,
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        SocketView::Invalid {
            detail: "unix-socket-unsupported".to_owned(),
        }
    }
}

fn edge_host_from_plist(path: &Path) -> Option<String> {
    let value = plist::Value::from_file(path).ok()?;
    let env = value
        .as_dictionary()?
        .get("EnvironmentVariables")?
        .as_dictionary()?;
    let edge_url = env.get("HERDR_EDGE_URL")?.as_string()?;
    edge_host(edge_url)
}

fn edge_host(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("wss://") || trimmed.starts_with("ws://")) {
        return None;
    }
    let rest = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let host = rest.split(['/', '?', '#']).next()?.trim();
    if host.is_empty() {
        None
    } else {
        Some(host.to_owned())
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn compact_detail(detail: &str) -> String {
    detail
        .chars()
        .map(|ch| if ch.is_whitespace() { '-' } else { ch })
        .take(120)
        .collect()
}

fn probe_event_cache(paths: &RuntimePaths) -> EventCacheProbe {
    let Some(socket) = paths.herdr_socket.as_ref() else {
        return EventCacheProbe {
            healthy: false,
            mode: "failed",
            cursor: 0,
            digest_events: 0,
            agents: 0,
            workspaces: 0,
            snapshot_panes: 0,
            stream_events: 0,
            last_event_at: None,
            needs_reconcile: false,
            error: Some("Herdr local transport is unavailable".to_owned()),
        };
    };

    let mut cache = EventCache::start(HerdrClient::new(socket));
    // Keep the initial ready/live waits unchanged. The extra reconcile budget only
    // covers an already-observed resubscribe / needs_reconcile window so doctor
    // does not randomly FAIL while the cache is mid-cycle.
    let health = cache.wait_for_doctor_probe(
        Duration::from_secs(2),
        Duration::from_secs(1),
        Duration::from_secs(2),
    );
    let since_result = native_tools::since(&cache, 0, None, Ok(None));
    let snapshot_state = cache.snapshot();
    let diagnostics = cache.diagnostics();
    let since_ok = since_result["ok"].as_bool() == Some(true);
    let error = health
        .error_message()
        .map(str::to_owned)
        .or_else(|| cache.last_error());
    cache.shutdown();

    let cursor = since_result["cursor"].as_u64().unwrap_or(0);
    let digest_events = since_result["events"].as_array().map(Vec::len).unwrap_or(0);
    let agents = since_result["agents"].as_array().map(Vec::len).unwrap_or(0);
    let workspaces = since_result["workspaces"]
        .as_array()
        .map(Vec::len)
        .unwrap_or(0);

    EventCacheProbe {
        healthy: event_cache_doctor_pass(&health, since_ok),
        mode: health.mode(),
        cursor,
        digest_events,
        agents,
        workspaces,
        snapshot_panes: snapshot::collection_count(&snapshot_state, "panes"),
        stream_events: diagnostics.event_count,
        last_event_at: diagnostics.last_event_at,
        needs_reconcile: diagnostics.needs_reconcile,
        error,
    }
}

fn event_cache_doctor_pass(health: &EventCacheHealth, since_ok: bool) -> bool {
    health.doctor_pass() && since_ok
}

#[allow(clippy::too_many_arguments)]
fn local_failure_items(
    selected_backend: &str,
    windows_service_healthy: bool,
    runtime_healthy: bool,
    admission_drifted: bool,
    core_session_healthy: bool,
    herdr_transport_reachable: bool,
    schema_healthy: bool,
    native_call_healthy: bool,
    snapshot_healthy: bool,
    inspect_healthy: bool,
    event_cache_healthy: bool,
    permissions_healthy: bool,
) -> Vec<&'static str> {
    let mut items = Vec::new();
    if !windows_service_healthy {
        items.push("windows_service");
    }
    if !runtime_healthy {
        items.push("runtime_endpoint");
    }
    if admission_drifted {
        items.push("runtime_backend_drift");
    }
    if selected_backend == "invalid" {
        items.push("runtime_backend_invalid");
    } else if selected_backend == "herdr-core" && !core_session_healthy {
        items.push("herdr_core_session");
    } else if selected_backend == "tui" {
        if !herdr_transport_reachable {
            items.push("herdr_transport");
        }
        if !schema_healthy {
            items.push("herdr_schema");
        }
        if !native_call_healthy {
            items.push("herdr_native_call");
        }
        if !snapshot_healthy {
            items.push("herdr_snapshot");
        }
        if !inspect_healthy {
            items.push("herdr_inspect");
        }
        if !event_cache_healthy {
            items.push("event_cache");
        }
    }
    if !permissions_healthy {
        items.push("macos_permissions");
    }
    items
}

fn compute_doctor_service_health(
    selected_backend: &str,
    windows_service_healthy: bool,
    runtime_healthy: bool,
    admission_drifted: bool,
    tui_layers_healthy: bool,
    core_session_healthy: bool,
    permissions_healthy: bool,
) -> bool {
    if !windows_service_healthy || !runtime_healthy || admission_drifted || !permissions_healthy {
        return false;
    }
    match selected_backend {
        "tui" => tui_layers_healthy,
        // Under explicit `herdr-core`, TUI transport/snapshot/event-cache are
        // not applicable; readiness requires the configured Core session probe.
        "herdr-core" => core_session_healthy,
        // Under `none`, no terminal runtime is configured; service health depends
        // only on runtime, permissions, and absence of backend drift.
        "none" => true,
        // Invalid backend selection fails closed.
        _ => false,
    }
}

fn probe_runtime_admission(
    port: u16,
) -> Option<crate::runtime_adapter::RuntimeProcessAdmissionObservation> {
    probe_runtime_health(port).0
}

fn probe_runtime_health(
    port: u16,
) -> (
    Option<crate::runtime_adapter::RuntimeProcessAdmissionObservation>,
    Option<crate::single_host::LiveSingleHostHealth>,
) {
    const MAX_HEALTH_BYTES: usize = 16 * 1024;
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_millis(500)) else {
        return (None, None);
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(750)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(750)));
    let request = format!(
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(request.as_bytes()).is_err() {
        return (None, None);
    }
    let mut raw = Vec::new();
    let mut limited = stream.take(MAX_HEALTH_BYTES as u64);
    let _ = limited.read_to_end(&mut raw);
    let response = String::from_utf8_lossy(&raw);
    let Some((head, body)) = response.split_once("\r\n\r\n") else {
        return (None, None);
    };
    let Some(status) = parse_http_status(head) else {
        return (None, None);
    };
    let admission = parse_health_admission_response(status, body);
    let live_single_host = if status == 200 {
        serde_json::from_str::<Value>(body.trim())
            .ok()
            .and_then(|payload| payload.get("single_host").cloned())
            .and_then(|value| serde_json::from_value(value).ok())
    } else {
        None
    };
    (admission, live_single_host)
}

fn parse_health_admission_response(
    status: u16,
    body: &str,
) -> Option<crate::runtime_adapter::RuntimeProcessAdmissionObservation> {
    let payload: Value = serde_json::from_str(body.trim()).ok()?;
    if status == 503
        && payload.get("code").and_then(Value::as_str)
            == Some(crate::runtime_adapter::INVALID_RUNTIME_BACKEND_CODE)
    {
        return Some(crate::runtime_adapter::RuntimeProcessAdmissionObservation {
            admitted_backend: payload
                .pointer("/admitted_runtime_backend/selected")
                .and_then(Value::as_str)
                .map(str::to_owned),
            admitted_socket: payload
                .pointer("/admitted_runtime_backend/herdr_core_socket")
                .and_then(Value::as_str)
                .map(str::to_owned),
            health_reported_drift: true,
            drift_message: payload
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned),
        });
    }
    if status == 200 {
        let admitted_backend = payload
            .pointer("/runtime_backend/selected")
            .and_then(Value::as_str)
            .map(str::to_owned)?;
        let admitted_socket = payload
            .pointer("/runtime_backend/herdr_core_socket")
            .and_then(Value::as_str)
            .map(str::to_owned);
        return Some(crate::runtime_adapter::RuntimeProcessAdmissionObservation {
            admitted_backend: Some(admitted_backend),
            admitted_socket,
            health_reported_drift: false,
            drift_message: None,
        });
    }
    None
}

fn probe_runtime(port: u16) -> RuntimeHealth {
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_millis(500)) else {
        return RuntimeHealth::Unreachable;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(750)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(750)));

    let body = r#"{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{}}"#;
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    if stream.write_all(request.as_bytes()).is_err() {
        return RuntimeHealth::Unreachable;
    }

    let mut buffer = [0_u8; 512];
    let Ok(count) = stream.read(&mut buffer) else {
        return RuntimeHealth::Unreachable;
    };
    let response = String::from_utf8_lossy(&buffer[..count]);
    match parse_http_status(&response) {
        Some(code @ (200 | 401)) => RuntimeHealth::Healthy(code),
        Some(code) => RuntimeHealth::UnexpectedHttp(code),
        None => RuntimeHealth::Unreachable,
    }
}

fn probe_herdr_transport(paths: &RuntimePaths) -> bool {
    paths
        .herdr_socket
        .as_ref()
        .is_some_and(|socket| HerdrClient::new(socket).ping().is_ok())
}

fn probe_authenticated_local_mcp(port: u16) -> AuthenticatedMcpProbe {
    let token = match service_manager::doctor_runtime_token() {
        Ok(Some(token)) => token,
        Ok(None) => {
            return AuthenticatedMcpProbe {
                state: DiagnosticState::NotProbed,
                detail: "not_probed reason=runtime-bearer-unavailable".to_owned(),
            };
        }
        Err(error) => {
            return AuthenticatedMcpProbe {
                state: DiagnosticState::NotProbed,
                detail: format!(
                    "not_probed reason=runtime-bearer-unavailable detail={}",
                    compact_detail(&error)
                ),
            };
        }
    };
    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(2))
        .connect_timeout(Duration::from_secs(1))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            return AuthenticatedMcpProbe {
                state: DiagnosticState::Fail,
                detail: format!(
                    "fail phase=client detail={}",
                    compact_detail(&error.to_string())
                ),
            };
        }
    };
    let url = format!("http://127.0.0.1:{port}/mcp");
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": "doctor-init",
        "method": "initialize",
        "params": {
            "protocolVersion": crate::mcp::SDK_WIRE_PROTOCOL,
            "capabilities": {},
            "clientInfo": {"name": "herdr-doctor", "version": crate::runtime_meta::runtime_version()}
        }
    });
    let response = match client
        .post(&url)
        .bearer_auth(&token)
        .header(reqwest::header::ACCEPT, "application/json")
        .json(&initialize)
        .send()
    {
        Ok(response) => response,
        Err(error) => {
            return AuthenticatedMcpProbe {
                state: DiagnosticState::Fail,
                detail: format!(
                    "fail phase=initialize detail={}",
                    compact_detail(&error.to_string())
                ),
            };
        }
    };
    if response.status().as_u16() != 200 {
        return AuthenticatedMcpProbe {
            state: DiagnosticState::Fail,
            detail: format!("fail phase=initialize http={}", response.status().as_u16()),
        };
    }
    let session_id = response
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let initialize_bytes = match response.bytes() {
        Ok(bytes) => bytes,
        Err(error) => {
            return AuthenticatedMcpProbe {
                state: DiagnosticState::Fail,
                detail: format!(
                    "fail phase=initialize-read detail={}",
                    compact_detail(&error.to_string())
                ),
            };
        }
    };
    let initialize_payload: Value = match serde_json::from_slice(&initialize_bytes) {
        Ok(value) => value,
        Err(_) => {
            return AuthenticatedMcpProbe {
                state: DiagnosticState::Fail,
                detail: "fail phase=initialize-decode".to_owned(),
            };
        }
    };
    let Some(protocol) = initialize_payload
        .pointer("/result/protocolVersion")
        .and_then(Value::as_str)
    else {
        return AuthenticatedMcpProbe {
            state: DiagnosticState::Fail,
            detail: "fail phase=initialize-result".to_owned(),
        };
    };
    let Some(session_id) = session_id else {
        return AuthenticatedMcpProbe {
            state: DiagnosticState::Fail,
            detail: "fail phase=initialize-session".to_owned(),
        };
    };

    let list =
        json!({"jsonrpc": "2.0", "id": "doctor-tools", "method": "tools/list", "params": {}});
    let response = match client
        .post(&url)
        .bearer_auth(&token)
        .header(reqwest::header::ACCEPT, "application/json")
        .header("mcp-session-id", &session_id)
        .json(&list)
        .send()
    {
        Ok(response) => response,
        Err(error) => {
            let _ = client
                .delete(&url)
                .bearer_auth(&token)
                .header("mcp-session-id", &session_id)
                .send();
            return AuthenticatedMcpProbe {
                state: DiagnosticState::Fail,
                detail: format!(
                    "fail phase=tools-list detail={}",
                    compact_detail(&error.to_string())
                ),
            };
        }
    };
    let status = response.status().as_u16();
    let list_bytes = response.bytes();
    let _ = client
        .delete(&url)
        .bearer_auth(&token)
        .header("mcp-session-id", &session_id)
        .send();
    if status != 200 {
        return AuthenticatedMcpProbe {
            state: DiagnosticState::Fail,
            detail: format!("fail phase=tools-list http={status}"),
        };
    }
    let list_payload: Value = match list_bytes
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    {
        Some(value) => value,
        None => {
            return AuthenticatedMcpProbe {
                state: DiagnosticState::Fail,
                detail: "fail phase=tools-list-decode".to_owned(),
            };
        }
    };
    let Some(tools) = list_payload
        .pointer("/result/tools")
        .and_then(Value::as_array)
    else {
        return AuthenticatedMcpProbe {
            state: DiagnosticState::Fail,
            detail: "fail phase=tools-list-result".to_owned(),
        };
    };
    AuthenticatedMcpProbe {
        state: DiagnosticState::Pass,
        detail: format!(
            "pass protocol={} tools={}",
            sanitize_probe_token(protocol),
            tools.len()
        ),
    }
}

fn overall_readiness(
    service_health: bool,
    local_authenticated: DiagnosticState,
    remote: &RemoteProbeReport,
) -> OverallReadiness {
    if !service_health
        || local_authenticated == DiagnosticState::Fail
        || remote.edge_state == DiagnosticState::Fail
        || remote.oauth_state == DiagnosticState::Fail
        || remote.mcp_surface_state == DiagnosticState::Fail
    {
        OverallReadiness::Fail
    } else {
        // Doctor intentionally does not possess or mint a user's Connector
        // OAuth credential. A healthy public MCP surface therefore proves
        // reachability, not authenticated end-to-end Connector usability.
        OverallReadiness::NotProven
    }
}

fn parse_http_status(response: &str) -> Option<u16> {
    let first_line = response.lines().next()?;
    let mut parts = first_line.split_whitespace();
    let protocol = parts.next()?;
    if !protocol.starts_with("HTTP/") {
        return None;
    }
    parts.next()?.parse().ok()
}

fn runtime_label(health: RuntimeHealth, port: u16) -> String {
    match health {
        RuntimeHealth::Healthy(code) => format!("127.0.0.1:{port} healthy (HTTP {code})"),
        RuntimeHealth::UnexpectedHttp(code) => {
            format!("127.0.0.1:{port} unexpected response (HTTP {code})")
        }
        RuntimeHealth::Unreachable => format!("127.0.0.1:{port} unreachable"),
    }
}

fn diagnostic_label(state: DiagnosticState) -> &'static str {
    match state {
        DiagnosticState::Pass => "PASS",
        DiagnosticState::Fail => "FAIL",
        DiagnosticState::NotProbed => "SKIP",
    }
}

/// Inputs for building a structured `hm doctor` snapshot (live or test-isolated).
pub(crate) struct HmDoctorInputs<'a> {
    pub(crate) config: &'a Config,
    pub(crate) admission: Option<&'a crate::runtime_adapter::RuntimeProcessAdmissionObservation>,
    pub(crate) permissions: Option<Result<&'a crate::macos_permissions::PermissionReport, &'a str>>,
    pub(crate) documents_ok: bool,
    pub(crate) runtime_healthy: Option<bool>,
    pub(crate) tui_layers_healthy: bool,
    pub(crate) link_health: &'a str,
    pub(crate) active_generation: Option<String>,
    pub(crate) runtime_tcc_auth: Option<Value>,
    pub(crate) mutation_leases: Option<Value>,
}

/// Shared structured builder for `hm doctor` / `hm status` (H1-4).
/// Never reports unknown TCC/permission, unknown Link, or Core drift as `ready`.
pub(crate) fn build_hm_doctor_snapshot(input: HmDoctorInputs<'_>) -> Value {
    let mut backend_json =
        crate::runtime_adapter::doctor_report_json_with_admission(input.config, input.admission);
    let backend_status_line = crate::runtime_adapter::status_line(input.config);
    if let Some(obj) = backend_json.as_object_mut() {
        obj.remove("herdr_core_socket");
        obj.remove("admitted_herdr_core_socket");
        if let Some(s) = obj
            .get_mut("herdr_core_session")
            .and_then(Value::as_object_mut)
        {
            s.remove("socket_path");
        }
    }

    let selected = backend_json["selected"].as_str().unwrap_or("invalid");
    let admission_state = backend_json["process_admission"]
        .as_str()
        .unwrap_or("not_observed");
    let drifted = admission_state == "drifted";
    let drift_message = backend_json.get("drift_message").and_then(Value::as_str);
    let core_ok = backend_json
        .pointer("/herdr_core_session/ok")
        .and_then(Value::as_bool)
        == Some(true);

    let (broker_status, broker_installed, broker_update, broker_probe, broker_hint, broker_ok) =
        match input.permissions {
            Some(Ok(p)) => (
                p.state.as_str(),
                Some(p.broker_installed),
                Some(p.broker_update_available),
                p.probe,
                p.hint.as_str(),
                crate::macos_permissions::report_doctor_pass(p),
            ),
            Some(Err(err)) => ("unknown", None, None, "error", err, false),
            None => (
                "unknown",
                None,
                None,
                "unprobed",
                "permission state was not probed; unknown is not ready",
                false,
            ),
        };
    let tcc_verified = broker_ok && input.documents_ok;
    let tcc_status = if broker_status == "granted" && !input.documents_ok {
        "unknown"
    } else {
        broker_status
    };
    let service_health = compute_doctor_service_health(
        selected,
        true,
        input.runtime_healthy.unwrap_or(true),
        drifted,
        input.tui_layers_healthy,
        core_ok,
        tcc_verified,
    );
    let core_session_status = match (selected == "herdr-core", core_ok) {
        (true, true) => "reachable",
        (true, false) => "unreachable",
        (false, _) => "not_applicable",
    };

    let mut reasons: Vec<&'static str> = Vec::new();
    for (cond, reason) in [
        (input.runtime_healthy == Some(false), "runtime_unhealthy"),
        (drifted, "core_identity_drift"),
        (
            selected == "herdr-core" && !core_ok,
            "core_session_unreachable",
        ),
        (
            selected == "tui" && !input.tui_layers_healthy,
            "tui_transport_unreachable",
        ),
        (!tcc_verified, "tcc_unverified"),
        (input.link_health != "healthy", "link_health_not_ready"),
    ] {
        if cond {
            reasons.push(reason);
        }
    }
    let mut active_runtime = json!({
        "version": crate::runtime_meta::runtime_version(),
        "channel": crate::runtime_meta::runtime_channel(),
        "generation": input.active_generation,
    });
    if let Some(healthy) = input.runtime_healthy {
        active_runtime["endpoint_healthy"] = json!(healthy);
        active_runtime["port"] = json!(input.config.runtime_port);
    }
    let terminal_status = match selected {
        "none" => "not_configured",
        "herdr-core" => core_session_status,
        "tui" if input.tui_layers_healthy => "reachable",
        "tui" => "unreachable",
        _ => "invalid",
    };
    let host_tcc_ready = input.runtime_tcc_auth.as_ref().is_some_and(|auth| {
        auth.get("ready").and_then(Value::as_bool) == Some(true)
            && auth.get("authorization_state").and_then(Value::as_str) == Some("granted")
    });
    let mut doc = json!({
        "active_runtime": active_runtime,
        "runtime_backend": backend_json,
        "terminal": terminal_status,
        "backend_status_line": backend_status_line,
        "broker_file_access": {
            "status": broker_status, "verified": broker_ok,
            "broker_installed": broker_installed, "broker_update_available": broker_update,
            "probe": broker_probe, "hint": broker_hint,
        },
        "core_command_path": {
            "session_status": core_session_status,
            "protected_roots": if host_tcc_ready { "authorized" } else { "refused_unverified" },
            "protected_roots_allowed": host_tcc_ready,
            "note": if host_tcc_ready {
                "managed host TCC authorization is verified for protected roots"
            } else {
                "protected (macOS TCC) root execution under herdr-core remains refused pre-launch; broker file access does not authorize Core command execution"
            },
        },
        "core_identity_drift": { "state": admission_state, "drifted": drifted, "message": drift_message },
        "tcc_status": tcc_status,
        "tcc_verified": tcc_verified,
        "pending_authorizations": !tcc_verified,
        "link_health": input.link_health,
        "service_health": if service_health { "pass" } else { "fail" },
        "ready": service_health && tcc_verified && !drifted && input.link_health == "healthy",
        "readiness_reasons": reasons,
    });
    if let Some(val) = input.runtime_tcc_auth {
        doc["runtime_tcc_auth"] = val;
    }
    if let Some(val) = input.mutation_leases {
        doc["mutation_leases"] = val;
    }
    doc
}

/// Structured, stdout-silent live doctor snapshot for `hm doctor` and `hm status`.
pub(crate) fn collect_hm_doctor_snapshot(paths: &RuntimePaths, config: &Config) -> Value {
    let report = collect(paths, config);
    let (admission, _) = probe_runtime_health(config.runtime_port);
    let runtime_tcc_auth =
        crate::tcc_auth::collect_managed_host_tcc_status(&paths.config_dir, config.runtime_port);
    let macos_permissions = Ok(crate::macos_permissions::permission_report_from_snapshot(
        &paths.config_dir,
        &runtime_tcc_auth,
    ));
    let documents_permission =
        crate::macos_permissions::documents_permission_from_snapshot(&runtime_tcc_auth);
    let link_status = collect_doctor_link_status_report(paths);
    let link_health = match link_status.as_ref() {
        Some(v) => match (
            v.get("state")
                .or_else(|| v.get("status"))
                .and_then(Value::as_str),
            v.get("ok").and_then(Value::as_bool),
        ) {
            (Some("connected" | "running" | "healthy" | "ok"), _) | (None, Some(true)) => "healthy",
            (Some(other), _) if !other.trim().is_empty() => other,
            (None, Some(false)) => "degraded",
            _ => "unknown",
        },
        None => "unknown",
    };
    let state_dir = std::env::var_os("HERDR_MCP_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| paths.config_dir.clone());
    let leases = probe_mutation_leases(&state_dir.join("state.db"), unix_now_ms());
    build_hm_doctor_snapshot(HmDoctorInputs {
        config,
        admission: admission.as_ref(),
        permissions: Some(macos_permissions.as_ref().map_err(String::as_str)),
        documents_ok: documents_permission.doctor_pass(),
        runtime_healthy: Some(matches!(report.runtime, RuntimeHealth::Healthy(_))),
        tui_layers_healthy: report.herdr_transport_reachable,
        link_health,
        active_generation: read_runtime_generation(&paths.config_dir.join("runtime/current"))
            .ok()
            .flatten(),
        runtime_tcc_auth: Some(runtime_tcc_auth.as_health_json()),
        mutation_leases: Some(mutation_leases_json(&leases)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_link_doctor_layer_uses_native_linux_status_report() {
        let layer = format_linux_link_layer_report(&serde_json::json!({
            "implementation": "rust-systemd-user",
            "production_owner": "rust",
            "production_ready_eligible": true,
            "link_loaded": true,
        }));
        assert!(layer.starts_with("owned "));
        assert!(layer.contains("production_owner=rust"));
        assert!(layer.contains("link_impl=rust-systemd-user"));
        assert!(layer.contains("link_loaded=true"));
        assert!(layer.contains("production_ready_eligible=true"));
        assert!(!layer.contains("production_owner=absent"));
    }

    /// user can see a stalled continuity journal | Given the doctor probe input
    /// | When the layer and JSON are rendered | Then the last journal write time
    /// is visible, and an unreadable/missing database never fails doctor nor
    /// leaks a filesystem error.
    #[test]
    fn continuity_journal_doctor_layer_reports_last_write_and_never_leaks_errors() {
        let observed = Ok(Some(crate::state_store::ContinuityJournalProbe {
            last_turn_at: Some(1_700_000_123_456),
            last_binding_at: Some(1_699_999_000_000),
            turn_count: 318,
            chain_count: 9,
        }));
        let layer = continuity_journal_layer(&observed);
        assert!(
            layer.starts_with("LAYER continuity-journal last_write=2023-11-14T22:15:23.456Z"),
            "{layer}"
        );
        assert!(layer.contains("turns=318"));
        assert!(layer.contains("chains=9"));
        assert_eq!(
            continuity_journal_json(&observed)["last_write_at"],
            1_700_000_123_456_i64
        );

        assert!(
            continuity_journal_layer(&Ok(None)).contains("last_write=none"),
            "a missing database is reported, not created"
        );
        let unreadable = Err("cannot read continuity journal: /Users/secret/state.db".to_owned());
        let layer = continuity_journal_layer(&unreadable);
        assert!(layer.contains("last_write=unknown"));
        assert!(!layer.contains("state.db"), "the layer never echoes a path");
        assert_eq!(continuity_journal_json(&unreadable)["state"], "unreadable");
    }

    /// user can see a stalled first-Worker bootstrap journal | Given the doctor
    /// probe input | When the layer and JSON are rendered | Then the stalled
    /// phase and enrollment state are visible, a version mismatch is reported,
    /// and absent/unreadable journals never fail doctor nor leak a path,
    /// credential, or error text.
    #[test]
    fn bootstrap_journal_doctor_layer_reports_phase_without_leaking_details() {
        let observed = Ok(Some(crate::worker_bootstrap::BootstrapJournalProbe {
            phase: "secrets_provisioned",
            device_enrolled: false,
            recovery_upgrade: true,
            updated_at_ms: 1_700_000_123_456,
            journal_runtime_version: "0.0.0-test".to_owned(),
            journal_source_commit: "not-the-release-commit".to_owned(),
        }));
        let layer = bootstrap_journal_layer(&observed);
        assert!(
            layer.starts_with("LAYER bootstrap-journal state=observed"),
            "{layer}"
        );
        assert!(layer.contains("phase=secrets_provisioned"), "{layer}");
        assert!(layer.contains("device=none"), "{layer}");
        assert!(layer.contains("recovery_upgrade=true"), "{layer}");
        assert!(
            layer.contains("updated=2023-11-14T22:15:23.456Z"),
            "{layer}"
        );
        assert!(layer.contains("release_match=false"), "{layer}");
        let json = bootstrap_journal_json(&observed);
        assert_eq!(json["state"], "observed");
        assert_eq!(json["phase"], "secrets_provisioned");
        assert_eq!(json["device_enrolled"], false);
        assert_eq!(json["recovery_upgrade"], true);
        assert_eq!(json["updated_at_ms"], 1_700_000_123_456_u64);
        assert_eq!(json["runtime_version_mismatch"], true);

        assert_eq!(
            bootstrap_journal_layer(&Ok(None)),
            "LAYER bootstrap-journal state=absent reason=bootstrap_journal_missing"
        );
        assert_eq!(bootstrap_journal_json(&Ok(None))["state"], "absent");

        let unreadable = Err(
            "cannot read /Users/secret/.config/herdr-mcp/bootstrap/first-worker-v1.json".to_owned(),
        );
        let layer = bootstrap_journal_layer(&unreadable);
        assert_eq!(
            layer,
            "LAYER bootstrap-journal state=unreadable reason=bootstrap_journal_unreadable"
        );
        assert!(
            !layer.contains("first-worker-v1.json"),
            "the layer never echoes a path"
        );
        assert_eq!(bootstrap_journal_json(&unreadable)["state"], "unreadable");
    }

    #[test]
    fn parses_http_status_line() {
        assert_eq!(
            parse_http_status("HTTP/1.1 401 Unauthorized\r\n"),
            Some(401)
        );
        assert_eq!(parse_http_status("HTTP/1.1 200 OK\r\n"), Some(200));
        assert_eq!(parse_http_status("not-http"), None);
    }

    #[test]
    fn labels_runtime_state() {
        assert!(runtime_label(RuntimeHealth::Healthy(401), 8772).contains("healthy"));
        assert!(runtime_label(RuntimeHealth::Unreachable, 8772).contains("unreachable"));
    }

    #[test]
    fn extracts_edge_host_without_credentials() {
        assert_eq!(
            edge_host("wss://herdr-edge-prod.example/ws?link_token=secret"),
            Some("herdr-edge-prod.example".to_owned())
        );
        assert_eq!(edge_host("https://example"), None);
    }

    #[test]
    fn remote_probe_helpers_never_echo_secrets() {
        assert_eq!(
            https_origin_for_host("herdr-edge-prod.example").as_deref(),
            Some("https://herdr-edge-prod.example")
        );
        assert_eq!(https_origin_for_host("user:pass@host"), None);
        assert_eq!(
            issuer_host("https://issuer.example/oauth").as_deref(),
            Some("issuer.example".to_owned()).as_deref()
        );
        assert_eq!(
            issuer_host("https://issuer.example/oauth?token=secret"),
            None
        );
        assert_eq!(sanitize_probe_token("herdr-edge-prod"), "herdr-edge-prod");
        assert_eq!(sanitize_probe_token("Bearer abc"), "redacted");
        assert_eq!(sanitize_probe_token("link_token=secret"), "redacted");
    }

    #[test]
    fn mcp_endpoint_accepts_unauthorized_without_sending_auth() {
        assert!(matches!(
            RemoteExpect::McpEndpoint,
            RemoteExpect::McpEndpoint
        ));
        let body = r#"{"service":"herdr-edge-prod","contractEpoch":2}"#;
        assert_eq!(
            json_string_field(body, "service").as_deref(),
            Some("herdr-edge-prod")
        );
        assert_eq!(json_u64_field(body, "contractEpoch"), Some(2));
    }

    #[test]
    fn readiness_never_promotes_unauthenticated_remote_surface_to_ready() {
        let mut remote = RemoteProbeReport::absent();
        remote.edge_state = DiagnosticState::Pass;
        remote.oauth_state = DiagnosticState::Pass;
        remote.mcp_surface_state = DiagnosticState::Pass;
        assert_eq!(
            overall_readiness(true, DiagnosticState::Pass, &remote),
            OverallReadiness::NotProven
        );
    }

    #[test]
    fn readiness_fails_on_known_authenticated_or_remote_breakage() {
        let mut remote = RemoteProbeReport::absent();
        remote.edge_state = DiagnosticState::Pass;
        remote.oauth_state = DiagnosticState::Pass;
        remote.mcp_surface_state = DiagnosticState::Pass;
        assert_eq!(
            overall_readiness(true, DiagnosticState::Fail, &remote),
            OverallReadiness::Fail
        );
        remote.oauth_state = DiagnosticState::Fail;
        assert_eq!(
            overall_readiness(true, DiagnosticState::Pass, &remote),
            OverallReadiness::Fail
        );
    }

    #[test]
    fn reads_managed_runtime_generation_symlink() {
        let root = std::env::temp_dir().join(format!(
            "herdr-doctor-gen-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("generations").join("rust-abc123")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink("generations/rust-abc123", root.join("current")).unwrap();
            assert_eq!(
                read_runtime_generation(&root.join("current")).unwrap(),
                Some("rust-abc123".to_owned())
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn edge_config_source_labels_candidate_and_env_paths() {
        assert_eq!(
            EdgeConfigSource::LinkCandidatePlist.as_str(),
            "link-candidate-plist"
        );
        assert_eq!(EdgeConfigSource::ProcessEnv.as_str(), "link-env");
        let edge = EdgeConfigView {
            host: "herdr-edge-device.username.workers.dev".to_owned(),
            origin: "https://herdr-edge-device.username.workers.dev".to_owned(),
            plist: None,
            source: EdgeConfigSource::ProcessEnv,
            label: None,
        };
        let formatted = format_edge_configured_layer(&Some(edge), &Config::default());
        assert!(formatted.contains("source=link-env"));
        assert!(!formatted.contains("unconfigured"));
    }

    #[test]
    fn split_edge_layer_keeps_public_origin_upstream_and_plist_evidence_distinct() {
        let edge = EdgeConfigView {
            host: "custom.example".to_owned(),
            origin: "https://custom.example".to_owned(),
            plist: Some(PathBuf::from(
                "/Users/test/Library/LaunchAgents/dev.herdr-mcp.link-prod.plist",
            )),
            source: EdgeConfigSource::ConfigFile,
            label: Some("dev.herdr-mcp.link-prod".to_owned()),
        };
        let config = Config {
            edge_public_origin: Some("https://custom.example".to_owned()),
            edge_link_upstream_origin: Some("https://backend.workers.dev".to_owned()),
            ..Config::default()
        };

        let formatted = format_edge_configured_layer(&Some(edge), &config);
        assert!(formatted.contains("origin=https://custom.example"));
        assert!(formatted.contains("upstream=https://backend.workers.dev"));
        assert!(formatted.contains("dev.herdr-mcp.link-prod.plist"));
        assert!(formatted.contains("label=dev.herdr-mcp.link-prod"));
    }

    #[test]
    fn unconfigured_edge_layer_names_missing_link_and_env() {
        let formatted = format_edge_configured_layer(&None, &Config::default());
        assert!(formatted.contains("unconfigured"));
        assert!(formatted.contains("HERDR_EDGE_URL"));
    }

    #[test]
    fn event_cache_doctor_pass_accepts_healthy_and_reconciling() {
        assert!(event_cache_doctor_pass(&EventCacheHealth::Healthy, true));
        assert!(event_cache_doctor_pass(
            &EventCacheHealth::Reconciling,
            true
        ));
        assert!(!event_cache_doctor_pass(
            &EventCacheHealth::Failed("boom".to_owned()),
            true
        ));
        assert!(!event_cache_doctor_pass(&EventCacheHealth::Healthy, false));
        assert!(!event_cache_doctor_pass(
            &EventCacheHealth::Reconciling,
            false
        ));
    }

    #[test]
    fn herdr_core_warning_never_reaches_result_or_service_health() {
        // The warning is advisory: a present herdr-core probe must not flip
        // service_health or readiness. Doctor's return value is
        // `service_health && readiness != Fail`; this pins the pieces.
        let probe = crate::herdr_core::HerdrCoreProbe {
            present: true,
            version: Some("hc 0.1.14".to_owned()),
            source: Some("path"),
            binary: None,
        };
        let line = crate::herdr_core::warning_line(&probe, crate::locale::Locale::En);
        assert!(line.starts_with("WARN herdr_core_unsupported:"));
        assert!(line.contains("hc 0.1.14"));
        assert!(line.contains("https://herdr.dev/tui/docs/"));
        let remote = RemoteProbeReport::absent();
        assert_eq!(
            overall_readiness(true, DiagnosticState::Pass, &remote),
            OverallReadiness::NotProven
        );
        // Warning presence alone never creates a Fail input.
        assert_eq!(
            overall_readiness(false, DiagnosticState::Pass, &remote),
            OverallReadiness::Fail
        );
        assert_eq!(
            crate::herdr_core::warnings_json(&probe),
            json!(["herdr_core_unsupported"])
        );
    }

    #[test]
    fn doctor_json_surface_includes_herdr_core_and_webchat_grants_keys() {
        // Shape test for the stable doctor --json contract additions
        // (#765, #772): keys exist even when probing degrades to unknown.
        let absent = crate::herdr_core::HerdrCoreProbe::default();
        let probe_json = crate::herdr_core::probe_json(&absent);
        assert_eq!(probe_json["present"], false);
        let unknown =
            crate::webchat_grants::WebChatGrantSnapshot::unknown("state_db_missing".to_owned());
        let grants_json = unknown.as_json();
        assert_eq!(grants_json["state"], "unknown");
        assert_eq!(grants_json["principals"], json!([]));
        assert_eq!(grants_json["endpoints"], json!([]));
        let clean_orphans = crate::residue::OrphanCandidateReport {
            supported: true,
            probe_error: None,
            orphans: Vec::new(),
        };
        let orphans_json = crate::residue::orphan_candidates_json(&clean_orphans);
        assert_eq!(orphans_json["state"], "clean");
        assert_eq!(orphans_json["count"], 0);
        assert_eq!(orphans_json["processes"], json!([]));
    }

    /// user can see active mutation leases in doctor output | Given a state
    /// database with active, expired and released leases | When the probe
    /// renders | Then only active leases surface, the database is never
    /// created or migrated by doctor, and the layer never fails readiness.
    #[test]
    fn mutation_leases_probe_reports_absent_uninitialized_and_active_states() {
        let dir = std::env::temp_dir().join(format!(
            "herdr-doctor-leases-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Missing state.db: reported, never created.
        let absent_db = dir.join("state.db");
        let absent = probe_mutation_leases(&absent_db, 1_700_000_000_000);
        assert_eq!(absent, MutationLeasesProbe::Absent);
        assert!(!absent_db.exists(), "doctor must never create state.db");

        // Pre-#923 database without the mutation_leases table.
        {
            let conn = rusqlite::Connection::open(dir.join("legacy.db")).unwrap();
            conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
                .unwrap();
        }
        let uninitialized = probe_mutation_leases(&dir.join("legacy.db"), 1_700_000_000_000);
        assert_eq!(uninitialized, MutationLeasesProbe::Uninitialized);
        assert_eq!(
            mutation_leases_layer(&uninitialized),
            "LAYER mutation-leases state=uninitialized active=0 reason=table_missing"
        );
        assert_eq!(
            mutation_leases_json(&uninitialized),
            json!({"state": "uninitialized", "active_count": 0, "leases": []})
        );

        // Populated database with active, expired and released leases.
        let now = 1_700_000_000_000_i64;
        {
            let conn = rusqlite::Connection::open(dir.join("state.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE mutation_leases (
                    project_root TEXT NOT NULL,
                    lane_key     TEXT NOT NULL DEFAULT '*',
                    holder_id    TEXT NOT NULL,
                    lease_epoch  INTEGER NOT NULL,
                    workspace_id TEXT,
                    pane_id      TEXT,
                    branch       TEXT,
                    acquired_at  INTEGER NOT NULL,
                    updated_at   INTEGER NOT NULL,
                    expires_at   INTEGER NOT NULL,
                    released_at  INTEGER,
                    PRIMARY KEY (project_root, lane_key),
                    CHECK (lease_epoch >= 1)
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO mutation_leases VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                rusqlite::params![
                    "/Users/test/alpha",
                    "*",
                    "holder-a",
                    1_i64,
                    "w1",
                    "p1",
                    "feat/a",
                    now - 5_000,
                    now - 5_000,
                    now + 300_000,
                    Option::<i64>::None,
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO mutation_leases VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                rusqlite::params![
                    "/Users/test/beta",
                    "fs-write",
                    "holder-b",
                    3_i64,
                    Option::<String>::None,
                    Option::<String>::None,
                    Option::<String>::None,
                    now - 600_000,
                    now - 600_000,
                    now - 100_000,
                    Option::<i64>::None,
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO mutation_leases VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                rusqlite::params![
                    "/Users/test/gamma",
                    "*",
                    "holder-c",
                    2_i64,
                    Option::<String>::None,
                    Option::<String>::None,
                    Option::<String>::None,
                    now - 900_000,
                    now - 800_000,
                    now + 300_000,
                    now - 800_000,
                ],
            )
            .unwrap();
        }
        let active = probe_mutation_leases(&dir.join("state.db"), now);
        let MutationLeasesProbe::Active(leases) = &active else {
            panic!("expected active leases, got {active:?}");
        };
        assert_eq!(leases.len(), 1, "expired and released rows are excluded");
        assert_eq!(leases[0].project_root, "/Users/test/alpha");
        assert_eq!(leases[0].lane_key, "*");
        assert_eq!(leases[0].holder_id, "holder-a");
        assert_eq!(leases[0].lease_epoch, 1);
        assert_eq!(leases[0].workspace_id.as_deref(), Some("w1"));
        assert_eq!(leases[0].pane_id.as_deref(), Some("p1"));
        assert_eq!(leases[0].branch.as_deref(), Some("feat/a"));
        assert_eq!(leases[0].acquired_at, now - 5_000);
        assert_eq!(leases[0].expires_at, now + 300_000);
        assert_eq!(
            mutation_leases_layer(&active),
            "LAYER mutation-leases state=active active=1"
        );
        assert_eq!(active.active_count(), 1);
        assert_eq!(
            mutation_leases_json(&active)["leases"][0],
            json!({
                "project_root": "/Users/test/alpha",
                "lane_key": "*",
                "holder_id": "holder-a",
                "lease_epoch": 1,
                "workspace_id": "w1",
                "pane_id": "p1",
                "branch": "feat/a",
                "acquired_at": now - 5_000,
                "expires_at": now + 300_000,
                "intent": "write",
                "reader_count": 0,
                "readers": [],
            })
        );
        // New columns are observed without migrating legacy tables; stale epochs,
        // expired readers, and stored capabilities must not reach doctor output.
        {
            let conn = rusqlite::Connection::open(dir.join("state.db")).unwrap();
            conn.execute_batch("ALTER TABLE mutation_leases ADD COLUMN intent TEXT; ALTER TABLE mutation_leases ADD COLUMN readers_json TEXT;").unwrap();
            let reader = |holder: &str, epoch: i64, expires_at: i64| {
                json!({
                    "holder_id": holder, "device_id": "device-a", "workspace_id": "w1",
                    "pane_id": "p1", "branch": "feat/a", "acquired_at": now - 500,
                    "expires_at": expires_at, "epoch": epoch, "updated_at": now,
                    "token_sha256": "a".repeat(64), "lease_token": "secret-token"
                })
            };
            let mut readers = vec![
                reader("active-reader", 1, now + 10_000),
                reader("old-epoch", 2, now + 10_000),
                reader("expired-reader", 1, now),
            ];
            let mut invalid = reader("invalid-digest", 1, now + 10_000);
            invalid["token_sha256"] = json!("secret-digest");
            readers.push(invalid);
            readers.push(reader(" invalid-holder ", 1, now + 10_000));
            let mut invalid = reader("invalid-metadata", 1, now + 10_000);
            invalid["device_id"] = json!("");
            readers.push(invalid);
            let readers = serde_json::to_string(&readers).unwrap();
            conn.execute(
                "UPDATE mutation_leases SET intent = 'read', readers_json = ?1 WHERE project_root = '/Users/test/alpha'",
                [readers.to_string()],
            ).unwrap();
        }
        let projected = mutation_leases_json(&probe_mutation_leases(&dir.join("state.db"), now));
        assert_eq!(projected["leases"][0]["intent"], "read");
        assert_eq!(projected["leases"][0]["reader_count"], 1);
        assert_eq!(
            projected["leases"][0]["readers"][0],
            json!({
                "holder_id": "active-reader", "device_id": "device-a", "workspace_id": "w1",
                "pane_id": "p1", "branch": "feat/a", "acquired_at": now - 500,
                "expires_at": now + 10_000
            })
        );
        assert!(!projected.to_string().contains("secret"));
        assert!(!projected.to_string().contains(&"a".repeat(64)));
        // Zero unexpired rows reports idle, not absent.
        let idle = probe_mutation_leases(&dir.join("state.db"), now + 1_000_000);
        assert_eq!(idle, MutationLeasesProbe::Idle);
        assert_eq!(
            mutation_leases_layer(&idle),
            "LAYER mutation-leases state=idle active=0"
        );
        assert_eq!(
            mutation_leases_json(&idle),
            json!({"state": "idle", "active_count": 0, "leases": []})
        );

        // Localized verbose lines exist for every probed state, and an
        // unreadable database never leaks a path.
        for probe in [
            MutationLeasesProbe::Absent,
            MutationLeasesProbe::Uninitialized,
            MutationLeasesProbe::Idle,
            active.clone(),
        ] {
            assert!(!mutation_leases_status_line(&probe, crate::locale::Locale::En).is_empty());
            assert!(
                !mutation_leases_status_line(&probe, crate::locale::Locale::ZhCn)
                    .contains("unknown")
            );
        }
        assert!(mutation_leases_layer(&MutationLeasesProbe::Unreadable).contains("unreadable"));
        assert_eq!(
            mutation_leases_json(&MutationLeasesProbe::Unreadable),
            json!({"state": "unreadable", "active_count": 0, "leases": []})
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn health_admission_parser_distinguishes_matched_legacy_and_drift() {
        let tui_ok = parse_health_admission_response(
            200,
            r#"{"ok":true,"runtime_backend":{"selected":"tui","source":"default","fallback_allowed":false,"herdr_core_socket":null,"process_admission":"admitted"}}"#,
        )
        .unwrap();
        assert_eq!(tui_ok.admitted_backend.as_deref(), Some("tui"));
        assert_eq!(tui_ok.admitted_socket, None);
        assert!(!tui_ok.health_reported_drift);

        let core_ok = parse_health_admission_response(
            200,
            r#"{"ok":true,"runtime_backend":{"selected":"herdr-core","source":"config","fallback_allowed":false,"herdr_core_socket":"/tmp/hc.sock","process_admission":"admitted"}}"#,
        )
        .unwrap();
        assert_eq!(core_ok.admitted_backend.as_deref(), Some("herdr-core"));
        assert_eq!(core_ok.admitted_socket.as_deref(), Some("/tmp/hc.sock"));
        assert!(!core_ok.health_reported_drift);

        // Older runtimes without `runtime_backend` in /health stay `None` (not_observed).
        assert_eq!(parse_health_admission_response(200, r#"{"ok":true}"#), None);

        // Drift 503 captures admitted backend + message.
        let drift = parse_health_admission_response(
            503,
            r#"{"ok":false,"code":"invalid_runtime_backend","message":"backend changed","admitted_runtime_backend":{"selected":"herdr-core","herdr_core_socket":"/tmp/old.sock"}}"#,
        )
        .unwrap();
        assert!(drift.health_reported_drift);
        assert_eq!(drift.admitted_backend.as_deref(), Some("herdr-core"));
        assert_eq!(drift.admitted_socket.as_deref(), Some("/tmp/old.sock"));
        assert_eq!(drift.drift_message.as_deref(), Some("backend changed"));
    }

    #[test]
    fn doctor_backend_report_reconciles_configured_and_observed_admission() {
        let _guard = crate::test_env::lock();
        let prev_backend = std::env::var_os("HERDR_MCP_RUNTIME_BACKEND");
        unsafe {
            std::env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
        }
        let tui_cfg = Config {
            runtime_backend: crate::runtime_adapter::RuntimeBackend::Tui,
            ..Default::default()
        };

        let matched = crate::runtime_adapter::doctor_report_json_with_admission(
            &tui_cfg,
            Some(
                &crate::runtime_adapter::RuntimeProcessAdmissionObservation {
                    admitted_backend: Some("tui".to_owned()),
                    admitted_socket: None,
                    health_reported_drift: false,
                    drift_message: None,
                },
            ),
        );
        assert_eq!(matched["process_admission"], json!("matched"));
        assert_eq!(matched["admitted_backend"], json!("tui"));

        let drifted = crate::runtime_adapter::doctor_report_json_with_admission(
            &tui_cfg,
            Some(
                &crate::runtime_adapter::RuntimeProcessAdmissionObservation {
                    admitted_backend: Some("herdr-core".to_owned()),
                    admitted_socket: Some("/tmp/hc.sock".to_owned()),
                    health_reported_drift: false,
                    drift_message: None,
                },
            ),
        );
        assert_eq!(drifted["process_admission"], json!("drifted"));
        assert_eq!(drifted["admitted_backend"], json!("herdr-core"));
        assert!(drifted["drift_message"].as_str().is_some());

        let not_observed =
            crate::runtime_adapter::doctor_report_json_with_admission(&tui_cfg, None);
        assert_eq!(not_observed["process_admission"], json!("not_observed"));

        unsafe {
            match prev_backend {
                Some(v) => std::env::set_var("HERDR_MCP_RUNTIME_BACKEND", v),
                None => std::env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
            }
        }
    }

    #[test]
    fn core_session_failure_formatting_shows_phase_detail_and_socket_path() {
        let session = json!({
            "ok": false,
            "code": "herdr_core_unreachable",
            "detail": "socket_missing",
            "socket_path": "/run/user/1000/herdr-core/default.sock",
        });
        assert_eq!(
            format_herdr_core_status_failure_suffix(
                session["detail"].as_str(),
                session["socket_path"].as_str(),
            ),
            " (socket_missing · /run/user/1000/herdr-core/default.sock)"
        );
        assert_eq!(
            format_herdr_core_verbose_session_fields(&session),
            "ok=false version=unknown live=unknown finished=unknown code=herdr_core_unreachable detail=socket_missing socket=/run/user/1000/herdr-core/default.sock"
        );
        assert_eq!(
            format_herdr_core_doctor_failure_label(
                "herdr-core session",
                session["code"].as_str(),
                session["detail"].as_str(),
                session["socket_path"].as_str(),
            ),
            "herdr-core session (code=herdr_core_unreachable detail=socket_missing socket=/run/user/1000/herdr-core/default.sock)"
        );
    }

    #[test]
    fn doctor_service_health_does_not_false_fail_core_backend_for_absent_tui() {
        // TUI selected: requires TUI layers.
        assert!(compute_doctor_service_health(
            "tui", true, true, false, true, false, true
        ));
        assert!(!compute_doctor_service_health(
            "tui", true, true, false, false, true, true
        ));

        // Core selected: passes with healthy Core session even when TUI is absent.
        assert!(compute_doctor_service_health(
            "herdr-core",
            true,
            true,
            false,
            false,
            true,
            true
        ));
        // Core selected: fails when Core session is unreachable.
        assert!(!compute_doctor_service_health(
            "herdr-core",
            true,
            true,
            false,
            true,
            false,
            true
        ));
        // Drift always fails service_health on either backend.
        assert!(!compute_doctor_service_health(
            "herdr-core",
            true,
            true,
            true,
            true,
            true,
            true
        ));
        // Invalid backend selection fails closed.
        assert!(!compute_doctor_service_health(
            "invalid", true, true, false, true, true, true
        ));
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "updater::inspect_major_upgrade_backup is Unix-only and returns Absent on Windows (follow-up: implement Windows backup inspection)"
    )]
    fn doctor_repair_guide_aggregates_per_item_commands_for_all_four_conditions_without_batch_all()
    {
        let root = std::env::temp_dir().join(format!(
            "herdr-doctor-repair-guide-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let backup_dir = root.join("backups/major-upgrade-v1");
        fs::create_dir_all(&backup_dir).unwrap();
        let marker = backup_dir.join("sentinel");
        fs::write(&marker, b"untouched").unwrap();
        let paths = RuntimePaths {
            instance: crate::instance::InstanceId::default_instance(),
            config_dir: root.clone(),
            config_file: root.join("config.json"),
            dev_state_dir: root.join("dev"),
            herdr_socket: None,
        };

        // Read-only inspection classifies an orphan backup directory as stale without mutating it.
        let backup_state = crate::updater::inspect_major_upgrade_backup(&paths);
        assert!(matches!(
            backup_state,
            crate::updater::MajorUpgradeBackupState::Stale { .. }
        ));
        assert!(
            marker.is_file(),
            "doctor inspection must not mutate backups"
        );

        let tcc = crate::tcc_broker::BrokerUpgradeStatus {
            installed_revision: Some(5),
            candidate_revision: 7,
            update_available: true,
            identity_compatible: Some(false),
            update_requires_reauthorization: true,
            metadata_invalid: None,
            installed_identity: None,
        };
        let agent_skill = json!({
            "current": true,
            "state": "current",
            "symlinks": [
                {"skill": "herdr-mcp", "link_path": "/tmp/.claude/skills/herdr-mcp", "state": "missing"},
                {"skill": "herdr", "link_path": "/tmp/.codex/skills/herdr", "state": "points_elsewhere"}
            ]
        });
        let link_report = json!({
            "production_owner": "rust",
            "production_runtime_alignment": {
                "current_generation": "rust-new",
                "active_generation": "rust-old",
                "desired_matches_current": true,
                "runtime_control_active_matches_current": false,
                "loaded_environment_stale": true
            }
        });

        let items = build_doctor_repair_guide(
            &DoctorRepairInputs {
                is_macos: true,
                tcc_broker_upgrade: Some(&tcc),
                tcc_broker_pending_backup: false,
                agent_skill_status: Some(&agent_skill),
                link_status_report: Some(&link_report),
                major_upgrade_backup: &backup_state,
            },
            crate::locale::Locale::En,
        );

        let ids: Vec<&str> = items.iter().map(|item| item.id).collect();
        assert_eq!(
            ids,
            vec![
                "tcc_broker",
                "agent_skill",
                "link_generation",
                "major_upgrade_backup"
            ]
        );
        assert_eq!(
            items[0].command,
            "herdr-mcp permissions setup --upgrade-broker"
        );
        assert_eq!(items[1].command, "herdr-mcp agent-skill sync");
        assert_eq!(items[2].command, "herdr-mcp reinstall");
        assert_eq!(items[3].command, "herdr-mcp update cleanup-major-backup");
        assert!(
            items[3]
                .consequence
                .as_deref()
                .unwrap_or("")
                .contains("--confirm")
        );

        for item in &items {
            assert!(!item.command.contains("--all"), "{}", item.command);
        }
        let concise =
            format_repair_guide_concise_lines(&items, crate::locale::Locale::En).join("\n");
        let verbose = format_repair_guide_verbose_lines(&items).join("\n");
        let json_out = repair_guide_json(&items);
        assert_eq!(json_out.as_array().unwrap().len(), 4);
        assert!(concise.contains("herdr-mcp permissions setup --upgrade-broker"));
        assert!(concise.contains("herdr-mcp agent-skill sync"));
        assert!(concise.contains("herdr-mcp reinstall"));
        assert!(concise.contains("herdr-mcp update cleanup-major-backup"));
        assert!(verbose.contains("REPAIR tcc_broker"));
        assert!(verbose.contains("REPAIR agent_skill"));
        assert!(verbose.contains("REPAIR link_generation"));
        assert!(verbose.contains("REPAIR major_upgrade_backup"));
        assert!(
            marker.is_file(),
            "repair guide rendering must remain read-only"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn doctor_repair_guide_warns_confirm_consequences_and_stays_empty_when_clean() {
        let clean_skill = json!({
            "current": true,
            "state": "current",
            "symlinks": [
                {"skill": "herdr-mcp", "state": "linked"},
                {"skill": "herdr", "state": "covered_by_dir_link"}
            ]
        });
        let clean_link = json!({
            "production_owner": "rust",
            "production_runtime_alignment": {
                "current_generation": "rust-same",
                "active_generation": "rust-same",
                "desired_matches_current": true,
                "runtime_control_active_matches_current": true,
                "loaded_environment_stale": false
            }
        });
        let clean_tcc = crate::tcc_broker::BrokerUpgradeStatus {
            installed_revision: Some(7),
            candidate_revision: 7,
            update_available: false,
            identity_compatible: Some(true),
            update_requires_reauthorization: false,
            metadata_invalid: None,
            installed_identity: None,
        };
        let empty = build_doctor_repair_guide(
            &DoctorRepairInputs {
                is_macos: true,
                tcc_broker_upgrade: Some(&clean_tcc),
                tcc_broker_pending_backup: false,
                agent_skill_status: Some(&clean_skill),
                link_status_report: Some(&clean_link),
                major_upgrade_backup: &crate::updater::MajorUpgradeBackupState::Absent,
            },
            crate::locale::Locale::ZhCn,
        );
        assert!(empty.is_empty());

        // Active rollback point must name `--confirm` AND explain that it gives up automatic rollback.
        let active_backup = crate::updater::MajorUpgradeBackupState::ActiveRollbackPoint {
            source_state_schema: 15,
            target_state_schema: 16,
            live_state_schema: 16,
        };
        let linux_drifted_link = json!({
            "production_owner": "rust",
            "production_runtime_alignment": {
                "current_generation": "rust-new",
                "active_generation": "rust-old",
                "runtime_control_active_matches_current": false
            }
        });
        let items = build_doctor_repair_guide(
            &DoctorRepairInputs {
                is_macos: false,
                tcc_broker_upgrade: None,
                tcc_broker_pending_backup: false,
                agent_skill_status: Some(&clean_skill),
                link_status_report: Some(&linux_drifted_link),
                major_upgrade_backup: &active_backup,
            },
            crate::locale::Locale::ZhCn,
        );
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, "link_generation");
        assert_eq!(items[0].command, "herdr-mcp link install");
        assert_eq!(items[1].id, "major_upgrade_backup");
        assert_eq!(
            items[1].command,
            "herdr-mcp update cleanup-major-backup --confirm"
        );
        let consequence = items[1].consequence.as_deref().unwrap_or("");
        assert!(consequence.contains("--confirm"), "{consequence}");
        assert!(consequence.contains("major-rollback"), "{consequence}");
    }

    #[cfg(unix)]
    #[test]
    fn collect_probes_herdr_transport_under_herdr_core_and_skips_under_none() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let _env_guard = crate::test_env::lock();
        let prev_backend = std::env::var_os("HERDR_MCP_RUNTIME_BACKEND");
        unsafe {
            std::env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
        }

        let socket = crate::test_env::short_socket_base().join(format!(
            "hm-status-core-probe-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _socket_guard = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let server_listener = listener.try_clone().unwrap();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = server_listener.accept() {
                let mut line = String::new();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let _ = reader.read_line(&mut line);
                let req: Value = serde_json::from_str(&line).unwrap_or_else(|_| json!({}));
                let resp = json!({
                    "id": req.get("id").cloned().unwrap_or(json!("1")),
                    "result": { "ok": true, "version": "0.9.1" }
                });
                let _ = writeln!(stream, "{resp}");
            }
        });

        let paths = RuntimePaths {
            instance: crate::instance::InstanceId::default_instance(),
            config_dir: std::env::temp_dir(),
            config_file: std::env::temp_dir().join("nonexistent-status-test.json"),
            dev_state_dir: std::env::temp_dir(),
            herdr_socket: Some(socket.clone()),
        };

        let core_config = Config {
            runtime_port: 0,
            runtime_backend: crate::runtime_adapter::RuntimeBackend::HerdrCore,
            runtime_herdr_core_socket: Some("/tmp/fake-herdr-core.sock".to_owned()),
            ..Default::default()
        };
        let core_report = collect(&paths, &core_config);
        assert!(
            core_report.herdr_transport_reachable,
            "herdr-core config must keep probing TUI transport in status::collect"
        );
        server.join().unwrap();

        listener.set_nonblocking(true).unwrap();
        let none_config = Config {
            runtime_port: 0,
            runtime_backend: crate::runtime_adapter::RuntimeBackend::None,
            ..Default::default()
        };
        let none_report = collect(&paths, &none_config);
        assert!(
            !none_report.herdr_transport_reachable,
            "none config must not probe TUI transport in status::collect"
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "none config must not connect to the TUI socket"
        );

        unsafe {
            match prev_backend {
                Some(v) => std::env::set_var("HERDR_MCP_RUNTIME_BACKEND", v),
                None => std::env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
            }
        }
    }

    /// user can explain a stale `herdr-mcp --version` | Given the Windows doctor
    /// diagnosis of a shadowing legacy copy | When the warning line renders |
    /// Then the path, the reason and the exact repair command stay on one line.
    #[test]
    fn user_doctor_given_shadowing_legacy_cli_when_rendered_then_command_visible() {
        use crate::user_cli::{ShadowWarning, ShadowWarningCode, UserCliDiagnosis};
        let diagnosis = UserCliDiagnosis {
            path: PathBuf::from(r"C:\Users\example\.local\bin\herdr-mcp.cmd"),
            shadowed: true,
            pending_moves: Vec::new(),
            warnings: vec![ShadowWarning {
                code: ShadowWarningCode::UnprovenManagedEntry,
                path: PathBuf::from(r"C:\Users\example\.local\bin\herdr-mcp.exe"),
                detail: "sha256=ab ownership is unproven".to_owned(),
                command: r"Rename-Item -LiteralPath 'C:\Users\example\.local\bin\herdr-mcp.exe' 'herdr-mcp.exe.shadowed'".to_owned(),
            }],
        };

        let lines = diagnosis
            .warnings
            .iter()
            .map(ShadowWarning::doctor_line)
            .collect::<Vec<_>>();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("WARN user_cli_shadow code=unproven_managed_entry"));
        assert!(lines[0].contains(r"path=C:\Users\example\.local\bin\herdr-mcp.exe"));
        assert!(lines[0].contains("detail=sha256=ab ownership is unproven"));
        assert!(lines[0].contains("Rename-Item -LiteralPath"));
    }

    /// user gets an actionable shadow hint | Given scan_failed and kept-entry
    /// warnings with no repair command | When concise hints are rendered
    /// | Then only the access failure asks for action and a kept file is not
    /// described as something to move, while a real command is kept verbatim.
    #[test]
    fn user_doctor_given_scan_failed_shadow_warning_when_hint_rendered_then_checks_access() {
        use crate::locale::Locale;
        use crate::user_cli::ShadowWarning;
        let scan_failed = ShadowWarning {
            code: crate::user_cli::ShadowWarningCode::ScanFailed,
            path: PathBuf::from(r"C:\Users\example\.local\bin\herdr-mcp.exe"),
            command: String::new(),
            detail: "cannot scan: access denied".to_owned(),
        };
        let hint = user_cli_shadow_attention_hint(&scan_failed, Locale::En);
        assert!(hint.contains("check access and re-run doctor"), "{hint}");
        assert!(!hint.contains("move the file"), "{hint}");

        let kept = ShadowWarning {
            code: crate::user_cli::ShadowWarningCode::InsideManagedRuntime,
            path: PathBuf::from(r"C:\Users\example\.local\bin\hm.exe"),
            command: String::new(),
            detail: "real path is inside the managed runtime directory".to_owned(),
        };
        let hint = user_cli_shadow_attention_hint(&kept, Locale::En);
        assert!(hint.contains("no rename needed"), "{hint}");

        let manual = ShadowWarning {
            code: crate::user_cli::ShadowWarningCode::UnprovenManagedEntry,
            path: PathBuf::from(r"C:\Users\example\.local\bin\herdr-mcp.exe"),
            command: "Rename-Item -LiteralPath".to_owned(),
            detail: "unproven".to_owned(),
        };
        assert_eq!(
            user_cli_shadow_attention_hint(&manual, Locale::En),
            "Rename-Item -LiteralPath"
        );
    }

    #[test]
    fn concise_doctor_verdict_first_names_local_failures_and_dedupes_next() {
        let tui_failures = local_failure_items(
            "tui", true, false, true, false, false, true, true, true, true, false, false,
        );
        assert_eq!(
            tui_failures,
            vec![
                "runtime_endpoint",
                "runtime_backend_drift",
                "herdr_transport",
                "event_cache",
                "macos_permissions",
            ]
        );
        let core_failures = local_failure_items(
            "herdr-core",
            true,
            true,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            true,
        );
        assert_eq!(core_failures, vec!["herdr_core_session"]);
        let _env_guard = crate::test_env::lock();
        let empty_cfg =
            std::env::temp_dir().join(format!("herdr-mcp-semantic-status-{}", std::process::id()));
        let _ = fs::create_dir_all(&empty_cfg);
        let prev_cfg = std::env::var_os("HERDR_MCP_CONFIG_DIR");
        unsafe { std::env::set_var("HERDR_MCP_CONFIG_DIR", &empty_cfg) };
        let line = semantic_status_line(crate::locale::Locale::En);
        unsafe {
            match prev_cfg {
                Some(v) => std::env::set_var("HERDR_MCP_CONFIG_DIR", v),
                None => std::env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
        }
        let _ = fs::remove_dir_all(&empty_cfg);
        assert!(line.contains("semantic setup --help"), "{line}");
    }

    #[test]
    fn device_auth_observability_covers_all_four_states_without_secret_leakage() {
        let dir = std::env::temp_dir().join(format!(
            "herdr-status-device-auth-{}-{}",
            std::process::id(),
            crate::device_auth::unix_now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let dev = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";

        // 1) unconfigured (no device_id, no sidecar)
        let unconf_cfg = crate::config::Config::default();
        let obs_unconf = crate::device_auth::inspect_device_auth_observability(&dir, &unconf_cfg);
        assert_eq!(obs_unconf.mode, "unconfigured");

        // 2) bearer (device_id set, no sidecar)
        let mut dev_cfg = crate::config::Config::default();
        dev_cfg.set_edge_device_id(dev).unwrap();
        let obs_bearer = crate::device_auth::inspect_device_auth_observability(&dir, &dev_cfg);
        assert_eq!(obs_bearer.mode, "bearer");
        assert_eq!(obs_bearer.source, "config-default");

        // 3) bearer+ed25519
        let kp = crate::device_auth::Ed25519Keypair::generate().unwrap();
        let fp = kp.public_key_fingerprint();
        crate::device_auth::write_device_auth_meta(
            &dir,
            &crate::device_auth::DeviceAuthMeta {
                schema_version: 1,
                device_id: dev.to_owned(),
                auth_mode: "bearer+ed25519".to_owned(),
                public_key_b64u: Some(kp.public_key_b64u()),
                public_key_fingerprint: Some(fp.clone()),
                public_key_bound_at_ms: Some(1_700_000_000_000),
                updated_at_ms: 1_700_000_000_000,
            },
        )
        .unwrap();
        let obs_dual = crate::device_auth::inspect_device_auth_observability(&dir, &dev_cfg);
        assert_eq!(obs_dual.mode, "bearer+ed25519");
        assert_eq!(
            obs_dual.public_key_fingerprint.as_deref(),
            Some(fp.as_str())
        );
        let dual_str = serde_json::to_string(&obs_dual.as_json()).unwrap();
        assert!(!dual_str.contains("devsec_"));
        assert!(!dual_str.contains("ed25519sk_v1:"));

        // 4) ed25519 (direct-only)
        crate::device_auth::write_device_auth_meta(
            &dir,
            &crate::device_auth::DeviceAuthMeta {
                schema_version: 1,
                device_id: dev.to_owned(),
                auth_mode: "ed25519".to_owned(),
                public_key_b64u: Some(kp.public_key_b64u()),
                public_key_fingerprint: Some(fp),
                public_key_bound_at_ms: Some(1_700_000_000_100),
                updated_at_ms: 1_700_000_000_100,
            },
        )
        .unwrap();
        let obs_ed = crate::device_auth::inspect_device_auth_observability(&dir, &dev_cfg);
        assert_eq!(obs_ed.mode, "ed25519");
        let ed_str = serde_json::to_string(&obs_ed.as_json()).unwrap();
        assert!(!ed_str.contains("devsec_"));
        assert!(!ed_str.contains("ed25519sk_v1:"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
