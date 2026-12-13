use crate::capability_inventory::Evidence;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

pub const PROBE_ADAPTER_VERSION: u32 = 2;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_PROBE_OUTPUT_BYTES: usize = 32 * 1024;
const MAX_HERDR_START_KINDS: usize = 256;
const MAX_PI_SETTINGS_BYTES: u64 = 64 * 1024;
const MAX_PI_SESSION_BYTES: u64 = 128 * 1024;
const SAFE_ENV_KEYS: &[&str] = &["PATH", "LANG", "LC_ALL", "TMPDIR"];
static PROBE_SEQUENCE: AtomicU64 = AtomicU64::new(1);
const SAFE_SELF_DESCRIPTION_AGENTS: &[&str] = &[
    "agy", "claude", "codex", "droid", "grok", "kilo", "opencode", "pi",
];

struct ProbeHomeGuard {
    path: PathBuf,
}

impl Drop for ProbeHomeGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug)]
struct CommandOutput {
    success: bool,
    timed_out: bool,
    stdout: String,
    stderr: String,
}

pub fn version_probe(agent: &str, path: &Path, observed_at_ms: i64) -> Option<Evidence<String>> {
    if !safe_self_description_agent(agent) {
        return None;
    }
    let output = run_bounded(path, &[OsStr::new("--version")], COMMAND_TIMEOUT).ok()?;
    let mut evidence = version_evidence(output, observed_at_ms)?;
    evidence.detail = binary_identity(path)
        .ok()
        .map(|value| format!("binary_identity={value}"));
    Some(evidence)
}

pub fn binary_identity(path: &Path) -> Result<String, String> {
    let canonical = std::fs::canonicalize(path).map_err(|error| {
        format!(
            "cannot resolve capability binary {}: {error}",
            path.display()
        )
    })?;
    let metadata = std::fs::metadata(&canonical).map_err(|error| {
        format!(
            "cannot inspect capability binary {}: {error}",
            canonical.display()
        )
    })?;
    let modified_ns = metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
        .map(|value| value.as_nanos())
        .unwrap_or_default();
    let mut digest = Sha256::new();
    digest.update(b"herdr-capability-binary-identity-v1\0");
    digest.update(canonical.as_os_str().as_encoded_bytes());
    digest.update(b"\0");
    digest.update(metadata.len().to_le_bytes());
    digest.update(modified_ns.to_le_bytes());
    Ok(format!("sha256:{:x}", digest.finalize()))
}

fn version_evidence(output: CommandOutput, observed_at_ms: i64) -> Option<Evidence<String>> {
    if output.timed_out {
        return None;
    }
    let value =
        first_nonempty_line(&output.stdout).or_else(|| first_nonempty_line(&output.stderr))?;
    Some(Evidence {
        value,
        source: "cli_version_probe".to_owned(),
        authority: if output.success {
            "reported".to_owned()
        } else {
            "reported_nonzero_exit".to_owned()
        },
        observed_at_ms,
        detail: None,
    })
}

#[derive(Debug, Default)]
pub struct DeepProbeResult {
    pub supports_code_edit: Option<Evidence<bool>>,
    pub supports_shell: Option<Evidence<bool>>,
    pub can_run_headless: Option<Evidence<bool>>,
}

pub fn deep_probe(agent: &str, path: &Path, observed_at_ms: i64) -> DeepProbeResult {
    if !safe_self_description_agent(agent) {
        return DeepProbeResult::default();
    }
    let Ok(output) = run_bounded(path, &[OsStr::new("--help")], COMMAND_TIMEOUT) else {
        return DeepProbeResult::default();
    };
    if output.timed_out {
        return DeepProbeResult::default();
    }
    let text = format!("{}\n{}", output.stdout, output.stderr).to_lowercase();
    let headless = [
        "non-interactive",
        "noninteractive",
        "headless",
        "run non-interactively",
    ]
    .into_iter()
    .find(|needle| text.contains(needle))
    .map(|needle| {
        reported_bool(
            "cli_help_probe",
            observed_at_ms,
            format!("help advertises '{needle}'"),
        )
    });

    let (supports_code_edit, supports_shell) = match agent {
        "pi" => {
            let code_edit = text.contains("edit       - edit files with find/replace")
                && text.contains("write      - write files (creates/overwrites)");
            let shell = text.contains("bash       - execute bash commands");
            (
                code_edit.then(|| {
                    reported_bool(
                        "pi_cli_help_probe",
                        observed_at_ms,
                        "Pi help lists built-in edit and write file tools".to_owned(),
                    )
                }),
                shell.then(|| {
                    reported_bool(
                        "pi_cli_help_probe",
                        observed_at_ms,
                        "Pi help lists built-in bash command tool".to_owned(),
                    )
                }),
            )
        }
        _ => (None, None),
    };

    DeepProbeResult {
        supports_code_edit,
        supports_shell,
        can_run_headless: headless,
    }
}

fn reported_bool(source: &str, observed_at_ms: i64, detail: String) -> Evidence<bool> {
    Evidence {
        value: true,
        source: source.to_owned(),
        authority: "reported".to_owned(),
        observed_at_ms,
        detail: Some(detail),
    }
}

pub(crate) fn is_supported_agent_kind(agent: &str) -> bool {
    SAFE_SELF_DESCRIPTION_AGENTS.contains(&agent)
}

