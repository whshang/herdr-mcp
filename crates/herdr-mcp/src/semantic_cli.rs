use crate::cli::SemanticCommand;
use crate::config::{Config, SemanticRouteConfig};
use crate::locale::Locale;
use crate::paths::RuntimePaths;
use serde_json::json;
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;

pub(crate) fn run(command: SemanticCommand, language: Locale) -> Result<ExitCode, String> {
    match command {
        SemanticCommand::Status { json } => run_status(language, json),
        SemanticCommand::Setup {
            name,
            protocol,
            url,
            model,
        } => run_setup(language, name, protocol, url, model),
        SemanticCommand::Remove { name } => run_remove(language, &name),
    }
}

pub(crate) fn print_install_hint(paths: &RuntimePaths, language: Locale) {
    if paths.instance.is_named() {
        return;
    }
    let Ok(config) = Config::load_for_instance(&paths.config_file, &paths.instance) else {
        return;
    };
    if !config.semantic.routes.is_empty() {
        return;
    }

    eprintln!();
    eprintln!(
        "{}",
        language.text(
            "Optional: add an openai-chat semantic route for Work Memory compaction and browser summaries.",
            "可选：配置 openai-chat semantic route，可用于 Work Memory 摘要压缩和浏览器摘要。",
            "任意：openai-chat semantic route を追加すると、Work Memory 要約やブラウザー要約に利用できます。"
        )
    );
    eprintln!("  herdr-mcp semantic setup --name <NAME> --url <URL> --model <MODEL>");
    eprintln!(
        "{}",
        language.text(
            "Skip this safely if you do not need semantic chat acceleration.",
            "暂时不需要语义能力可以直接跳过，不影响 Herdr 核心功能。",
            "セマンティック機能が不要なら安全にスキップできます。Herdr の基本機能には影響しません。"
        )
    );
}

