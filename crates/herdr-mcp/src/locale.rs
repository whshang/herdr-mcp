//! Native CLI language policy and human text. Machine codes remain English.
use crate::cli::HelpSection;
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Locale {
    En,
    ZhCn,
    Ja,
}

impl Locale {
    pub fn explicit(raw: &str) -> Option<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "en" => Some(Self::En),
            "zh" | "zh-cn" => Some(Self::ZhCn),
            "ja" => Some(Self::Ja),
            _ => None,
        }
    }
    fn environment(raw: &str) -> Option<Self> {
        let normalized = raw.trim().to_ascii_lowercase().replace('_', "-");
        let base = normalized.split(['.', '@']).next()?;
        match base.split('-').next()? {
            "en" | "c" | "posix" => Some(Self::En),
            "zh" => Some(Self::ZhCn),
            "ja" => Some(Self::Ja),
            _ => None,
        }
    }
    pub fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::ZhCn => "zh-CN",
            Self::Ja => "ja",
        }
    }
    pub fn text<'a>(self, en: &'a str, zh: &'a str, ja: &'a str) -> &'a str {
        match self {
            Self::En => en,
            Self::ZhCn => zh,
            Self::Ja => ja,
        }
    }
}

pub fn strip_lang_flag(args: &[String]) -> Result<(Option<Locale>, Vec<String>), String> {
    let mut locale = None;
    let mut rest = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let value = if arg == "--lang" {
            Some(
                iter.next()
                    .ok_or("--lang requires en, zh (or zh-CN), or ja")?
                    .as_str(),
            )
        } else {
            arg.strip_prefix("--lang=")
        };
        if let Some(value) = value {
            if locale.is_some() {
                return Err("duplicate --lang flag".into());
            }
            locale = Some(
                Locale::explicit(value)
                    .ok_or("unsupported --lang; use en, zh (or zh-CN), or ja")?,
            );
        } else {
            rest.push(arg.clone());
        }
    }
    Ok((locale, rest))
}

pub fn preference_path() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("HERDR_MCP_UI_CFG").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".config/herdr-mcp/ui.json"))
        .ok_or_else(|| "HOME is not set".into())
}

fn stored_preference(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    value["lang"].as_str().map(str::to_owned)
}

fn choose(
    explicit: Option<Locale>,
    env: Option<&str>,
    saved: Option<&str>,
    system: &[Option<&str>],
    preferred: impl FnOnce() -> Option<Locale>,
) -> Locale {
    explicit
        .or_else(|| {
            env.filter(|value| !value.trim().is_empty())
                .map(|value| Locale::explicit(value).unwrap_or(Locale::En))
        })
        .or_else(|| saved.and_then(Locale::explicit))
        .or_else(|| {
            // A non-empty POSIX locale is authoritative, including C and unsupported languages.
            system
                .iter()
                .flatten()
                .find(|s| !s.trim().is_empty())
                .map(|s| Locale::environment(s).unwrap_or(Locale::En))
        })
        .or_else(preferred)
        .unwrap_or(Locale::En)
}

#[cfg(any(target_os = "macos", test))]
fn parse_apple_languages(output: &str) -> Option<Locale> {
    let list = output.trim().strip_prefix('(')?.strip_suffix(')')?;
    list.split(',')
        .find_map(|item| Locale::environment(item.trim().trim_matches('"')))
}

#[cfg(target_os = "macos")]
fn read_preferred_language(command: &mut std::process::Command) -> Option<Locale> {
    use std::io::Read;
    use std::process::Stdio;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::child_process::configure_process_group(command);
    let mut child = command.spawn().ok()?;
    let status =
        match crate::child_process::wait_bounded(&mut child, std::time::Duration::from_millis(300))
        {
            Ok(Some(status)) => status,
            Ok(None) => return None,
            Err(_) => {
                crate::child_process::terminate_and_reap(&mut child);
                return None;
            }
        };
    if !status.success() {
        return None;
    }
    let mut output = String::new();
    child
        .stdout
        .take()?
        .take(8192)
        .read_to_string(&mut output)
        .ok()?;
    parse_apple_languages(&output)
}