fn safe_self_description_agent(agent: &str) -> bool {
    is_supported_agent_kind(agent)
}

#[derive(Debug, Default)]
pub struct PiModelEvidence {
    pub provider: Option<Evidence<String>>,
    pub model: Option<Evidence<String>>,
    pub profile: Option<Evidence<String>>,
}

pub fn pi_default_model_evidence(observed_at_ms: i64) -> PiModelEvidence {
    let Some(agent_dir) = pi_agent_dir() else {
        return PiModelEvidence::default();
    };
    let primary = agent_dir.join("settings.json");
    let path = if primary.is_file() {
        primary
    } else {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return PiModelEvidence::default();
        };
        let legacy = home.join(".pi").join("settings.json");
        if !legacy.is_file() {
            return PiModelEvidence::default();
        }
        legacy
    };
    let Some(value) = read_small_json(&path, MAX_PI_SETTINGS_BYTES) else {
        return PiModelEvidence::default();
    };
    PiModelEvidence {
        provider: evidence_string(
            &value,
            "defaultProvider",
            "pi_settings",
            "configured",
            observed_at_ms,
        ),
        model: evidence_string(
            &value,
            "defaultModel",
            "pi_settings",
            "configured",
            observed_at_ms,
        ),
        profile: evidence_string(
            &value,
            "defaultThinkingLevel",
            "pi_settings",
            "configured",
            observed_at_ms,
        ),
    }
}

pub fn pi_live_model_evidence(session_value: &str, observed_at_ms: i64) -> PiModelEvidence {
    let path = Path::new(session_value);
    let Some(root) = pi_agent_dir().map(|dir| dir.join("sessions")) else {
        return PiModelEvidence::default();
    };
    let (Ok(root), Ok(path)) = (std::fs::canonicalize(root), std::fs::canonicalize(path)) else {
        return PiModelEvidence::default();
    };
    if !path.starts_with(&root) || !path.is_file() {
        return PiModelEvidence::default();
    }
    let Ok(file) = std::fs::File::open(path) else {
        return PiModelEvidence::default();
    };
    let mut text = String::new();
    if file
        .take(MAX_PI_SESSION_BYTES)
        .read_to_string(&mut text)
        .is_err()
    {
        return PiModelEvidence::default();
    }
    let mut provider = None;
    let mut model = None;
    for line in text.lines().take(128) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        provider = provider.or_else(|| {
            evidence_string(&value, "provider", "pi_session", "observed", observed_at_ms)
        });
        model = model.or_else(|| {
            evidence_string(&value, "model", "pi_session", "observed", observed_at_ms).or_else(
                || evidence_string(&value, "modelId", "pi_session", "observed", observed_at_ms),
            )
        });
        if provider.is_some() && model.is_some() {
            break;
        }
    }
    PiModelEvidence {
        provider,
        model,
        profile: None,
    }
}

/// Bound on the persisted alias list so an arbitrary catalog cannot bloat a
/// refusal payload. Real catalogs (~300 today) sit far below it; the bound
/// exists so a degenerate `pi --list-models` output cannot grow a refusal
/// without limit (S5 review P2: raise alongside the real catalog, never
/// shrink below it).
const MAX_PI_MODEL_ALIASES: usize = 4096;

/// Bound on the captured `pi --list-models` table. The capture file is
/// size-guarded so a runaway pi cannot fill the temp filesystem; the parser
/// keeps only alias rows anyway.
const PI_LIST_MODELS_MAX_BYTES: u64 = 1_048_576;

/// Bound on the `pi --list-models` subprocess: a hung or interactive pi must
/// never stall a dispatch, and its output is a fixed table.
const PI_LIST_MODELS_TIMEOUT: Duration = Duration::from_secs(3);

/// Obtainable pi model aliases from **pi's own registry** (`pi --list-models`).
///
/// The provider catalog cache (`models-store.json`) is a partial fetch cache,
/// not pi's model registry: it omits built-in providers (anthropic) and
/// user-configured ones (magpie, ...), and it can list providers whose API key
/// pi does not have. Trusting it reported `validated: true` for models pi
/// cannot run while refusing the models the operator actually uses (S5 review
/// P1-1). Only the registry pi itself resolves is authoritative, so
/// `validated: true` can only ever name a model `pi --list-models` lists.
///
/// Returns `None` when no runnable pi/list is obtainable (missing binary,
/// non-zero exit, timeout, empty output): callers then report
/// `validated: false` instead of guessing. `HERDR_PI_BIN` selects the binary
/// (tests, development). Without it, resolution uses
/// `exec_sessions::enriched_exec_path()` rather than the bare inherited
/// `PATH`: the production launchd PATH omits the user tool directories
/// (`~/.npm-global/bin`, mise shims, ...) where pi actually installs (S5
/// review P1-A). The list itself is obtained under the service process's
/// environment, so a model pi exposes only inside an interactive shell's
/// extra env vars may legitimately be absent here.
pub fn pi_model_aliases() -> Option<Vec<String>> {
    let bin = std::env::var_os("HERDR_PI_BIN")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("pi"));
    let output = run_bounded_pi_list_models(&bin)?;
    pi_model_aliases_from_list(&output)
}