fn run_status(language: Locale, as_json: bool) -> Result<ExitCode, String> {
    let paths = RuntimePaths::discover()?;
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let capability = crate::semantic::SemanticService::from_config().capability_json();
    let routes = config
        .semantic
        .routes
        .iter()
        .map(|route| {
            let retired = route.is_retired_protocol();
            json!({
                "name": route.name,
                "protocol": route.protocol,
                "url": route.url,
                "model": route.model,
                "credential": if route.api_key.is_some() { "configured" } else { "missing" },
                "status": if retired { "retired" } else { "active" },
                "retired": retired,
            })
        })
        .collect::<Vec<_>>();

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "ok": true,
                "config": paths.config_file,
                "routes": routes,
                "capability": capability,
                "policy": "advisory_only",
            }))
            .map_err(|error| format!("cannot render semantic status: {error}"))?
        );
        return Ok(ExitCode::SUCCESS);
    }

    let configured = capability["chat_available"].as_bool().unwrap_or(false);
    let degraded = capability["provider_state"].as_str() == Some("degraded");
    println!(
        "{}: {}",
        language.text("Semantic chat", "语义对话", "セマンティックチャット"),
        if !configured {
            language.text(
                "optional / not configured",
                "可选 / 未配置",
                "任意 / 未設定",
            )
        } else if degraded {
            language.text("degraded", "降级", "DEGRADED")
        } else {
            language.text("ready", "就绪", "READY")
        }
    );
    println!(
        "{}: {}",
        language.text("Policy", "策略", "ポリシー"),
        language.text(
            "advisory only; deterministic checks remain authoritative",
            "仅辅助判断；确定性检查仍保持权威",
            "補助判断のみ。決定論的チェックが引き続き権威"
        )
    );
    println!(
        "{}: {}",
        language.text("Chat routes", "Chat 能力", "Chat 利用可否"),
        if configured {
            language.text("available", "可用", "利用可能")
        } else {
            language.text("not configured", "未配置", "未設定")
        }
    );

    if config.semantic.routes.is_empty() {
        println!(
            "{}",
            language.text(
                "No local routes. Run herdr-mcp semantic setup --name NAME --url URL --model MODEL to add an openai-chat route.",
                "没有本机 route。运行 herdr-mcp semantic setup --name NAME --url URL --model MODEL 可添加 openai-chat 路由。",
                "ローカル route はありません。herdr-mcp semantic setup --name NAME --url URL --model MODEL で openai-chat ルートを追加できます。"
            )
        );
    } else {
        println!(
            "{}",
            language.text("Local routes:", "本机 routes：", "ローカル routes:")
        );
        for route in &config.semantic.routes {
            let retired_tag = if route.is_retired_protocol() {
                " [retired]"
            } else {
                ""
            };
            println!(
                "  {} · {} · {} · {}{}",
                route.name,
                route.protocol,
                route.model.as_deref().unwrap_or("model missing"),
                route.url.as_deref().unwrap_or("URL missing"),
                retired_tag,
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn run_setup(
    language: Locale,
    name: Option<String>,
    protocol: Option<String>,
    url: Option<String>,
    model: Option<String>,
) -> Result<ExitCode, String> {
    let (name, protocol, url, model) = resolve_setup_route(name, protocol, url, model)?;

    eprintln!(
        "{}",
        language.text(
            "Semantic route setup (openai-chat).",
            "配置 semantic route（openai-chat）。",
            "Semantic route を設定します（openai-chat）。"
        )
    );
    eprintln!("  name: {name}");
    eprintln!("  protocol: {protocol}");
    eprintln!("  url: {url}");
    eprintln!("  model: {model}");

    let precheck_route = SemanticRouteConfig {
        name: name.clone(),
        protocol: protocol.clone(),
        url: Some(url.clone()),
        model: Some(model.clone()),
        api_key: Some("placeholder".to_owned()),
        max_requests_per_second: None,
        max_tokens_per_second: None,
    };
    validate_route_shape(&precheck_route)?;

    let api_key = read_secret(language.text(
        "API key (hidden): ",
        "API Key（隐藏输入）：",
        "API Key（非表示入力）：",
    ))?;
    if api_key.trim().is_empty() {
        return Err("API key cannot be empty".to_owned());
    }

    let route = SemanticRouteConfig {
        name: name.clone(),
        protocol: protocol.clone(),
        url: Some(url),
        model: Some(model),
        api_key: Some(api_key),
        max_requests_per_second: None,
        max_tokens_per_second: None,
    };
    validate_route_shape(&route)?;

    let paths = RuntimePaths::discover()?;
    let mut config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    upsert_route(&mut config, route);
    config.save(&paths.config_file)?;

    println!(
        "{}",
        language.text(
            "Semantic route saved.",
            "Semantic route 已保存。",
            "Semantic route を保存しました。"
        )
    );
    println!("  {name} · {protocol}");
    println!("  herdr-mcp semantic status");
    Ok(ExitCode::SUCCESS)
}

fn resolve_setup_route(
    name: Option<String>,
    protocol: Option<String>,
    url: Option<String>,
    model: Option<String>,
) -> Result<(String, String, String, String), String> {
    match (name, protocol, url, model) {
        (Some(name), protocol, Some(url), Some(model)) => {
            Ok((name, protocol.unwrap_or_else(|| "openai-chat".to_owned()), url, model))
        }
        _ => Err(
            "semantic setup requires --name, --url, and --model (with optional --protocol openai-chat)"
                .to_owned(),
        ),
    }
}

fn run_remove(language: Locale, name: &str) -> Result<ExitCode, String> {
    let paths = RuntimePaths::discover()?;
    let mut config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let before = config.semantic.routes.len();
    config.semantic.routes.retain(|route| route.name != name);
    if config.semantic.routes.len() == before {
        return Err(format!("semantic route '{name}' was not found"));
    }
    config.save(&paths.config_file)?;
    println!(
        "{}",
        language.text(
            "Semantic route removed.",
            "Semantic route 已移除。",
            "Semantic route を削除しました。"
        )
    );
    println!("  {name}");
    Ok(ExitCode::SUCCESS)
}

fn validate_route_shape(route: &SemanticRouteConfig) -> Result<(), String> {
    if route.name.is_empty()
        || route.name.len() > 64
        || !route
            .name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err("semantic route name must use only letters, digits, '_' or '-'".to_owned());
    }
    if matches!(route.protocol.as_str(), "decision" | "decision-vercel") {
        return Err(
            "typed decision protocols (decision, decision-vercel) have been retired; use openai-chat"
                .to_owned(),
        );
    }
    if route.protocol != "openai-chat" {
        return Err("semantic protocol must be openai-chat".to_owned());
    }

    let url = route.url.as_deref().unwrap_or_default();
    let parsed = url::Url::parse(url).map_err(|error| format!("invalid semantic URL: {error}"))?;
    let secure = parsed.scheme() == "https";
    let loopback = parsed.scheme() == "http"
        && parsed
            .host_str()
            .is_some_and(|host| matches!(host, "127.0.0.1" | "::1" | "localhost"));
    if (!secure && !loopback)
        || parsed.host_str().is_none()
        || parsed.username() != ""
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(
            "semantic URL must be HTTPS (or loopback HTTP) without credentials, query, or fragment"
                .to_owned(),
        );
    }
    if route
        .model
        .as_deref()
        .is_none_or(|value| value.trim().is_empty())
    {
        return Err("semantic model cannot be empty".to_owned());
    }
    Ok(())
}

fn upsert_route(config: &mut Config, route: SemanticRouteConfig) {
    if let Some(existing) = config
        .semantic
        .routes
        .iter_mut()
        .find(|existing| existing.name == route.name)
    {
        *existing = route;
    } else {
        config.semantic.routes.push(route);
    }
}

fn read_secret(prompt: &str) -> Result<String, String> {
    if !io::stdin().is_terminal() {
        let mut line = String::new();
        io::stdin()
            .read_line(&mut line)
            .map_err(|error| format!("cannot read API key from stdin: {error}"))?;
        return Ok(line.trim_end_matches(&['\r', '\n'][..]).to_owned());
    }
    read_secret_terminal(prompt)
}

#[cfg(unix)]
fn read_secret_terminal(prompt: &str) -> Result<String, String> {
    use std::os::fd::AsRawFd;

    let stdin = io::stdin();
    let fd = stdin.as_raw_fd();
    let mut original = unsafe { std::mem::zeroed::<libc::termios>() };
    if unsafe { libc::tcgetattr(fd, &mut original) } != 0 {
        return Err("cannot read terminal settings for hidden API key input".to_owned());
    }
    let mut hidden = original;
    hidden.c_lflag &= !libc::ECHO;
    eprint!("{prompt}");
    io::stderr().flush().map_err(|error| error.to_string())?;
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &hidden) } != 0 {
        return Err("cannot disable terminal echo for API key input".to_owned());
    }

    let mut line = String::new();
    let read_result = stdin
        .read_line(&mut line)
        .map_err(|error| format!("cannot read API key: {error}"));
    let restore_result = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &original) };
    eprintln!();
    if restore_result != 0 {
        return Err("cannot restore terminal echo after API key input".to_owned());
    }
    read_result?;
    Ok(line.trim_end_matches(&['\r', '\n'][..]).to_owned())
}