fn preferred_language() -> Option<Locale> {
    #[cfg(target_os = "macos")]
    {
        read_preferred_language(std::process::Command::new("/usr/bin/defaults").args([
            "read",
            "-g",
            "AppleLanguages",
        ]))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

pub fn resolve(explicit: Option<Locale>) -> Locale {
    let env = std::env::var("HERDR_MCP_LANG").ok();
    let saved = preference_path()
        .ok()
        .and_then(|path| stored_preference(&path));
    let system = ["LC_ALL", "LC_MESSAGES", "LANG"].map(|key| std::env::var(key).ok());
    choose(
        explicit,
        env.as_deref(),
        saved.as_deref(),
        &system.each_ref().map(|v| v.as_deref()),
        preferred_language,
    )
}

pub fn save_preference(path: &Path, raw: &str) -> Result<(), String> {
    let mut value = match fs::read(path) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)
            .map_err(|e| format!("cannot read UI preference: {e}"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(format!("cannot read UI preference: {e}")),
    };
    let object = value
        .as_object_mut()
        .ok_or("UI preference must be a JSON object")?;
    if raw == "auto" {
        object.remove("lang");
    } else {
        let locale = Locale::explicit(raw).ok_or("unsupported language")?;
        // Legacy Bash accepts zh, not zh-CN.
        object.insert("lang".into(), locale.text("en", "zh", "ja").into());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(path, format!("{value}\n")).map_err(|e| format!("cannot write UI preference: {e}"))
}

pub fn help(section: HelpSection, locale: Locale) -> String {
    if locale == Locale::En {
        return match section {
            HelpSection::General => crate::cli::help(),
            HelpSection::Semantic => crate::cli::semantic_help(),
            HelpSection::Worker => crate::cli::worker_help(),
            HelpSection::Connector => crate::cli::connector_help(),
            HelpSection::Automation => crate::cli::automation_help(),
            HelpSection::Instance => crate::cli::instance_help(),
            HelpSection::Qualification => crate::cli::qualification_help(),
            HelpSection::Continuity => crate::cli::continuity_help(),
            HelpSection::Memory => crate::cli::memory_help(),
            HelpSection::WebChat => crate::cli::webchat_help(),
            HelpSection::Topic(topic) => crate::cli::topic_help(topic),
        }
        .to_owned();
    }

    match section {
        HelpSection::General => general_help(locale),
        HelpSection::Semantic => semantic_help(locale),
        HelpSection::Worker => worker_help(locale),
        HelpSection::Connector => connector_help(locale),
        HelpSection::Automation => automation_help(locale),
        HelpSection::Instance => instance_help(locale),
        HelpSection::Qualification => qualification_help(locale),
        HelpSection::Continuity => continuity_help(locale),
        HelpSection::Memory => memory_help(locale),
        HelpSection::WebChat => webchat_help(locale),
        HelpSection::Topic(topic) => topic_help(topic, locale),
    }
}

fn topic_help(topic: &str, l: Locale) -> String {
    let header = l.text("Command usage", "命令用法", "コマンド構文");
    format!(
        "Herdr MCP — {header} ({topic})\n\n{}",
        crate::cli::topic_help(topic)
    )
}

fn general_help(l: Locale) -> String {
    let mut out = String::new();
    out.push_str(l.text(
        "",
        "Herdr MCP 本机运行时\n\n",
        "Herdr MCP ネイティブランタイム\n\n",
    ));
    out.push_str(l.text("", "用户常用命令：\n", "ユーザー向けコマンド：\n"));
    out.push_str(
        "  herdr-mcp install\n  herdr-mcp status [--verbose|--json]\n  herdr-mcp doctor [--verbose|--json|--local]\n  herdr-mcp semantic <status|setup|remove> ...\n  herdr-mcp network repair\n  herdr-mcp permissions <status [--json]|grant|setup [--upgrade-broker]|verify>\n  herdr-mcp scan [--json] [--refresh] [--probe]\n  herdr-mcp agent-skill <status|sync>\n  herdr-mcp continuity <search|resume> ...\n  herdr-mcp agent <dispatch|status|inbox|ack|reclaim|gate|report> ...\n  herdr-mcp memory <resume|search> ...\n  herdr-mcp webchat <endpoints|resources|inspect|create|send|dispatch-status|stop|open|archive|archive-status|handoff> ...\n  herdr-mcp profile check --file <profile.json>\n  herdr-mcp instance list\n  herdr-mcp instance reap <name> --confirm\n  herdr-mcp qualification <lock|unlock|status>\n  herdr-mcp worker bootstrap\n  herdr-mcp worker pair [--ttl-seconds 600] [--name NAME] [--recover-device DEVICE_ID]\n  herdr-mcp worker enroll --on <machine> [--ttl-seconds 600] [--name NAME] [--recover-device DEVICE_ID] [--pairing-via-relay]\n  herdr-mcp worker connect <pairing-address> [--name NAME] [--pairing-via-relay]\n  herdr-mcp worker update\n  herdr-mcp device list\n  herdr-mcp connector list\n  herdr-mcp connector inspect <connector-id|approval-request-id> [--json]\n  herdr-mcp connector approve <approval-request-id>\n  herdr-mcp connector cancel <approval-request-id>\n  herdr-mcp connector prune-stale [--dry-run | --confirm] [--idle-days <days>]\n  herdr-mcp connector revoke <connector-id> --confirm\n  herdr-mcp connector client <create|list|inspect|rotate|revoke> ...\n  herdr-mcp automation create --name NAME --device <device-id-or-unique-name>\n  herdr-mcp automation list\n  herdr-mcp update [check [--manifest URL]|apply [--manifest URL] [--with-worker] [--force]|major-apply|major-rollback|cleanup-major-backup [--confirm]|repair|auto|status]\n",
    );
    out.push_str(l.text(
        "  herdr-mcp update cleanup-major-backup [--confirm]  Archive a major-upgrade backup; --confirm relinquishes an active rollback point\n  herdr-mcp update repair  Archive a newer incompatible update store\n",
        "  herdr-mcp update cleanup-major-backup [--confirm]  归档大版本备份；--confirm 表示放弃仍有效的回滚点\n  herdr-mcp update repair  归档版本过高的更新状态库\n",
        "  herdr-mcp update cleanup-major-backup [--confirm]  バックアップを保管し、--confirm 指定時は有効なロールバック先を放棄\n  herdr-mcp update repair  非互換の更新状態データベースを保管\n",
    ));
    out.push_str("  herdr-mcp extension standalone <install [--ref REF] [--path PATH]|status>\n  herdr-mcp rollback\n  herdr-mcp reinstall\n  herdr-mcp uninstall\n  herdr-mcp lang [auto|en|zh|ja]\n\n");
    out.push_str(l.text(
        "  --local prints a metadata-only snapshot (allow-listed processes, loopback ports, config file mtimes); never file contents, environment values or secrets\n\n",
        "  --local 只输出元数据快照（白名单进程、回环端口、配置文件 mtime）；绝不包含文件内容、环境变量值或凭据\n\n",
        "  --local はメタデータのみのスナップショットを出力します（許可リストのプロセス・ループバックポート・設定ファイル mtime）。ファイル内容・環境変数値・認証情報は含みません\n\n",
    ));
    out.push_str(l.text(
        "",
        "可在任意命令前使用 --lang <en|zh|ja> 临时覆盖语言；lang 命令保存偏好，auto 恢复系统语言自动探测。命令名、JSON 字段、状态码和错误码始终保持英文。\n\n",
        "任意のコマンドで --lang <en|zh|ja> を指定すると一時的に言語を上書きできます。lang コマンドは設定を保存し、auto はシステム言語の自動検出に戻します。コマンド名、JSON キー、状態コード、エラーコードは常に英語です。\n\n",
    ));
    out.push_str(l.text("", "同机 UAT 隔离：\n", "同一マシンでの UAT 分離：\n"));
    out.push_str(
        "  herdr-mcp --instance uat install\n  HERDR_MCP_INSTANCE=uat herdr-mcp doctor\n\n",
    );
    out.push_str(l.text("", "高级 / 内部命令：\n", "高度な操作 / 内部コマンド：\n"));
    out.push_str(
        "  herdr-mcp version [--json]\n  herdr-mcp mcp-stdio [--print-config]\n  herdr-mcp config [path|show|init [--edge-origin https://host]|set-edge-origin https://host]\n  herdr-mcp service <install [--adopt-node]|status|start|stop|restart|rollback|uninstall>\n  herdr-mcp service rollback --restore-split\n  herdr-mcp host run [--port PORT]\n  herdr-mcp host migrate [--dry-run | --execute [--force | --app] | --restore-bare | --restore-split]\n  herdr-mcp herdr-supervisor <install|status|enable|disable|start|stop|uninstall>\n  herdr-mcp link <status|run|install|uninstall>\n  herdr-mcp link cutover [--dry-run|--execute|--rollback]\n  herdr-mcp link seal [status|record --dual-uat|record --rollback-uat|adopt-existing-rust --ack --reason REASON|--dry-run|--execute]\n  herdr-mcp link migrate-runtime-control [--dry-run|--write-staging|--apply]\n  herdr-mcp browser-page <lifecycle|action> --params-json JSON\n  herdr-mcp browser-page unknown list [--limit N] [--json]\n  herdr-mcp tcc-broker <install [--force]|status|uninstall>\n  herdr-mcp native-host install [--user-data-dir PATH]...\n  herdr-mcp native-host <status|uninstall|rollback>\n  herdr-mcp native-host dev <enable [PATH]|disable>\n  herdr-mcp native-host use <store|standalone|dev> [--user-data-dir PATH]...\n  herdr-mcp extension-host [chrome-extension://.../]\n  herdr-mcp artifact import --url HTTPS_URL --path PROJECT_PATH [--sha256 HEX] [--capability-env NAME | --signed-url] [--overwrite] [--confirm-dirty] [--confirm-busy]\n  herdr-mcp dev [status]\n  herdr-mcp dev sync [--dry-run] [--allow-dirty]\n  herdr-mcp dev rollback\n  herdr-mcp candidate [--port PORT]  (default: 8873, or an explicit config.json runtime.port)\n",
    );
    out
}

fn semantic_help(l: Locale) -> String {
    format!(
        "Herdr MCP — {}\n\n{}\n\n  herdr-mcp semantic status [--json]\n  herdr-mcp semantic setup --name NAME [--protocol openai-chat] --url URL --model MODEL\n  herdr-mcp semantic remove <route-name>\n\n{}\n",
        l.text(
            "Semantic chat",
            "语义对话",
            "セマンティックチャット"
        ),
        l.text(
            "Optional openai-chat routes power Work Memory compaction, browser Goal Supervisor, Auto LLM judge, and handoff fallback summaries. Herdr keeps deterministic behavior without them.",
            "可选的 openai-chat 路由用于 Work Memory 摘要压缩、浏览器 Goal Supervisor、Auto LLM judge 与 handoff 摘要兜底；未配置时 Herdr 仍保持确定性行为。",
            "任意の openai-chat ルートは Work Memory 要約、ブラウザー Goal Supervisor、Auto LLM judge、handoff フォールバック要約に使われます。未設定でも Herdr の決定論的動作は維持されます。"
        ),
        l.text(
            "setup never accepts an API key on argv and requires --name, --url, and --model (protocol defaults to openai-chat). The key is read privately from a terminal, or one line from stdin for automation.",
            "setup 不接受命令行参数里的 API Key，需传入 --name、--url 与 --model（protocol 默认为 openai-chat）。Key 在交互终端隐藏读取，自动化场景可从 stdin 读取一行。",
            "setup は argv から API Key を受け取らず、--name、--url、--model が必要です（protocol の既定値は openai-chat）。Key は対話端末で非表示入力し、自動化では stdin の 1 行を使えます。"
        )
    )
}

fn worker_help(l: Locale) -> String {
    format!(
        "Herdr MCP — {}\n\n{}\n\n  herdr-mcp worker bootstrap\n  herdr-mcp worker update\n  herdr-mcp device list\n  herdr-mcp worker pair [--ttl-seconds 600] [--name NAME] [--recover-device DEVICE_ID]\n  herdr-mcp worker credential-repair prepare|apply|finalize\n  herdr-mcp worker connect <pairing-address> [--name NAME]\n  herdr-mcp device rename <name>\n  herdr-mcp device revoke <device-id> --confirm\n",
        l.text("", "设备 / Worker 管理", "デバイス / Worker 管理"),
        l.text(
            "",
            "bootstrap 仅用于创建首个 fleet；其他命令需要已注册设备。6 位配对码通过交互终端或 stdin 读取，绝不放进 argv。credential-repair 只传递校验值，设备 secret 不跨机器。",
            "bootstrap は最初の fleet の作成専用です。その他の操作には登録済みデバイスが必要です。6 桁コードは対話端末または stdin から読み取り、argv には含めません。credential-repair は検証値だけを渡し、デバイス secret を別マシンへ送信しません。",
        )
    )
}

fn connector_help(l: Locale) -> String {
    format!(
        "Herdr MCP — {}\n\n{}\n\n  herdr-mcp connector list [--all]\n  herdr-mcp connector inspect <connector-id|approval-request-id> [--json]\n  herdr-mcp connector client create --name NAME --redirect-uri HTTPS_URL [--redirect-uri HTTPS_URL ...] [--token-auth client_secret_post|client_secret_basic] [--json]\n  herdr-mcp connector client list [--all] [--json]\n  herdr-mcp connector client inspect <client-id> [--json]\n  herdr-mcp connector client rotate <client-id> --confirm [--json]\n  herdr-mcp connector client revoke <client-id> --confirm [--json]\n  herdr-mcp connector approve <approval-request-id>\n  herdr-mcp connector cancel <approval-request-id>\n  herdr-mcp connector revoke <connector-id> --confirm\n  herdr-mcp connector prune-stale [--dry-run | --confirm] [--idle-days <days>]\n  herdr-mcp connector revoke-client <client-id> --confirm\n  herdr-mcp connector label <connector-id> <platform-account> | <connector-id> --clear\n  herdr-mcp connector planner-control list | <approve|revoke> <request-id> --confirm\n  herdr-mcp connector webchat-control <allow|deny> <connector-id> <device-id> <endpoint-ref> <provider> [<account-ref>] --confirm\n  herdr-mcp connector webchat-control <allow-device|deny-device> <connector-id-or-platform-account> <device-id> --confirm\n  herdr-mcp connector page-assist <allow|deny> <connector-id> <device-id> <endpoint-ref> --confirm\n  herdr-mcp connector page-assist orphans [--device-id <device-id>]\n  herdr-mcp connector page-assist migrate --from <old-id> --to <new-id> [--confirm]\n",
        l.text("", "Connector 管理", "コネクター管理"),
        l.text(
            "",
            "这些命令需要已注册设备凭据。client create 仅注册受管 OAuth 2.0 客户端（密钥仅在 create/rotate 时显示一次），实际设备访问仍需人工审批；inspect 输出脱敏授权与 MCP 阶段诊断。审批码从终端/stdin 读取。--all 包含 revoked 审计记录；client revoke / revoke-client 会使该 OAuth client 的全部授权失效。page-assist allow 同时在转发时为该端点派生 provider `*` 的 webchat-control 授权，page-assist deny 会一并撤销。",
            "登録済みデバイスの認証情報が必要です。client create は管理対象 OAuth 2.0 クライアントの登録のみを行い（シークレットは create/rotate 時に一度だけ表示）、実際のアクセスには承認が必要です。inspect は秘匿情報を含まない認可・MCP 段階診断を表示します。承認コードは端末/stdin から読み取ります。--all は revoked の監査記録も含み、client revoke / revoke-client はその OAuth client の全認可を無効化します。page-assist allow は転送時にそのエンドポイントの provider `*` webchat-control 認可も派生し、deny で両方取り消します。",
        )
    )
}

fn automation_help(l: Locale) -> String {
    format!(
        "Herdr MCP — {}\n\n{}\n\n  herdr-mcp automation create --name NAME --device <device-id-or-unique-name>\n  herdr-mcp automation list\n  herdr-mcp automation rotate <client-id> --confirm\n  herdr-mcp automation revoke <client-id> --confirm\n",
        l.text("", "自动化身份管理", "自動化プリンシパル管理"),
        l.text(
            "",
            "需要已注册设备。create 必须明确指定名称和目标设备，secret 只显示一次；rotate 立即使旧 secret 失效，revoke 立即生效。",
            "登録済みデバイスが必要です。create では名前と対象デバイスを明示し、secret は一度だけ表示されます。rotate は旧 secret を即時無効化し、revoke も即時に反映されます。",
        )
    )
}

fn instance_help(l: Locale) -> String {
    format!(
        "Herdr MCP — {}\n\n{}\n\n  herdr-mcp instance list\n  herdr-mcp instance reap <name> --confirm\n",
        l.text("", "验证实例", "検証インスタンス"),
        l.text(
            "",
            "默认生产实例只读；只有通过 ownership 检查的命名验证实例可以被 reap。",
            "既定の本番インスタンスは読み取り専用です。ownership 検証を通過した名前付き検証インスタンスだけを reap できます。",
        )
    )
}

fn qualification_help(l: Locale) -> String {
    format!(
        "Herdr MCP — {}\n\n{}\n\n  herdr-mcp qualification lock\n  herdr-mcp qualification status\n  herdr-mcp qualification unlock\n",
        l.text("", "发布验收 generation lock", "リリース検証 generation lock"),
        l.text(
            "",
            "lock 在验收期间阻止自动更新和 runtime generation 替换；status 只读；unlock 恢复正常 generation 变化。",
            "lock は検証中の自動更新と runtime generation の置換を防ぎます。status は読み取り専用、unlock で通常の generation 変更に戻ります。",
        )
    )
}

fn continuity_help(l: Locale) -> String {
    format!(
        "Herdr MCP — {}\n\n  herdr-mcp continuity search <query> [--project-id ID] [--project-path PATH] [--workspace-id ID] [--limit N]\n  herdr-mcp continuity resume <continuity_id>\n\n{}\n",
        l.text("", "持久 Continuity", "永続 Continuity"),
        l.text(
            "",
            "search 只返回有界候选证据，不读取完整 journal。仅文本唯一仍是 confirmation_required；优先使用 project-path/repo identity 缩小范围。resume 按稳定 continuity_id 恢复权威 journal，随后仍需重新检查实时 workspace/Git/runtime。",
            "search は境界付きの候補証拠だけを返し、journal 全体は読みません。テキストだけの一意性は confirmation_required のままです。project-path/repo identity で範囲を絞ってください。resume は安定した continuity_id から権威ある journal を復元しますが、その後に現在の workspace/Git/runtime を再確認します。",
        )
    )
}

fn memory_help(l: Locale) -> String {
    format!(
        "Herdr MCP — {}\n\n  herdr-mcp memory resume <project_ref> <repo_id> <work_chain_id> [--max-turns N]\n  herdr-mcp memory search <project_ref> <repo_id> <work_chain_id> <query> [--limit N]\n\n{}\n",
        l.text("", "有界 Work Memory", "境界付き Work Memory"),
        l.text(
            "",
            "Work Memory 必须使用精确 partition tuple。优先使用已安全选择的 Continuity candidate 返回的 work_memory locator，不要猜测 partition id。",
            "Work Memory には正確な partition tuple が必要です。安全に選択した Continuity candidate が返す work_memory locator を使い、partition id を推測しないでください。",
        )
    )
}

fn webchat_help(l: Locale) -> String {
    format!(
        "Herdr MCP — {}\n\n  herdr-mcp webchat endpoints [--limit N]\n  herdr-mcp webchat resources [--endpoint-ref REF] [--provider PROVIDER] [--kind account|space|session] [--parent-ref REF] [--limit N]\n  herdr-mcp webchat inspect <resource_ref>\n  herdr-mcp webchat create ...\n  herdr-mcp webchat send ...\n  herdr-mcp webchat dispatch-status <dispatch_id>\n  herdr-mcp webchat dispatch-status --work-chain-id <work_chain_id>\n  herdr-mcp webchat stop <dispatch_id> [--expected-generation N] [--idempotency-key KEY]\n  herdr-mcp webchat open ...\n  herdr-mcp webchat archive ...\n  herdr-mcp webchat archive-status --session-ref REF --expected-generation N\n  herdr-mcp webchat handoff --continuity-id HC --source-url URL ...\n\n{}\n",
        l.text("", "受支持的本机 WebChat 控制", "サポート対象のローカル WebChat 操作"),
        l.text(
            "",
            "先按 endpoints → resources → inspect 发现能力。Ref 是 opaque，不得自行构造；mutation 必须使用观察到的 generation 和稳定 idempotency key。handoff 复用同一 continuity_id；prepared packet 不等于已发送，只有 delivery_state=applied 才表示浏览器交付已发生。不确定交付禁止盲目重试。",
            "まず endpoints → resources → inspect で能力を確認します。Ref は opaque であり自作せず、mutation には観測済み generation と安定した idempotency key を使います。handoff は同じ continuity_id を再利用します。prepared packet は送信完了を意味せず、delivery_state=applied の場合だけブラウザーへの配信済みです。不確実な配信を盲目的に再試行しないでください。",
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_and_environment_language_tags_are_normalized() {
        assert_eq!(Locale::explicit("en"), Some(Locale::En));
        assert_eq!(Locale::explicit("zh"), Some(Locale::ZhCn));
        assert_eq!(Locale::explicit("zh-CN"), Some(Locale::ZhCn));
        assert_eq!(Locale::explicit("ja"), Some(Locale::Ja));
        assert_eq!(Locale::explicit("de"), None);
        assert_eq!(Locale::environment("zh_CN.UTF-8"), Some(Locale::ZhCn));
        assert_eq!(Locale::environment("ja_JP.UTF-8"), Some(Locale::Ja));
        assert_eq!(Locale::environment("en_US.UTF-8"), Some(Locale::En));
        assert_eq!(Locale::environment("C"), Some(Locale::En));
        assert_eq!(Locale::environment("fr_FR.UTF-8"), None);
    }

    #[test]
    fn language_precedence_is_explicit_env_saved_system_preferred_then_english() {
        assert_eq!(
            choose(
                Some(Locale::Ja),
                Some("zh"),
                Some("en"),
                &[Some("zh_CN.UTF-8")],
                || Some(Locale::En),
            ),
            Locale::Ja,
        );
        assert_eq!(
            choose(None, Some("zh"), Some("ja"), &[Some("en_US.UTF-8")], || {
                Some(Locale::En)
            }),
            Locale::ZhCn,
        );
        assert_eq!(
            choose(None, None, Some("ja"), &[Some("zh_CN.UTF-8")], || {
                Some(Locale::En)
            }),
            Locale::Ja,
        );
        assert_eq!(
            choose(None, None, None, &[Some("zh_CN.UTF-8")], || Some(
                Locale::Ja
            )),
            Locale::ZhCn,
        );
        assert_eq!(
            choose(None, None, None, &[], || Some(Locale::Ja)),
            Locale::Ja
        );
        assert_eq!(choose(None, None, None, &[], || None), Locale::En);
        assert_eq!(
            choose(None, None, None, &[Some("fr_FR.UTF-8")], || {
                Some(Locale::Ja)
            }),
            Locale::En,
        );
    }

    #[test]
    fn saved_preference_preserves_other_ui_keys_and_auto_removes_only_language() {
        let thread_name = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .replace(':', "_");
        let path = std::env::temp_dir().join(format!(
            "herdr-mcp-locale-test-{}-{}.json",
            std::process::id(),
            thread_name
        ));
        fs::write(&path, r#"{"theme":"dark","lang":"en"}"#).unwrap();
        save_preference(&path, "ja").unwrap();
        let value: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["theme"], "dark");
        assert_eq!(value["lang"], "ja");

        save_preference(&path, "zh-CN").unwrap();
        let value: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["theme"], "dark");
        assert_eq!(value["lang"], "zh");

        save_preference(&path, "auto").unwrap();
        let value: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["theme"], "dark");
        assert!(value.get("lang").is_none());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn help_localizes_human_copy_without_translating_machine_syntax() {
        assert_eq!(help(HelpSection::General, Locale::En), crate::cli::help());
        let zh = help(HelpSection::General, Locale::ZhCn);
        let ja = help(HelpSection::General, Locale::Ja);
        assert!(zh.contains("用户常用命令"));
        assert!(ja.contains("ユーザー向けコマンド"));
        for text in [&zh, &ja] {
            assert!(text.contains("herdr-mcp continuity <search|resume>"));
            assert!(text.contains("herdr-mcp doctor [--verbose|--json|--local]"));
            assert!(text.contains("--local"));
            assert!(text.contains("herdr-mcp lang [auto|en|zh|ja]"));
            assert!(text.contains("HERDR_MCP_INSTANCE=uat"));
        }
        assert!(zh.contains("只输出元数据快照"));
        assert!(zh.contains("绝不包含文件内容、环境变量值或凭据"));
        assert!(ja.contains("メタデータのみのスナップショット"));
        assert!(ja.contains("ファイル内容・環境変数値・認証情報は含みません"));
        let zh_semantic = help(HelpSection::Semantic, Locale::ZhCn);
        assert!(zh_semantic.contains("openai-chat"));
        assert!(zh_semantic.contains("herdr-mcp semantic setup"));
        let ja_webchat = help(HelpSection::WebChat, Locale::Ja);
        assert!(ja_webchat.contains("delivery_state=applied"));
        assert!(ja_webchat.contains("idempotency key"));
        assert!(ja_webchat.contains("herdr-mcp webchat dispatch-status"));
        assert!(ja_webchat.contains("herdr-mcp webchat stop <dispatch_id>"));
        let zh_webchat = help(HelpSection::WebChat, Locale::ZhCn);
        assert!(zh_webchat.contains("herdr-mcp webchat stop <dispatch_id>"));
        assert!(zh.contains(
            "herdr-mcp webchat <endpoints|resources|inspect|create|send|dispatch-status|stop|open|archive|archive-status|handoff>"
        ));
        assert!(ja.contains(
            "herdr-mcp webchat <endpoints|resources|inspect|create|send|dispatch-status|stop|open|archive|archive-status|handoff>"
        ));
        for section_locale in [Locale::En, Locale::ZhCn, Locale::Ja] {
            let conn_help = help(HelpSection::Connector, section_locale);
            assert!(conn_help.contains("herdr-mcp connector client create"));
            assert!(
                conn_help
                    .contains("herdr-mcp connector inspect <connector-id|approval-request-id>")
            );
        }
    }

    #[test]
    fn apple_language_parser_accepts_supported_tags_only() {
        assert_eq!(
            parse_apple_languages("(\"ja-JP\", \"en-US\")"),
            Some(Locale::Ja)
        );
        assert_eq!(
            parse_apple_languages("(zh-Hans, en-US)"),
            Some(Locale::ZhCn)
        );
        assert_eq!(parse_apple_languages("(fr-FR, de-DE)"), None);
        assert_eq!(parse_apple_languages("missing domain AppleLanguages"), None);
    }
}