/// Run `pi --list-models` with a hard bound and capture stdout only.
///
/// Output goes to a private temp file, not a pipe: a child that writes past
/// pipe capacity must not deadlock against a parent that waits for exit
/// before reading, and a descendant inheriting the write end must not keep
/// an EOF wait alive past the deadline (S5 review P1-1). The file read is
/// size-bounded and happens only after the child is reaped.
fn run_bounded_pi_list_models(bin: &Path) -> Option<String> {
    let capture = std::env::temp_dir().join(format!(
        "herdr-mcp-pi-models-{}-{}.out",
        std::process::id(),
        PROBE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let capture_file = std::fs::File::create(&capture).ok()?;
    // Explicit PATH resolves `pi` and is inherited by the child: the service
    // PATH alone would not find ~/.npm-global/bin/pi.
    let enriched_path = crate::exec_sessions::enriched_exec_path();
    let mut child = std::process::Command::new(bin)
        .arg("--list-models")
        .env("PATH", &enriched_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(capture_file))
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let started = std::time::Instant::now();
    let success = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if started.elapsed() < PI_LIST_MODELS_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    let text = std::fs::metadata(&capture)
        .ok()
        .filter(|meta| meta.len() <= PI_LIST_MODELS_MAX_BYTES)
        .and_then(|_| std::fs::read_to_string(&capture).ok());
    let _ = std::fs::remove_file(&capture);
    let text = text?;
    (success && !text.trim().is_empty()).then_some(text)
}

/// Parse the `pi --list-models` table: header line, then
/// `provider  model  context  max-out  thinking  images`. Columns beyond the
/// second are ignored, so a wider or narrower table stays parseable; a row
/// without two bounded segments is skipped.
fn pi_model_aliases_from_list(text: &str) -> Option<Vec<String>> {
    let mut aliases: Vec<String> = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(provider), Some(model)) = (fields.next(), fields.next()) else {
            continue;
        };
        if provider == "provider" && model == "model" {
            continue;
        }
        if !valid_model_segment(provider) || !valid_model_segment(model) {
            continue;
        }
        let alias = format!("{provider}/{model}");
        if !aliases.contains(&alias) {
            aliases.push(alias);
        }
        if aliases.len() >= MAX_PI_MODEL_ALIASES {
            break;
        }
    }
    (!aliases.is_empty()).then_some(aliases)
}

/// One alias segment: bounded, printable, no whitespace/control characters.
fn valid_model_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 128
        && segment
            .chars()
            .all(|ch| !ch.is_control() && !ch.is_whitespace())
}

fn pi_agent_dir() -> Option<PathBuf> {
    std::env::var_os("PI_CODING_AGENT_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|home| home.join(".pi").join("agent"))
        })
}

fn read_small_json(path: &Path, max_bytes: u64) -> Option<Value> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() || metadata.len() > max_bytes {
        return None;
    }
    serde_json::from_reader(std::fs::File::open(path).ok()?).ok()
}

fn evidence_string(
    value: &Value,
    key: &str,
    source: &str,
    authority: &str,
    observed_at_ms: i64,
) -> Option<Evidence<String>> {
    let value = value.get(key)?.as_str()?.trim();
    if value.is_empty()
        || value.len() > 128
        || !value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '/' | ':'))
    {
        return None;
    }
    Some(Evidence {
        value: value.to_owned(),
        source: source.to_owned(),
        authority: authority.to_owned(),
        observed_at_ms,
        detail: None,
    })
}

pub fn find_executable(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    find_executable_in_path(name, &path)
}

pub fn herdr_declared_start_kinds() -> Result<Vec<String>, String> {
    let herdr = find_executable("herdr")
        .ok_or_else(|| "Herdr CLI is not available on PATH for start-kind discovery".to_owned())?;
    let output = run_bounded(
        &herdr,
        &[
            OsStr::new("agent"),
            OsStr::new("start"),
            OsStr::new("--help"),
        ],
        COMMAND_TIMEOUT,
    )?;
    if output.timed_out {
        return Err("Herdr start-kind discovery timed out".to_owned());
    }
    if !output.success {
        return Err("Herdr start-kind discovery exited unsuccessfully".to_owned());
    }
    parse_herdr_start_kinds(&format!("{}\n{}", output.stdout, output.stderr))
}

fn parse_herdr_start_kinds(text: &str) -> Result<Vec<String>, String> {
    let marker = "[possible values:";
    let start = text
        .find(marker)
        .ok_or_else(|| "Herdr agent start help did not expose possible values".to_owned())?;
    let rest = &text[start + marker.len()..];
    let end = rest.find(']').ok_or_else(|| {
        "Herdr agent start help has an unterminated possible-values list".to_owned()
    })?;
    let mut kinds = rest[..end]
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    kinds.sort();
    kinds.dedup();
    if kinds.is_empty() || kinds.len() > MAX_HERDR_START_KINDS {
        return Err(format!(
            "Herdr agent start help exposed {} possible values; expected 1..={MAX_HERDR_START_KINDS}",
            kinds.len()
        ));
    }
    if kinds.iter().any(|kind| {
        kind.len() > 64
            || !kind.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
            })
    }) {
        return Err("Herdr agent start help exposed an invalid agent kind".to_owned());
    }
    Ok(kinds)
}