#[cfg(windows)]
fn read_secret_terminal(prompt: &str) -> Result<String, String> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
    };

    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err("cannot access console for hidden API key input".to_owned());
    }

    let mut original = 0u32;
    if unsafe { GetConsoleMode(handle, &mut original) } == 0 {
        return Err("cannot read console settings for hidden API key input".to_owned());
    }
    eprint!("{prompt}");
    io::stderr().flush().map_err(|error| error.to_string())?;
    if unsafe { SetConsoleMode(handle, original & !ENABLE_ECHO_INPUT) } == 0 {
        return Err("cannot disable console echo for API key input".to_owned());
    }

    let mut line = String::new();
    let read_result = io::stdin()
        .read_line(&mut line)
        .map_err(|error| format!("cannot read API key: {error}"));
    let restore_result = unsafe { SetConsoleMode(handle, original) };
    eprintln!();
    if restore_result == 0 {
        return Err("cannot restore console echo after API key input".to_owned());
    }
    read_result?;
    Ok(line.trim_end_matches(&['\r', '\n'][..]).to_owned())
}

#[cfg(not(any(unix, windows)))]
fn read_secret_terminal(_prompt: &str) -> Result<String, String> {
    Err(
        "hidden API key input is unsupported on this platform; provide one line on stdin"
            .to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_route_upsert_and_remove_preserve_other_config() {
        let mut config = Config::default();
        let route = SemanticRouteConfig {
            name: "chat-a".to_owned(),
            protocol: "openai-chat".to_owned(),
            url: Some("https://example.com/v1/chat/completions".to_owned()),
            model: Some("model-a".to_owned()),
            api_key: Some("secret".to_owned()),
            max_requests_per_second: None,
            max_tokens_per_second: None,
        };
        upsert_route(&mut config, route.clone());
        assert_eq!(config.semantic.routes, vec![route.clone()]);

        let replacement = SemanticRouteConfig {
            model: Some("model-b".to_owned()),
            ..route
        };
        upsert_route(&mut config, replacement.clone());
        assert_eq!(config.semantic.routes, vec![replacement]);

        config
            .semantic
            .routes
            .retain(|route| route.name != "chat-a");
        assert!(config.semantic.routes.is_empty());
        assert_eq!(config.runtime_port, crate::config::DEFAULT_RUNTIME_PORT);

        assert!(resolve_setup_route(None, None, None, None).is_err());
        assert!(resolve_setup_route(None, Some("openai-chat".to_owned()), None, None).is_err());
        assert_eq!(
            resolve_setup_route(
                Some("custom".to_owned()),
                None,
                Some("https://example.com/v1/chat/completions".to_owned()),
                Some("model-c".to_owned()),
            )
            .unwrap(),
            (
                "custom".to_owned(),
                "openai-chat".to_owned(),
                "https://example.com/v1/chat/completions".to_owned(),
                "model-c".to_owned(),
            )
        );

        let retired = SemanticRouteConfig {
            name: "legacy".to_owned(),
            protocol: "decision".to_owned(),
            url: Some("https://example.com/v1/systemone".to_owned()),
            model: Some("jev-latest".to_owned()),
            api_key: Some("secret".to_owned()),
            max_requests_per_second: None,
            max_tokens_per_second: None,
        };
        assert!(validate_route_shape(&retired).is_err());
    }
}