fn find_executable_in_path(name: &str, path: &OsStr) -> Option<PathBuf> {
    if name.contains(std::path::MAIN_SEPARATOR) {
        return None;
    }
    for dir in std::env::split_paths(path) {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn fingerprint(
    agent: &str,
    manifest: &Value,
    binary: Option<&Path>,
    herdr_startable: Option<bool>,
) -> Result<String, String> {
    let mut digest = Sha256::new();
    digest.update(b"herdr-capability-fingerprint-v1\0");
    digest.update(agent.as_bytes());
    digest.update(b"\0");
    for key in ["active_version", "source", "source_kind"] {
        if let Some(value) = manifest.get(key).and_then(Value::as_str) {
            digest.update(key.as_bytes());
            digest.update(b"=");
            digest.update(value.as_bytes());
            digest.update(b"\0");
        }
    }
    digest.update(b"herdr_startable=");
    digest.update(match herdr_startable {
        Some(true) => b"true".as_slice(),
        Some(false) => b"false".as_slice(),
        None => b"unknown".as_slice(),
    });
    digest.update(b"\0");
    digest.update(PROBE_ADAPTER_VERSION.to_le_bytes());
    if agent == "pi" {
        let configured = pi_default_model_evidence(0);
        for (key, evidence) in [
            ("provider", configured.provider.as_ref()),
            ("model", configured.model.as_ref()),
            ("profile", configured.profile.as_ref()),
        ] {
            if let Some(evidence) = evidence {
                digest.update(key.as_bytes());
                digest.update(b"=");
                digest.update(evidence.value.as_bytes());
                digest.update(b"\0");
            }
        }
    }
    if let Some(binary) = binary {
        digest.update(binary.as_os_str().as_encoded_bytes());
        let metadata = std::fs::metadata(binary).map_err(|error| {
            format!(
                "cannot inspect capability binary {}: {error}",
                binary.display()
            )
        })?;
        digest.update(metadata.len().to_le_bytes());
        if let Ok(modified) = metadata.modified()
            && let Ok(duration) = modified.duration_since(UNIX_EPOCH)
        {
            digest.update(duration.as_nanos().to_le_bytes());
        }
    }
    Ok(format!("sha256:{:x}", digest.finalize()))
}

fn run_bounded(path: &Path, args: &[&OsStr], timeout: Duration) -> Result<CommandOutput, String> {
    let sequence = PROBE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let probe_home = std::env::temp_dir().join(format!(
        "herdr-mcp-capability-probe-home-{}-{sequence}",
        std::process::id()
    ));
    std::fs::create_dir_all(&probe_home).map_err(|error| {
        format!(
            "cannot create isolated capability probe home {}: {error}",
            probe_home.display()
        )
    })?;
    let _probe_home_guard = ProbeHomeGuard {
        path: probe_home.clone(),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&probe_home, std::fs::Permissions::from_mode(0o700)).map_err(
            |error| {
                format!(
                    "cannot secure isolated capability probe home {}: {error}",
                    probe_home.display()
                )
            },
        )?;
    }

    let mut command = std::process::Command::new(path);
    command
        .args(args.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .envs(filtered_probe_environment(std::env::vars_os()))
        .env("HOME", &probe_home)
        .env("XDG_CONFIG_HOME", probe_home.join("config"))
        .env("XDG_STATE_HOME", probe_home.join("state"))
        .env("XDG_DATA_HOME", probe_home.join("data"))
        .env("XDG_CACHE_HOME", probe_home.join("cache"))
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .env("CI", "1")
        .env("NO_UPDATE_NOTIFIER", "1")
        .env("DO_NOT_TRACK", "1")
        .env("HERDR_MCP_CAPABILITY_PROBE", "1");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot start capability probe {}: {error}", path.display()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "capability probe stdout unavailable".to_owned())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "capability probe stderr unavailable".to_owned())?;
    let stdout_reader = std::thread::spawn(move || read_bounded_and_drain(stdout));
    let stderr_reader = std::thread::spawn(move || read_bounded_and_drain(stderr));

    let deadline = Instant::now() + timeout;
    let (success, timed_out) = loop {
        match child
            .try_wait()
            .map_err(|error| format!("cannot observe capability probe: {error}"))?
        {
            Some(status) => break (status.success(), false),
            None if Instant::now() >= deadline => {
                terminate_probe_process_group(child.id());
                let _ = child.kill();
                let _ = child.wait();
                break (false, true);
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    if !timed_out {
        for _ in 0..10 {
            if stdout_reader.is_finished() && stderr_reader.is_finished() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !stdout_reader.is_finished() || !stderr_reader.is_finished() {
            terminate_probe_process_group(child.id());
        }
    }
    let stdout = stdout_reader
        .join()
        .map_err(|_| "capability probe stdout reader panicked".to_owned())?;
    let stderr = stderr_reader
        .join()
        .map_err(|_| "capability probe stderr reader panicked".to_owned())?;
    // The leader may have exited cleanly while a background descendant detached from stdio.
    // Reap anything that remains in the dedicated process group only after output is drained.
    terminate_probe_process_group(child.id());
    Ok(CommandOutput {
        success,
        timed_out,
        stdout,
        stderr,
    })
}

#[cfg(unix)]
fn terminate_probe_process_group(pid: u32) {
    let pgid = -(pid as i32);
    unsafe {
        libc::kill(pgid, libc::SIGTERM);
    }
    std::thread::sleep(Duration::from_millis(10));
    unsafe {
        libc::kill(pgid, libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn terminate_probe_process_group(_pid: u32) {}

fn filtered_probe_environment<I>(vars: I) -> Vec<(OsString, OsString)>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    vars.into_iter()
        .filter(|(key, _)| key.to_str().is_some_and(|key| SAFE_ENV_KEYS.contains(&key)))
        .collect()
}

fn read_bounded_and_drain(mut reader: impl Read) -> String {
    let mut captured = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let remaining = MAX_PROBE_OUTPUT_BYTES.saturating_sub(captured.len());
                if remaining > 0 {
                    captured.extend_from_slice(&buffer[..read.min(remaining)]);
                }
            }
        }
    }
    String::from_utf8_lossy(&captured).into_owned()
}

fn first_nonempty_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.chars().take(240).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn temp_dir(name: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "herdr-capability-probe-{name}-{}-{nonce}",
            std::process::id()
        ))
    }

    #[cfg(unix)]
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        let staged = dir.join(format!(".{name}.staged"));
        fs::write(&staged, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o700)).unwrap();
        // Publish a closed inode before exec. Linux can reject an executable
        // with ETXTBSY while any writer still owns the inode; staging + rename
        // keeps that filesystem race out of the capability-probe fixture.
        fs::rename(&staged, &path).unwrap();
        path
    }

    #[test]
    fn environment_filter_drops_secret_like_values() {
        let filtered = filtered_probe_environment(vec![
            (OsString::from("PATH"), OsString::from("/bin")),
            (OsString::from("HOME"), OsString::from("/tmp/home")),
            (
                OsString::from("OPENAI_API_KEY"),
                OsString::from("must-not-leak"),
            ),
            (
                OsString::from("HERDR_EDGE_TOKEN"),
                OsString::from("must-not-leak"),
            ),
        ]);
        assert_eq!(filtered.len(), 1);
        assert!(filtered.iter().any(|(key, _)| key == "PATH"));
        assert!(!filtered.iter().any(|(key, _)| key == "HOME"));
        assert!(!filtered.iter().any(|(key, _)| key == "OPENAI_API_KEY"));
        assert!(!filtered.iter().any(|(key, _)| key == "HERDR_EDGE_TOKEN"));
    }

    #[test]
    fn self_description_probe_requires_explicit_safe_adapter() {
        assert!(safe_self_description_agent("pi"));
        assert!(!safe_self_description_agent("cline"));
        assert!(!safe_self_description_agent("future-agent"));
    }

    #[test]
    fn pi_model_evidence_uses_native_config_and_rejects_outside_session_paths() {
        let _guard = crate::test_env::lock();
        let previous = std::env::var_os("PI_CODING_AGENT_DIR");
        let dir = temp_dir("pi-model-evidence");
        let agent_dir = dir.join("pi-agent");
        let sessions = agent_dir.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(
            agent_dir.join("settings.json"),
            r#"{"defaultProvider":"provider-a","defaultModel":"model-a","defaultThinkingLevel":"high","apiKey":"must-not-leak"}"#,
        )
        .unwrap();
        let session = sessions.join("current.jsonl");
        fs::write(
            &session,
            "{\"provider\":\"zai-coding-cn\",\"modelId\":\"glm-5.3-flash\",\"prompt\":\"must-not-leak\"}\n",
        )
        .unwrap();
        let outside = dir.join("outside.jsonl");
        fs::write(
            &outside,
            "{\"provider\":\"outside\",\"modelId\":\"outside\"}\n",
        )
        .unwrap();
        unsafe { std::env::set_var("PI_CODING_AGENT_DIR", &agent_dir) };

        let configured = pi_default_model_evidence(1);
        assert_eq!(configured.provider.unwrap().value, "provider-a");
        assert_eq!(configured.model.unwrap().value, "model-a");
        assert_eq!(configured.profile.unwrap().value, "high");
        let live = pi_live_model_evidence(session.to_str().unwrap(), 2);
        assert_eq!(live.provider.unwrap().value, "zai-coding-cn");
        assert_eq!(live.model.unwrap().value, "glm-5.3-flash");
        let rejected = pi_live_model_evidence(outside.to_str().unwrap(), 3);
        assert!(rejected.provider.is_none() && rejected.model.is_none());

        unsafe {
            match previous {
                Some(value) => std::env::set_var("PI_CODING_AGENT_DIR", value),
                None => std::env::remove_var("PI_CODING_AGENT_DIR"),
            }
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn disallowed_agent_probe_does_not_execute_binary() {
        let dir = temp_dir("disallowed");
        let marker = dir.join("invoked");
        let binary = script(
            &dir,
            "cline",
            &format!("touch '{}'\necho 9.9.9", marker.display()),
        );
        assert!(version_probe("cline", &binary, 1).is_none());
        assert!(!marker.exists());
        let result = deep_probe("cline", &binary, 1);
        assert!(result.can_run_headless.is_none());
        assert!(!marker.exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn version_evidence_reads_reported_version_without_process_timing() {
        let evidence = version_evidence(
            CommandOutput {
                success: true,
                timed_out: false,
                stdout: "demo 1.2.3\n".to_owned(),
                stderr: String::new(),
            },
            42,
        )
        .unwrap();
        assert_eq!(evidence.value, "demo 1.2.3");
        assert_eq!(evidence.authority, "reported");
        assert_eq!(evidence.observed_at_ms, 42);
    }

    #[cfg(unix)]
    #[test]
    fn probe_timeout_kills_child_and_returns_no_version() {
        let dir = temp_dir("timeout");
        let binary = script(&dir, "slow", "sleep 2; echo late");
        let output = run_bounded(&binary, &[], Duration::from_millis(50)).unwrap();
        assert!(output.timed_out);
        assert!(!output.success);
        assert!(version_evidence(output, 1).is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn probe_capture_is_bounded_while_pipe_is_fully_drained() {
        let dir = temp_dir("bounded");
        let binary = script(
            &dir,
            "large",
            "i=0; while [ $i -lt 5000 ]; do printf '0123456789'; i=$((i+1)); done",
        );
        let output = run_bounded(&binary, &[], Duration::from_secs(5)).unwrap();
        assert!(output.success, "large-output probe unexpectedly timed out");
        assert!(output.stdout.len() <= MAX_PROBE_OUTPUT_BYTES);
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn successful_probe_reaps_background_descendants_before_home_cleanup() {
        let dir = temp_dir("background");
        let binary = script(
            &dir,
            "background",
            r#"printf '%s\n' "$HOME"; (sleep 0.2; mkdir -p "$HOME/recreated") >/dev/null 2>&1 &"#,
        );
        let output = run_bounded(&binary, &[], Duration::from_secs(5)).unwrap();
        assert!(
            output.success,
            "background-cleanup probe unexpectedly timed out"
        );
        let probe_home = PathBuf::from(output.stdout.trim());
        std::thread::sleep(Duration::from_millis(350));
        assert!(!probe_home.exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn executable_discovery_uses_supplied_path_and_rejects_missing() {
        let dir = temp_dir("path");
        let binary = script(&dir, "demo-agent", "echo ok");
        assert_eq!(
            find_executable_in_path("demo-agent", dir.as_os_str()),
            Some(binary)
        );
        assert!(find_executable_in_path("missing-agent", dir.as_os_str()).is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn herdr_start_kind_parser_uses_the_installed_cli_declaration() {
        let kinds = parse_herdr_start_kinds(
            "Usage: herdr agent start --kind <KIND>\n\n  --kind <KIND> [possible values: pi, claude, omp, qwen, mastracode]\n",
        )
        .unwrap();
        assert_eq!(kinds, vec!["claude", "mastracode", "omp", "pi", "qwen"]);
    }

    #[test]
    fn herdr_start_kind_parser_fails_closed_on_missing_or_invalid_declaration() {
        assert!(parse_herdr_start_kinds("Usage: herdr agent start").is_err());
        assert!(parse_herdr_start_kinds("[possible values: pi, ../foreign]").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn print_flag_alone_does_not_verify_headless_execution() {
        let dir = temp_dir("print-only");
        let binary = script(
            &dir,
            "claude",
            "printf '%s\\n' '  --print  Print diagnostics'",
        );
        let result = deep_probe("claude", &binary, 9);
        assert!(result.can_run_headless.is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn pi_deep_probe_requires_explicit_built_in_tool_evidence() {
        let dir = temp_dir("pi-deep");
        let binary = script(
            &dir,
            "pi",
            "cat <<'HELP'\nRun non-interactively\nBuilt-in Tool Names:\n  read       - Read file contents\n  bash       - Execute bash commands\n  edit       - Edit files with find/replace\n  write      - Write files (creates/overwrites)\nHELP",
        );
        let result = deep_probe("pi", &binary, 9);
        assert_eq!(
            result.supports_code_edit.as_ref().map(|e| e.value),
            Some(true)
        );
        assert_eq!(result.supports_shell.as_ref().map(|e| e.value), Some(true));
        assert_eq!(
            result.can_run_headless.as_ref().map(|e| e.value),
            Some(true)
        );

        let generic = deep_probe("unknown", &binary, 9);
        assert!(generic.supports_code_edit.is_none());
        assert!(generic.supports_shell.is_none());
        assert!(generic.can_run_headless.is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn fingerprint_changes_with_manifest_or_binary_identity() {
        let dir = temp_dir("fingerprint");
        let binary = script(&dir, "demo", "echo one");
        let first_manifest = json!({
            "active_version": "1",
            "source": "bundled",
            "source_kind": "bundled"
        });
        let second_manifest = json!({
            "active_version": "2",
            "source": "bundled",
            "source_kind": "bundled"
        });
        let first = fingerprint("demo", &first_manifest, Some(&binary), Some(true)).unwrap();
        let manifest_changed =
            fingerprint("demo", &second_manifest, Some(&binary), Some(true)).unwrap();
        assert_ne!(first, manifest_changed);
        let startability_changed =
            fingerprint("demo", &first_manifest, Some(&binary), Some(false)).unwrap();
        assert_ne!(first, startability_changed);
        fs::write(&binary, "#!/bin/sh\necho a-much-longer-version\n").unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let binary_changed =
            fingerprint("demo", &first_manifest, Some(&binary), Some(true)).unwrap();
        assert_ne!(first, binary_changed);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn pi_fingerprint_changes_with_configured_model() {
        let _guard = crate::test_env::lock();
        let previous = std::env::var_os("PI_CODING_AGENT_DIR");
        let dir = temp_dir("pi-fingerprint");
        fs::create_dir_all(&dir).unwrap();
        unsafe { std::env::set_var("PI_CODING_AGENT_DIR", &dir) };
        fs::write(
            dir.join("settings.json"),
            r#"{"defaultProvider":"provider-a","defaultModel":"model-a"}"#,
        )
        .unwrap();
        let first = fingerprint("pi", &json!({}), None, Some(true)).unwrap();
        fs::write(
            dir.join("settings.json"),
            r#"{"defaultProvider":"zai-coding-cn","defaultModel":"glm-5.3-flash"}"#,
        )
        .unwrap();
        let second = fingerprint("pi", &json!({}), None, Some(true)).unwrap();
        assert_ne!(first, second);
        unsafe {
            match previous {
                Some(value) => std::env::set_var("PI_CODING_AGENT_DIR", value),
                None => std::env::remove_var("PI_CODING_AGENT_DIR"),
            }
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    fn fake_pi_listing(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("pi");
        // Publish through a staged rename like `script()`: a direct write can
        // race exec under load (ETXTBSY while a writer still owns the inode,
        // or a partial read), which surfaced as an intermittent None in the
        // registry test (S5 review P2 flake).
        let staged = dir.join(".pi.staged");
        fs::write(&staged, body).unwrap();
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).unwrap();
        fs::rename(&staged, &bin).unwrap();
        bin
    }

    /// S5 review P1-1: the authoritative list is pi's own registry
    /// (`pi --list-models`), parsed from its provider table.
    #[cfg(unix)]
    #[test]
    fn pi_model_aliases_come_from_the_pi_registry() {
        let _guard = crate::test_env::lock();
        let previous = std::env::var_os("HERDR_PI_BIN");
        let dir = temp_dir("pi-model-registry");
        fs::create_dir_all(&dir).unwrap();
        let bin = fake_pi_listing(
            &dir,
            "#!/bin/sh\nif [ \"$1\" = \"--list-models\" ]; then\ncat <<'EOF'\nprovider                model                                                 context  max-out  thinking  images\nmagpie                  aliyun/auto/deepseek-v4.1-flash                       1M       128K     no        no\nanthropic               claude-opus-4-5                                       1M       128K     yes       no\nopenai                  gpt-4                                                 1M       128K     no        no\nlone-row\nEOF\nelse\nexit 1\nfi\n",
        );
        unsafe { std::env::set_var("HERDR_PI_BIN", &bin) };
        let aliases = pi_model_aliases().unwrap();
        assert_eq!(
            aliases,
            vec![
                "magpie/aliyun/auto/deepseek-v4.1-flash".to_owned(),
                "anthropic/claude-opus-4-5".to_owned(),
                "openai/gpt-4".to_owned(),
            ],
            "header and malformed rows are skipped"
        );
        // A pi that cannot list models is unobtainable (validated:false).
        let failing = fake_pi_listing(&dir, "#!/bin/sh\nexit 1\n");
        unsafe { std::env::set_var("HERDR_PI_BIN", &failing) };
        assert!(pi_model_aliases().is_none());
        // A missing binary is unobtainable too.
        unsafe { std::env::set_var("HERDR_PI_BIN", dir.join("missing-pi")) };
        assert!(pi_model_aliases().is_none());
        unsafe {
            match previous {
                Some(value) => std::env::set_var("HERDR_PI_BIN", value),
                None => std::env::remove_var("HERDR_PI_BIN"),
            }
        }
        let _ = fs::remove_dir_all(dir);
    }

    /// S5 review P1-1 regression: a model that only the partial provider cache
    /// lists (but pi cannot run) must not validate, and the cache must not feed
    /// `available_models`.
    #[cfg(unix)]
    #[test]
    fn pi_model_aliases_ignore_the_partial_store_cache() {
        let _guard = crate::test_env::lock();
        let previous_bin = std::env::var_os("HERDR_PI_BIN");
        let previous_dir = std::env::var_os("PI_CODING_AGENT_DIR");
        let dir = temp_dir("pi-model-store-only");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("models-store.json"),
            r#"{"openai":{"models":[{"id":"gpt-4"}]}}"#,
        )
        .unwrap();
        unsafe { std::env::set_var("PI_CODING_AGENT_DIR", &dir) };
        let bin = fake_pi_listing(
            &dir,
            "#!/bin/sh\nif [ \"$1\" = \"--list-models\" ]; then\nprintf 'provider model\nmagpie aliyun/auto/deepseek-v4.1-flash\n';\nelse\nexit 1\nfi\n",
        );
        unsafe { std::env::set_var("HERDR_PI_BIN", &bin) };
        let aliases = pi_model_aliases().unwrap();
        assert_eq!(
            aliases,
            vec!["magpie/aliyun/auto/deepseek-v4.1-flash".to_owned()]
        );
        assert!(
            !aliases.iter().any(|alias| alias == "openai/gpt-4"),
            "the partial store cache must not feed validation: {aliases:?}"
        );
        unsafe {
            match previous_bin {
                Some(value) => std::env::set_var("HERDR_PI_BIN", value),
                None => std::env::remove_var("HERDR_PI_BIN"),
            }
            match previous_dir {
                Some(value) => std::env::set_var("PI_CODING_AGENT_DIR", value),
                None => std::env::remove_var("PI_CODING_AGENT_DIR"),
            }
        }
        let _ = fs::remove_dir_all(dir);
    }

    /// Pure parser: header/extra columns tolerated, malformed rows skipped,
    /// duplicates collapsed, bounded.
    #[test]
    fn pi_model_aliases_parse_the_registry_table_bounds() {
        assert_eq!(
            pi_model_aliases_from_list(
                "provider model context\nmagpie aliyun/auto/x 1M 128K no no\nmagpie aliyun/auto/x 1M\nonly-one-column\n"
            ),
            Some(vec!["magpie/aliyun/auto/x".to_owned()])
        );
        assert!(pi_model_aliases_from_list("").is_none());
        assert!(pi_model_aliases_from_list("provider model\n").is_none());
    }

    /// S5 review P1-1: output beyond pipe capacity must not deadlock the
    /// probe. The old pipe-based reader waited for exit before draining and
    /// wedged once the table crossed ~64KB; the file capture does not.
    #[cfg(unix)]
    #[test]
    fn pi_model_aliases_survive_output_beyond_pipe_capacity() {
        let _guard = crate::test_env::lock();
        let previous = std::env::var_os("HERDR_PI_BIN");
        let dir = temp_dir("pi-model-large");
        fs::create_dir_all(&dir).unwrap();
        // ~700KB of table rows: far beyond any pipe capacity.
        let mut script = String::from(
            "#!/bin/sh\nif [ \"$1\" = \"--list-models\" ]; then\nprintf 'provider model\\n';\n",
        );
        script.push_str(
            "i=0; while [ $i -lt 2000 ]; do printf 'prov%05d model-%05d-with-a-fairly-long-id\\n' $i $i; i=$((i+1)); done\n",
        );
        script.push_str("else\nexit 1\nfi\n");
        let bin = fake_pi_listing(&dir, &script);
        unsafe { std::env::set_var("HERDR_PI_BIN", &bin) };
        let started = std::time::Instant::now();
        let aliases = pi_model_aliases().expect("large registry must parse");
        assert_eq!(aliases.len(), 2000);
        assert!(aliases.contains(&"prov01999/model-01999-with-a-fairly-long-id".to_owned()));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "capture must not block on pipe capacity"
        );
        unsafe {
            match previous {
                Some(value) => std::env::set_var("HERDR_PI_BIN", value),
                None => std::env::remove_var("HERDR_PI_BIN"),
            }
        }
        let _ = fs::remove_dir_all(dir);
    }

    /// S5 review P1-1: a descendant that keeps the inherited stdout open must
    /// not stretch the probe past the exit deadline. With a pipe, read_to_end
    /// waits for every write end to close; the file capture reads what the
    /// reaped child already wrote.
    #[cfg(unix)]
    #[test]
    fn pi_model_aliases_ignore_descendants_holding_stdout() {
        let _guard = crate::test_env::lock();
        let previous = std::env::var_os("HERDR_PI_BIN");
        let dir = temp_dir("pi-model-descendant");
        fs::create_dir_all(&dir).unwrap();
        let bin = fake_pi_listing(
            &dir,
            "#!/bin/sh\nif [ \"$1\" = \"--list-models\" ]; then\n( sleep 5 ) &\nprintf 'provider model\\nmagpie aliyun/auto/deepseek-v4.1-flash\\n';\nelse\nexit 1\nfi\n",
        );
        unsafe { std::env::set_var("HERDR_PI_BIN", &bin) };
        let started = std::time::Instant::now();
        let aliases = pi_model_aliases().expect("descendant must not block the probe");
        assert_eq!(
            aliases,
            vec!["magpie/aliyun/auto/deepseek-v4.1-flash".to_owned()]
        );
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "probe must not wait on the descendant's inherited handle"
        );
        unsafe {
            match previous {
                Some(value) => std::env::set_var("HERDR_PI_BIN", value),
                None => std::env::remove_var("HERDR_PI_BIN"),
            }
        }
        let _ = fs::remove_dir_all(dir);
    }

    /// S5 review P1-A: without `HERDR_PI_BIN`, resolution uses the enriched
    /// exec PATH (user tool dirs like ~/.npm-global/bin), which the
    /// production service PATH omits.
    #[cfg(unix)]
    #[test]
    fn pi_model_aliases_resolve_pi_off_the_enriched_path() {
        let _guard = crate::test_env::lock();
        let previous_bin = std::env::var_os("HERDR_PI_BIN");
        let home = temp_dir("pi-model-home");
        let bindir = home.join(".npm-global/bin");
        fs::create_dir_all(&bindir).unwrap();
        fake_pi_listing(
            &bindir,
            "#!/bin/sh\nif [ \"$1\" = \"--list-models\" ]; then\nprintf 'provider model\\nopenai gpt-4\\n';\nelse\nexit 1\nfi\n",
        );
        // A bare `pi` under the bare service PATH is not found; the enriched
        // PATH adds the user tool directory this test installs into.
        let previous_home = std::env::var_os("HOME");
        unsafe {
            std::env::remove_var("HERDR_PI_BIN");
            std::env::set_var("HOME", &home);
        }
        let aliases = pi_model_aliases().expect("pi in ~/.npm-global/bin must resolve");
        assert_eq!(aliases, vec!["openai/gpt-4".to_owned()]);
        unsafe {
            match previous_bin {
                Some(value) => std::env::set_var("HERDR_PI_BIN", value),
                None => std::env::remove_var("HERDR_PI_BIN"),
            }
            match previous_home {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
        }
        let _ = fs::remove_dir_all(home);
    }
}
