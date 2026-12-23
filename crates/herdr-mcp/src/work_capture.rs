use crate::projects;
use crate::state_store::work_journal::{NewWorkEvent, WORK_SUMMARY_MAX_CHARS, clip_chars};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

const REDACTED: &str = "[REDACTED]";

/// Summaries are clipped to WORK_SUMMARY_MAX_CHARS, so nothing past this
/// bound can survive into the stored event. Clip before running the regexes
/// to bound the redaction work applied to any single tool-call value.
const REDACT_INPUT_MAX_CHARS: usize = 8 * 1024;
const SALIENT_KEYS: [&str; 16] = [
    "method",
    "command",
    "project_root",
    "root",
    "cwd",
    "path",
    "paths",
    "pattern",
    "query",
    "workspace",
    "workspace_id",
    "pane",
    "pane_id",
    "prompt",
    "target",
    "text",
];

const HANDOFF_CONTEXT_HEADING: &str = "## Handoff context";

/// Remove a herdr-injected `## Handoff context ... ---` prefix so injected
/// handoffs are never re-journaled (feedback loop). Returns the user's own
/// text, or `None` when nothing remains after the injected block.
pub(crate) fn strip_handoff_context(text: &str) -> Option<String> {
    let trimmed = text.trim_start();
    let Some(rest) = trimmed.strip_prefix(HANDOFF_CONTEXT_HEADING) else {
        return (!text.trim().is_empty()).then(|| text.to_owned());
    };
    let rest = rest.replace("\r\n", "\n");
    let user = rest
        .find("\n---\n")
        .map(|index| rest[index + 5..].trim().to_owned())
        .unwrap_or_default();
    (!user.is_empty()).then_some(user)
}

/// Cheap pre-check for tool-call capture: can this call possibly resolve a
/// work scope? `resolve_scope` only ever derives a scope from these keys (or a
/// nested `params` JSON object), so a call without any of them can never produce
/// an event. Callers use this to skip the snapshot clone and argument
/// sanitization entirely on the hot path.
///
/// Kept exactly in sync with `resolve_scope`/`collect_path_candidates`/
/// `workspace_argument`; `may_record_matches_event_builder` proves the
/// equivalence for both the positive and the negative case.
pub(crate) fn may_record_tool_call(tool_name: &str, arguments: &Value) -> bool {
    if is_routine_readonly_tool_call(tool_name, arguments) {
        return false;
    }
    let Some(object) = arguments.as_object() else {
        return false;
    };
    const SCOPE_KEYS: [&str; 12] = [
        "project_root",
        "root",
        "cwd",
        "path",
        "paths",
        "params",
        "workspace",
        "workspace_id",
        "pane",
        "pane_id",
        "target",
        "worktree",
    ];
    SCOPE_KEYS
        .iter()
        .any(|key| object.get(*key).is_some_and(|value| !value.is_null()))
}

pub(crate) fn event_for_tool_call(
    tool_name: &str,
    arguments: &Value,
    snapshot: &Value,
) -> Option<NewWorkEvent> {
    if is_routine_readonly_tool_call(tool_name, arguments) {
        return None;
    }

    // Structural redaction first: sensitive-named JSON fields are replaced
    // outright and the remaining strings are text-redacted, so the summary
    // (and scope fields) are built from already-sanitized values.
    let mut sanitized = sanitize_json(arguments);
    if let Some(object) = sanitized.as_object_mut() {
        for key in ["prompt", "text"] {
            if let Some(Value::String(text)) = object.get(key)
                && let stripped = strip_handoff_context(text).unwrap_or_default()
                && stripped != *text
            {
                object.insert(key.to_owned(), Value::String(stripped));
            }
        }
    }
    // Scope comes from the RAW arguments matched against topology roots:
    // high-entropy redaction can mangle long path tokens, which would drop
    // the event. project_ref/worktree are topology-derived, not user text.
    let scope = resolve_scope(arguments, snapshot)?;
    let kind = classify(tool_name, arguments);
    // Project scoping: a command that changes directory (`cd`, `pushd`,
    // `popd`) may act on another project, so its cwd is unknown and the
    // caller's workspace must not inherit its work (e.g. a herdr-mcp session
    // running `cd ~/Documents/novos-cockpit && ls`). Fail closed instead of
    // resolving the target. Every command-bearing argument is checked, not
    // just the freeform `command` text.
    if kind == "command" && arguments_change_directory(arguments) {
        return None;
    }
    let arguments = &sanitized;
    let summary = summarize(tool_name, arguments);
    Some(NewWorkEvent {
        ts: now_ms(),
        project_ref: scope.project_ref.clone(),
        worktree: scope.worktree.to_string_lossy().into_owned(),
        provider: "herdr-mcp".to_owned(),
        account: None,
        kind: redact(&kind),
        summary,
        source_ref: redact(&format!("mcp:{tool_name}")),
        dedupe_key: None,
    })
}

pub(crate) fn is_routine_readonly_tool_call(tool_name: &str, arguments: &Value) -> bool {
    let normalized = tool_name.trim().to_ascii_lowercase();
    if matches!(
        normalized.as_str(),
        "herdr_fs_read"
            | "herdr_fs_grep"
            | "herdr_fs_list"
            | "herdr_fs_image"
            | "herdr_exec_read"
            | "herdr_inspect"
            | "herdr_methods"
            | "herdr_since"
            | "herdr_skill"
            | "fs_read"
            | "read"
            | "read_file"
            | "view_file"
            | "view_file_outline"
            | "view_code_item"
            | "grep"
            | "grep_search"
            | "glob"
            | "list"
            | "list_dir"
            | "find"
            | "find_by_name"
            | "ls"
    ) {
        return true;
    }
    if normalized == "herdr_call"
        && matches!(
            arguments.get("method").and_then(Value::as_str),
            Some(
                "work.pickup"
                    | "work.status"
                    | "work.list"
                    | "pane.read"
                    | "pane.list"
                    | "session.list"
                    | "workspace.list"
                    | "continuity.get"
                    | "continuity.list"
            )
        )
    {
        return true;
    }
    if matches!(
        normalized.as_str(),
        "exec" | "herdr_exec" | "herdr_exec_start" | "bash" | "execute" | "run_command" | "shell"
    ) && let Some(command) = command_text_from_arguments(arguments)
    {
        return is_readonly_polling_command(&command);
    }
    false
}

fn command_text_from_arguments(arguments: &Value) -> Option<String> {
    if let Some(raw) = arguments.as_str() {
        let trimmed = raw.trim_start();
        if trimmed.starts_with('{')
            && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
        {
            return command_text_from_arguments(&parsed);
        }
        return None;
    }
    for key in ["command", "cmd", "command_line", "CommandLine"] {
        if let Some(text) = arguments.get(key).and_then(Value::as_str) {
            return Some(text.to_owned());
        }
    }
    if let Some(args) = arguments.get("args").and_then(Value::as_array) {
        let joined = args
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ");
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    None
}

fn is_readonly_polling_command(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.contains(['&', ';', '|', '>', '<']) {
        return false;
    }
    let mut parts = trimmed.split_whitespace();
    let Some(bin) = parts.next() else {
        return false;
    };
    let bin_name = Path::new(bin)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(bin);
    match bin_name {
        "hc" => matches!(parts.next(), Some("wait" | "read" | "list" | "status")),
        "herdr" => matches!(
            (parts.next(), parts.next()),
            (Some("pane"), Some("read" | "list"))
        ),
        "sleep" => true,
        _ => false,
    }
}

pub(crate) fn classify(tool_name: &str, arguments: &Value) -> String {
    match tool_name {
        "exec" | "herdr_exec" | "herdr_exec_start" | "herdr_exec_read" | "herdr_exec_kill" => {
            "command".to_owned()
        }
        "herdr_fs_write" | "herdr_fs_edit" | "herdr_fs_patch" | "fs_patch" => "edit".to_owned(),
        "herdr_fs_read" | "herdr_fs_grep" | "herdr_fs_list" | "herdr_fs_image" | "fs_read"
        | "grep" | "list" => "read".to_owned(),
        "herdr_git" => "git".to_owned(),
        "herdr_prompt" => "dispatch".to_owned(),
        "herdr_call" => {
            let prefix = arguments
                .get("method")
                .and_then(Value::as_str)
                .and_then(|method| method.split('.').next())
                .filter(|prefix| !prefix.is_empty())
                .unwrap_or("unknown");
            format!("call:{prefix}")
        }
        _ if tool_name.starts_with("herdr_exec") => "command".to_owned(),
        _ => "tool".to_owned(),
    }
}

/// Walk JSON argument values, replacing the value of any sensitive-named
/// key (password/passwd/secret/token/api key/authorization/cookie/
/// credential/private key, case-insensitive) with a redaction marker. String
/// leaves under non-sensitive keys are still text-redacted.
fn sanitize_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut sanitized = serde_json::Map::with_capacity(map.len());
            for (key, item) in map {
                if sensitive_key_regex().is_match(key) {
                    sanitized.insert(key.clone(), Value::String(REDACTED.to_owned()));
                } else {
                    sanitized.insert(key.clone(), sanitize_json(item));
                }
            }
            Value::Object(sanitized)
        }
        Value::Array(items) => Value::Array(items.iter().map(sanitize_json).collect()),
        Value::String(text) => Value::String(redact(text)),
        scalar => scalar.clone(),
    }
}

pub(crate) fn redact(input: &str) -> String {
    let input = clip_chars(input, REDACT_INPUT_MAX_CHARS);
    let mut value = private_key_regex()
        .replace_all(&input, REDACTED)
        .into_owned();
    value = url_userinfo_regex()
        .replace_all(&value, |captures: &regex::Captures<'_>| {
            format!("{}{REDACTED}@", &captures[1])
        })
        .into_owned();
    value = bearer_regex().replace_all(&value, REDACTED).into_owned();
    value = known_token_regex()
        .replace_all(&value, REDACTED)
        .into_owned();
    value = assigned_secret_regex()
        .replace_all(&value, |captures: &regex::Captures<'_>| {
            format!("{}={REDACTED}", &captures[1])
        })
        .into_owned();
    high_entropy_regex()
        .replace_all(&value, |captures: &regex::Captures<'_>| {
            let candidate = &captures[0];
            if looks_high_entropy(candidate) {
                REDACTED.to_owned()
            } else {
                candidate.to_owned()
            }
        })
        .into_owned()
}

fn summarize(tool_name: &str, arguments: &Value) -> String {
    let mut parts = vec![tool_name.to_owned()];
    let Some(object) = arguments.as_object() else {
        return tool_name.to_owned();
    };
    for key in SALIENT_KEYS {
        let Some(value) = object.get(key) else {
            continue;
        };
        let rendered = compact_value(value);
        if !rendered.is_empty() {
            parts.push(format!("{key}={rendered}"));
        }
    }
    clip_chars(&redact(&parts.join(" ")), WORK_SUMMARY_MAX_CHARS)
}

fn compact_value(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(value) => value.split_whitespace().collect::<Vec<_>>().join(" "),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(value).unwrap_or_default(),
    }
}

#[derive(Debug)]
struct WorkScope {
    project_ref: String,
    worktree: PathBuf,
}

/// Does this command line change the working directory? Any `cd`, `pushd` or
/// `popd` word means the captured cwd is unknown, so the caller must not
/// attribute the work to its own project. A word is a maximal run of
/// non-whitespace, non-operator characters: shell separators and quoting
/// (`;`, `&`, `|`, `(`, `)`, backtick, `'`, `"`, newline) split words too, so
/// `x;cd /x`, `(cd /x)` and `FOO=1 cd /x` all count. No target is resolved:
/// the directory a command ends up in is only knowable to a running shell, and
/// guessing it is what let another project's work leak into the scope root.
fn command_changes_directory(command: &str) -> bool {
    command
        .split(|ch: char| {
            ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | '(' | ')' | '`' | '\'' | '"')
        })
        .any(|word| matches!(word, "cd" | "pushd" | "popd"))
}

/// Does any command-bearing argument change the working directory? A freeform
/// `command`, `herdr_exec_start`'s `program`/`args`, and `herdr_exec`'s
/// `steps[].program`/`steps[].args[]` can all carry a `cd`, so the check must
/// cover every one of them rather than only the `command` field.
fn arguments_change_directory(arguments: &Value) -> bool {
    let mut commands: Vec<&str> = ["command", "program"]
        .iter()
        .filter_map(|key| arguments.get(*key).and_then(Value::as_str))
        .collect();
    commands.extend(string_array(arguments.get("args")));
    for step in arguments
        .get("steps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        commands.extend(step.get("program").and_then(Value::as_str));
        commands.extend(string_array(step.get("args")));
    }
    commands.into_iter().any(command_changes_directory)
}

fn string_array(value: Option<&Value>) -> Vec<&str> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectValidation {
    Validated,
    Unvalidated,
    Indeterminate,
}

fn project_validation_status(project: &projects::ProjectInfo) -> ProjectValidation {
    if project.vcs == Some("git") && !project.managed {
        return ProjectValidation::Unvalidated;
    }
    match crate::work_compactor::check_allowed_project_root(&project.root) {
        crate::work_compactor::ProjectRootDecision::Disallowed => {
            return ProjectValidation::Unvalidated;
        }
        crate::work_compactor::ProjectRootDecision::Indeterminate => {
            return ProjectValidation::Indeterminate;
        }
        crate::work_compactor::ProjectRootDecision::Allowed => {}
    }
    match crate::fs_security::validate_project_root(project) {
        crate::fs_security::ProjectRootValidation::Validated(_) => ProjectValidation::Validated,
        crate::fs_security::ProjectRootValidation::Unvalidated => ProjectValidation::Unvalidated,
        crate::fs_security::ProjectRootValidation::Indeterminate => {
            ProjectValidation::Indeterminate
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CandidateWithinRoot {
    Within,
    Outside,
    Indeterminate,
}

fn candidate_within_root(candidate: &Path, root: &Path) -> CandidateWithinRoot {
    use crate::fs_security::ResolvedPath;

    let lexical_candidate = crate::fs_security::normalize_lexical(candidate);
    let lexical_root = crate::fs_security::normalize_lexical(root);
    if !lexical_candidate.starts_with(&lexical_root) {
        return CandidateWithinRoot::Outside;
    }
    if crate::macos_permissions::runtime_must_not_probe(&lexical_root)
        || crate::macos_permissions::runtime_must_not_probe(&lexical_candidate)
    {
        return CandidateWithinRoot::Within;
    }
    let real_root = match crate::fs_security::resolve_bounded(root) {
        ResolvedPath::Verified(real) => {
            if crate::macos_permissions::resolved_path_must_not_probe(&real) {
                return CandidateWithinRoot::Indeterminate;
            }
            real
        }
        ResolvedPath::Denied if !cfg!(target_os = "macos") => return CandidateWithinRoot::Within,
        ResolvedPath::NotFound => return CandidateWithinRoot::Within,
        ResolvedPath::Denied | ResolvedPath::TimedOut => {
            return CandidateWithinRoot::Indeterminate;
        }
    };
    let mut probe = candidate;
    loop {
        match crate::fs_security::resolve_bounded(probe) {
            ResolvedPath::Verified(real_probe) => {
                if crate::macos_permissions::resolved_path_must_not_probe(&real_probe) {
                    return CandidateWithinRoot::Indeterminate;
                }
                return if real_probe.starts_with(&real_root) {
                    CandidateWithinRoot::Within
                } else {
                    CandidateWithinRoot::Outside
                };
            }
            ResolvedPath::Denied if !cfg!(target_os = "macos") => {
                return CandidateWithinRoot::Within;
            }
            ResolvedPath::Denied | ResolvedPath::TimedOut => {
                return CandidateWithinRoot::Indeterminate;
            }
            ResolvedPath::NotFound => {
                if crate::fs_security::normalize_lexical(probe) == lexical_root {
                    return CandidateWithinRoot::Within;
                }
                let Some(parent) = probe.parent() else {
                    return CandidateWithinRoot::Outside;
                };
                probe = parent;
            }
        }
    }
}

fn resolve_scope(arguments: &Value, snapshot: &Value) -> Option<WorkScope> {
    let topology = projects::derive_routing_cached(snapshot);
    let mut candidates = BTreeSet::new();
    collect_path_candidates(arguments, &mut candidates);

    // Filter candidates first so unrelated topology roots are never probed,
    // then boundedly verify only the matching project and candidate path.
    let mut matched_pairs = candidates
        .iter()
        .flat_map(|candidate| {
            let candidate_path = Path::new(candidate);
            let lexical_candidate = crate::fs_security::normalize_lexical(candidate_path);
            topology.projects.values().filter_map(move |project| {
                let lexical_root = crate::fs_security::normalize_lexical(&project.root);
                lexical_candidate.starts_with(&lexical_root).then_some((
                    lexical_root.components().count(),
                    candidate_path,
                    project,
                ))
            })
        })
        .collect::<Vec<_>>();
    matched_pairs.sort_by(|(left_depth, _, left), (right_depth, _, right)| {
        right_depth
            .cmp(left_depth)
            .then_with(|| left.root.cmp(&right.root))
    });

    let mut matched_project = None;
    for (_, candidate_path, project) in matched_pairs {
        match project_validation_status(project) {
            // Unvalidated topology entries (such as $HOME or unmanaged checkouts)
            // never block parent scopes or explicit workspace fallback.
            ProjectValidation::Unvalidated => continue,
            // Never fall through an indeterminate (timed-out/denied) nested root
            // to a shallower parent or workspace fallback.
            ProjectValidation::Indeterminate => return None,
            ProjectValidation::Validated => {
                match candidate_within_root(candidate_path, &project.root) {
                    CandidateWithinRoot::Within => {
                        matched_project = Some(project);
                        break;
                    }
                    CandidateWithinRoot::Outside | CandidateWithinRoot::Indeterminate => {
                        return None;
                    }
                }
            }
        }
    }

    let project = matched_project.or_else(|| {
        workspace_argument(arguments, snapshot, &topology)
            .and_then(|workspace| {
                projects::projects_for_workspace(&topology, &workspace)
                    .into_iter()
                    .find(|project| {
                        project_validation_status(project) == ProjectValidation::Validated
                    })
            })
            .and_then(|project| topology.projects.get(&project.root))
    })?;

    let project_ref = project_ref_for(snapshot, &project.root);
    Some(WorkScope {
        project_ref,
        worktree: project.root.clone(),
    })
}

fn collect_path_candidates(arguments: &Value, candidates: &mut BTreeSet<String>) {
    let Some(object) = arguments.as_object() else {
        return;
    };
    for key in ["project_root", "root", "cwd", "path"] {
        if let Some(path) = object.get(key).and_then(Value::as_str)
            && Path::new(path).is_absolute()
        {
            candidates.insert(path.to_owned());
        }
    }
    if let Some(paths) = object.get("paths").and_then(Value::as_array) {
        for path in paths.iter().filter_map(Value::as_str) {
            if Path::new(path).is_absolute() {
                candidates.insert(path.to_owned());
            }
        }
    }
    if let Some(params) = object.get("params").and_then(Value::as_str)
        && let Ok(params) = serde_json::from_str::<Value>(params)
    {
        collect_path_candidates(&params, candidates);
    }
}

fn workspace_argument(
    arguments: &Value,
    snapshot: &Value,
    topology: &projects::ProjectTopology,
) -> Option<String> {
    arguments
        .get("workspace")
        .and_then(Value::as_str)
        .or_else(|| arguments.get("workspace_id").and_then(Value::as_str))
        // herdr tools accept a workspace by id OR label; topology is keyed
        // by id, so map a label to its id first.
        .map(|workspace| canonical_workspace_id(snapshot, workspace))
        .or_else(|| {
            arguments
                .get("pane")
                .and_then(Value::as_str)
                .or_else(|| arguments.get("pane_id").and_then(Value::as_str))
                // herdr_prompt addresses its pane as `target`.
                .or_else(|| arguments.get("target").and_then(Value::as_str))
                .and_then(|pane| topology.pane_to_workspace.get(pane).cloned())
        })
        .or_else(|| {
            arguments
                .get("params")
                .and_then(Value::as_str)
                .and_then(|params| serde_json::from_str::<Value>(params).ok())
                .and_then(|params| workspace_argument(&params, snapshot, topology))
        })
}

/// Resolve a workspace target given by id or label to its workspace id (the
/// same id-or-label lookup herdr_exec uses). Unknown targets pass through.
fn canonical_workspace_id(snapshot: &Value, target: &str) -> String {
    let workspaces = snapshot
        .get("workspaces")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let id_of = |workspace: &Value| {
        workspace
            .get("workspace_id")
            .and_then(Value::as_str)
            .or_else(|| workspace.get("id").and_then(Value::as_str))
            .map(str::to_owned)
    };
    workspaces
        .iter()
        .find(|workspace| id_of(workspace).as_deref() == Some(target))
        .or_else(|| {
            workspaces
                .iter()
                .find(|workspace| workspace.get("label").and_then(Value::as_str) == Some(target))
        })
        .and_then(id_of)
        .unwrap_or_else(|| target.to_owned())
}

/// The single project_ref derivation shared by tool_call capture and the
/// native-log tailers.
pub(crate) fn project_ref_for(snapshot: &Value, root: &Path) -> String {
    project_ref_for_root(snapshot, root)
        .unwrap_or_else(|| format!("dir:{}", root.to_string_lossy()))
}

fn project_ref_for_root(snapshot: &Value, root: &Path) -> Option<String> {
    snapshot
        .get("workspaces")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|workspace| workspace.get("worktree").and_then(Value::as_object))
        .find_map(|worktree| {
            let matches_root = ["checkout_path", "repo_root"]
                .into_iter()
                .filter_map(|key| worktree.get(key).and_then(Value::as_str))
                .any(|path| Path::new(path) == root);
            matches_root
                .then(|| worktree.get("repo_key").and_then(Value::as_str))
                .flatten()
                .filter(|repo_key| !repo_key.is_empty())
                .map(|repo_key| format!("git:{repo_key}"))
        })
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn private_key_regex() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"(?s)-----BEGIN [^-\r\n]*PRIVATE KEY-----.*?-----END [^-\r\n]*PRIVATE KEY-----")
            .expect("private key regex")
    })
}

/// user:password@ credentials embedded in an otherwise-public URL: the
/// whole userinfo pair is dropped, keeping only the scheme and the host.
fn url_userinfo_regex() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"(?i)\b([a-z][a-z0-9+.-]*://)[^\s/@:]+:[^\s/@]+@").expect("url userinfo regex")
    })
}

fn bearer_regex() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| Regex::new(r"(?i)\bbearer\s+[^\s,;]+").expect("bearer regex"))
}

fn known_token_regex() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"\b(?:sk-[A-Za-z0-9_-]{16,}|ghp_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[a-zA-Z]-[A-Za-z0-9-]{10,}|AKIA[A-Z0-9]{16})\b")
            .expect("known token regex")
    })
}

/// Sensitive JSON key names: substring match so names like
/// `github_api_key` are covered as well as exact forms.
fn sensitive_key_regex() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(
            r"(?i)password|passwd|secret|token|api[_-]?key|authorization|cookie|credential|private[_-]?key",
        )
        .expect("sensitive key regex")
    })
}

fn assigned_secret_regex() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        // The key itself may be bare (`password=`), double-quoted
        // (`"password":"x"`) or single-quoted (`'token': 'y'`), with optional
        // whitespace around the separator.
        Regex::new(r#"(?i)(["']?(?:password|passwd|secret|token|api[_-]?key|authorization|cookie|credential|private[_-]?key)["']?)\s*[:=]\s*(?:\[REDACTED\]|"[^"]*"|'[^']*'|[^\s,;}\]]+)"#)
            .expect("assigned secret regex")
    })
}

fn high_entropy_regex() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| Regex::new(r"[A-Za-z0-9+/=_-]{32,}").expect("high entropy regex"))
}

fn looks_high_entropy(value: &str) -> bool {
    // usize counters: a single repeated byte in an unbounded token must not
    // wrap (debug builds panic on integer overflow).
    let mut counts = [0_usize; 128];
    let mut length = 0_f64;
    for byte in value.bytes() {
        if !byte.is_ascii() {
            return false;
        }
        counts[byte as usize] += 1;
        length += 1.0;
    }
    let entropy = counts
        .into_iter()
        .filter(|count| *count > 0)
        .map(|count| {
            let probability = count as f64 / length;
            -probability * probability.log2()
        })
        .sum::<f64>();
    entropy >= 3.5
}

#[cfg(test)]
mod tests {

    use super::*;
    use serde_json::json;

    #[cfg(unix)]
    const TEST_REPO: &str = "/repo";
    #[cfg(windows)]
    const TEST_REPO: &str = r"C:\repo";
    #[cfg(unix)]
    const TEST_REPO_LIB: &str = "/repo/src/lib.rs";
    #[cfg(windows)]
    const TEST_REPO_LIB: &str = r"C:\repo\src\lib.rs";
    #[cfg(unix)]
    const TEST_REPO_MAIN: &str = "/repo/src/main.rs";
    #[cfg(windows)]
    const TEST_REPO_MAIN: &str = r"C:\repo\src\main.rs";
    #[cfg(unix)]
    const TEST_REPO_SRC: &str = "/repo/src";
    #[cfg(windows)]
    const TEST_REPO_SRC: &str = r"C:\repo\src";
    #[cfg(unix)]
    const TEST_OPROOT: &str = "/tmp/herdr-oproot";
    #[cfg(windows)]
    const TEST_OPROOT: &str = r"C:\tmp\herdr-oproot";
    #[cfg(unix)]
    const TEST_ELSEWHERE: &str = "/tmp/herdr-elsewhere/x.md";
    #[cfg(windows)]
    const TEST_ELSEWHERE: &str = r"C:\tmp\herdr-elsewhere\x.md";
    #[cfg(unix)]
    const TEST_LABELROOT: &str = "/tmp/herdr-labelroot";
    #[cfg(windows)]
    const TEST_LABELROOT: &str = r"C:\tmp\herdr-labelroot";

    /// user pays no capture cost for calls that cannot journal work | Given a
    /// tool call whose arguments carry none of the scope keys | When the cheap
    /// pre-check runs | Then it reports "no capture" and the full event builder
    /// agrees for every tool name, while canonical scope arguments still pass
    /// the pre-check (no false negatives).
    #[test]
    fn may_record_matches_the_event_builder_for_scope_free_calls() {
        let topology = json!({
            "workspaces": [{
                "workspace_id": "w1",
                "worktree": {"path": "/tmp/wt", "root": "/tmp/wt"}
            }],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": "/tmp/wt"}]
        });
        let tool_names = [
            "herdr_methods",
            "herdr_inspect",
            "herdr_fs_read",
            "herdr_fs_grep",
            "herdr_git",
            "herdr_prompt",
            "herdr_exec",
            "herdr_call",
            "herdr_since",
            "herdr_skill",
        ];
        let scope_free = [
            json!({}),
            json!({"query": "flaky"}),
            json!({"method": "session.list"}),
            json!({"pane": null}),
            json!({"options": {"deep": true}}),
        ];
        for name in tool_names {
            for arguments in &scope_free {
                assert!(
                    !may_record_tool_call(name, arguments),
                    "no scope key must short-circuit: {name} {arguments}"
                );
                assert!(
                    event_for_tool_call(name, arguments, &topology).is_none(),
                    "the event builder must agree there is nothing to record: {name} {arguments}"
                );
            }
        }

        // Canonical scope arguments keep the capture path enabled.
        for arguments in [
            json!({"path": "/tmp/wt/file"}),
            json!({"cwd": "/tmp/wt"}),
            json!({"workspace": "w1"}),
            json!({"pane": "w1:p1"}),
            json!({"target": "w1:p1"}),
            json!({"params": "{\"path\":\"/tmp/wt\"}"}),
        ] {
            assert!(
                may_record_tool_call("herdr_exec", &arguments),
                "scope arguments must not be short-circuited: {arguments}"
            );
        }
        assert!(
            !may_record_tool_call(
                "herdr_call",
                &json!({"method": "work.pickup", "params": {"cwd": "/tmp/wt"}})
            ),
            "work.pickup stays excluded exactly like the event builder"
        );
    }

    /// user keeps journaled work events for managed-project calls | Given a
    /// managed root and a tool call that names it | When the capture pre-check
    /// and the event builder both run | Then the pre-check allows the call and
    /// the recorded event keeps the same scope, kind and provider as before the
    /// hot-path short-circuit existed.
    #[test]
    fn managed_project_tool_calls_still_journal_the_same_event() {
        let snapshot = test_snapshot();
        for (tool, arguments, kind) in [
            (
                "herdr_fs_write",
                json!({"path": TEST_REPO_LIB, "content": "x"}),
                "edit",
            ),
            (
                "herdr_exec",
                json!({"project_root": TEST_REPO, "command": "cargo test"}),
                "command",
            ),
            (
                "herdr_git",
                json!({"cwd": TEST_REPO, "args": ["status"]}),
                "git",
            ),
        ] {
            assert!(
                may_record_tool_call(tool, &arguments),
                "managed call must stay on the capture path: {tool}"
            );
            let event = event_for_tool_call(tool, &arguments, &snapshot)
                .unwrap_or_else(|| panic!("managed call must journal an event: {tool}"));
            assert_eq!(event.worktree, TEST_REPO, "{tool}");
            assert_eq!(event.kind, kind, "{tool}");
            assert_eq!(event.provider, "herdr-mcp", "{tool}");
            assert!(event.project_ref.contains("repo"), "{tool}");
            assert!(!event.summary.is_empty(), "{tool}");
        }
    }

    #[test]
    fn user_sees_tool_calls_classified_by_public_name_and_call_prefix() {
        assert_eq!(classify("herdr_exec_start", &json!({})), "command");
        assert_eq!(classify("herdr_fs_patch", &json!({})), "edit");
        assert_eq!(classify("herdr_fs_grep", &json!({})), "read");
        assert_eq!(classify("herdr_git", &json!({})), "git");
        assert_eq!(classify("herdr_prompt", &json!({})), "dispatch");
        assert_eq!(
            classify("herdr_call", &json!({"method": "continuity.resume"})),
            "call:continuity"
        );
        assert_eq!(classify("herdr_inspect", &json!({})), "tool");
    }

    #[test]
    fn user_secrets_are_removed_before_journal_storage() {
        let private_key = "-----BEGIN PRIVATE KEY-----\nabc123\n-----END PRIVATE KEY-----";
        let random = "xP9mQ2vL7sN4kR8tY1wC6dF3hJ5uB0zA";
        let random_hex = "c81e728d9d4c2f636f067f89cc14862c9a1b2c3d4e5f6071";
        let input = format!(
            "Authorization: Bearer abc.def password=hunter2 token='hidden' sk-abcdefghijklmnopqrstuvwxyz ghp_abcdefghijklmnopqrstuvwxyz github_pat_abcdefghijklmnopqrstuvwxyz123 xoxb-1234567890-secret AKIAIOSFODNN7EXAMPLE {private_key} opaque={random} hex={random_hex} fetch=https://ci-user:pw-hunter@example.invalid/repo"
        );
        let output = redact(&input);
        for secret in [
            "abc.def",
            "hunter2",
            "hidden",
            "sk-abcdefghijklmnopqrstuvwxyz",
            "ghp_abcdefghijklmnopqrstuvwxyz",
            "github_pat_abcdefghijklmnopqrstuvwxyz123",
            "xoxb-1234567890-secret",
            "AKIAIOSFODNN7EXAMPLE",
            "abc123",
            random,
            random_hex,
            "pw-hunter",
            "ci-user:pw-hunter",
        ] {
            assert!(!output.contains(secret), "secret remained: {secret}");
        }
        assert!(output.contains(REDACTED));
        assert!(
            output.contains("https://[REDACTED]@example.invalid/repo"),
            "{output}"
        );
    }

    fn test_snapshot() -> Value {
        json!({
            "workspaces": [{
                "workspace_id": "w1",
                "worktree": {
                    "checkout_path": TEST_REPO,
                    "repo_root": TEST_REPO,
                    "repo_key": "github.com/example/repo"
                }
            }],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": TEST_REPO_SRC}],
            "agents": []
        })
    }

    #[test]
    fn user_tool_call_is_scoped_to_a_managed_worktree_and_pickup_is_excluded() {
        let snapshot = test_snapshot();
        let event = event_for_tool_call(
            "herdr_fs_write",
            &json!({"path": TEST_REPO_MAIN, "content": "secret=hidden"}),
            &snapshot,
        )
        .expect("managed path should resolve");
        assert_eq!(event.project_ref, "git:github.com/example/repo");
        assert_eq!(event.worktree, TEST_REPO);
        assert_eq!(event.kind, "edit");
        assert_eq!(event.source_ref, "mcp:herdr_fs_write");
        assert!(!event.summary.contains("hidden"));
        assert!(event_for_tool_call("herdr_inspect", &json!({}), &snapshot).is_none());
        let prompt = event_for_tool_call(
            "herdr_prompt",
            &json!({"target": "w1:p1", "text": "## Handoff context\n\nold\n\n---\n\nreal task"}),
            &snapshot,
        )
        .expect("herdr_prompt target pane should resolve its worktree");
        assert_eq!(prompt.worktree, TEST_REPO);
        assert!(prompt.summary.contains("real task"));
        assert!(!prompt.summary.contains("Handoff context"));
        assert!(
            event_for_tool_call(
                "herdr_call",
                &json!({"method": "work.pickup", "params": "{\"cwd\":\"/repo\"}"}),
                &snapshot,
            )
            .is_none()
        );
    }

    /// user tool call in a vcs-less folder | Given a live pane cwd that is
    /// not a Git repo (an operational root proven by the topology) | When a
    /// tool call under it is captured | Then the event scopes to the folder
    /// itself with a dir:-prefixed project key.
    #[test]
    fn user_tool_call_in_a_vcs_less_operational_folder_is_captured() {
        // Short path on purpose: / and - are in the high-entropy charset, so
        // a >=32-char path token would be redacted before scope resolution.
        let root = Path::new(TEST_OPROOT);
        std::fs::create_dir_all(root).unwrap();
        let snapshot = json!({
            "panes": [{
                "pane_id": "w1:p1",
                "workspace_id": "w1",
                "cwd": root.to_string_lossy()
            }],
            "agents": []
        });
        let event = event_for_tool_call(
            "herdr_fs_write",
            &json!({"path": root.join("notes.md").to_string_lossy()}),
            &snapshot,
        )
        .expect("operational root should resolve");
        assert_eq!(event.worktree, root.to_string_lossy());
        assert_eq!(event.project_ref, format!("dir:{}", root.to_string_lossy()));
        // The pane-only path resolves through the workspace as well.
        let via_pane = event_for_tool_call("herdr_exec", &json!({"pane_id": "w1:p1"}), &snapshot)
            .expect("operational workspace fallback should resolve");
        assert_eq!(via_pane.worktree, root.to_string_lossy());
        // Outside the folder stays uncaptured.
        assert!(
            event_for_tool_call(
                "herdr_fs_write",
                &json!({"path": TEST_ELSEWHERE}),
                &snapshot,
            )
            .is_none()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// user command that changes directory | Given /repo as the resolved
    /// project | When the command contains a `cd`/`pushd`/`popd` word
    /// anywhere, whatever the target, the separators or the quoting | Then
    /// the cwd is unknown and the call is not attributed to /repo.
    #[test]
    fn user_command_that_changes_directory_is_not_attributed() {
        let event = |command: &str| {
            event_for_tool_call(
                "herdr_exec",
                &json!({"project_root": TEST_REPO, "command": command}),
                &test_snapshot(),
            )
        };
        for changed in [
            "cd /repo/src && ls",
            "cd ~/Documents/novos-cockpit && ls",
            "FOO=1 cd /x",
            "if true; then cd /x; fi",
            "x;cd /x",
            "pushd /x",
            "popd",
            // Quoting and operators split words, so these are still `cd`.
            "echo \"cd /x\"",
            "(cd /x)",
            "cd",
        ] {
            assert!(event(changed).is_none(), "must drop: {changed}");
        }
    }

    /// user structured command that changes directory | Given /repo as the
    /// resolved project | When the `cd` hides in `program`, in a string of
    /// `args`, or in `steps[].program` / `steps[].args[]` instead of the
    /// freeform `command` text | Then the cwd is still unknown and the call is
    /// not attributed to /repo.
    #[test]
    fn user_structured_command_that_changes_directory_is_not_attributed() {
        for arguments in [
            json!({"project_root": TEST_REPO, "program": "cd"}),
            json!({"project_root": TEST_REPO, "program": "sh", "args": ["-c", "cd /other && ls"]}),
            json!({"project_root": TEST_REPO, "program": "bash", "args": ["-lc", "pushd /x"]}),
        ] {
            assert!(
                event_for_tool_call("herdr_exec_start", &arguments, &test_snapshot()).is_none(),
                "must drop: {arguments}"
            );
        }
        assert!(
            event_for_tool_call(
                "herdr_exec",
                &json!({
                    "project_root": TEST_REPO,
                    "steps": [{"program": "bash", "args": ["-c", "cd /x"]}]
                }),
                &test_snapshot(),
            )
            .is_none(),
            "must drop steps whose program changes directory"
        );
        assert!(
            event_for_tool_call(
                "herdr_exec",
                &json!({"project_root": TEST_REPO, "steps": [{"program": "cd"}]}),
                &test_snapshot(),
            )
            .is_none(),
            "must drop a step whose program is cd"
        );
        let kept = event_for_tool_call(
            "herdr_exec_start",
            &json!({"project_root": TEST_REPO, "program": "ls", "args": [TEST_REPO]}),
            &test_snapshot(),
        )
        .expect("a directory-stable program/args invocation keeps its event");
        assert_eq!(kept.worktree, TEST_REPO);
        let steps_kept = event_for_tool_call(
            "herdr_exec",
            &json!({
                "project_root": TEST_REPO,
                "steps": [{"program": "git", "args": ["-C", TEST_REPO, "status"]}]
            }),
            &test_snapshot(),
        )
        .expect("directory-stable steps keep their event");
        assert_eq!(steps_kept.worktree, TEST_REPO);
    }

    /// user command without a directory change | Given /repo as the resolved
    /// project | When the command mentions no `cd`/`pushd`/`popd` word, even
    /// with a path argument or a `-C` chdir flag | Then the resolved
    /// workspace stays authoritative and the call is journaled.
    #[test]
    fn user_command_without_directory_change_keeps_its_event() {
        for command in ["ls /repo/src", "echo abcd", "git -C /repo status"] {
            let captured = event_for_tool_call(
                "herdr_exec",
                &json!({"project_root": TEST_REPO, "command": command}),
                &test_snapshot(),
            )
            .unwrap_or_else(|| panic!("must keep: {command}"));
            assert_eq!(captured.worktree, TEST_REPO);
        }
    }

    /// herdr_exec targeting a workspace by LABEL | Given a workspace whose
    /// label differs from its id | When herdr_exec names it by label | Then
    /// the call is journaled under that workspace's project.
    #[test]
    fn user_exec_targeting_workspace_by_label_is_captured() {
        let root = Path::new(TEST_LABELROOT);
        std::fs::create_dir_all(root).unwrap();
        let snapshot = json!({
            "workspaces": [{"workspace_id": "w7", "label": "relay-e2e"}],
            "panes": [{"pane_id": "w7:p1", "workspace_id": "w7", "cwd": root.to_string_lossy()}],
            "agents": []
        });
        let by_label = event_for_tool_call(
            "herdr_exec",
            &json!({"workspace": "relay-e2e", "command": "echo hi"}),
            &snapshot,
        )
        .expect("label target should resolve to its workspace project");
        assert_eq!(by_label.worktree, root.to_string_lossy());
        let by_id = event_for_tool_call(
            "herdr_exec",
            &json!({"workspace": "w7", "command": "x"}),
            &snapshot,
        )
        .expect("id target still resolves");
        assert_eq!(by_id.worktree, by_label.worktree);
        assert!(
            event_for_tool_call(
                "herdr_exec",
                &json!({"workspace": "nope", "command": "x"}),
                &snapshot
            )
            .is_none()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn user_json_embedded_secrets_never_reach_the_stored_summary() {
        // Quoted-key JSON forms embedded in salient string arguments.
        let embedded = event_for_tool_call(
            "herdr_prompt",
            &json!({
                "prompt": "apply config {\"password\":\"hunter2\", \"api_key\": \"sq-topsecret-\", 'token': 'zz-hidden-token'} done",
                "path": TEST_REPO_MAIN
            }),
            &test_snapshot(),
        )
        .expect("managed path should resolve");
        for secret in ["hunter2", "sq-topsecret-", "zz-hidden-token"] {
            assert!(
                !embedded.summary.contains(secret),
                "secret leaked into summary: {secret}"
            );
        }
        assert!(embedded.summary.contains(REDACTED));

        // Sensitive-named keys in nested argument objects are redacted
        // structurally, whatever the value format.
        let structured = event_for_tool_call(
            "tool",
            &json!({
                "path": TEST_REPO_MAIN,
                "query": {
                    "password": "hunter2-nested",
                    "api_key": "sq-nested-secret",
                    "nested": [1, {"private_key": "key-material-zzz"}]
                }
            }),
            &test_snapshot(),
        )
        .expect("managed path should resolve");
        for secret in ["hunter2-nested", "sq-nested-secret", "key-material-zzz"] {
            assert!(
                !structured.summary.contains(secret),
                "secret leaked into summary: {secret}"
            );
        }
        assert!(structured.summary.contains(REDACTED));
    }

    #[test]
    fn user_summary_is_bounded_and_redacted() {
        let summary = summarize(
            "herdr_exec",
            &json!({"command": format!("echo token=hidden {}", "x".repeat(500))}),
        );
        assert!(summary.chars().count() <= WORK_SUMMARY_MAX_CHARS);
        assert!(!summary.contains("hidden"));
    }

    #[test]
    fn user_oversized_arguments_stay_bounded_without_panicking() {
        // >70k chars of one repeated byte: previously overflowed the u16
        // entropy counter and panicked in debug builds.
        let big = "a".repeat(140_000);
        let event = event_for_tool_call(
            "herdr_exec",
            &json!({"path": TEST_REPO, "command": big}),
            &test_snapshot(),
        )
        .expect("managed path should resolve");
        assert!(event.summary.chars().count() <= WORK_SUMMARY_MAX_CHARS);
        let redacted = redact(&"b".repeat(140_000));
        assert!(redacted.chars().count() <= REDACT_INPUT_MAX_CHARS + 1);
    }

    #[test]
    fn routine_readonly_tools_and_polling_commands_are_filtered_at_ingestion() {
        let snapshot = test_snapshot();
        for (tool, args) in [
            ("herdr_fs_read", json!({"path": TEST_REPO_MAIN})),
            (
                "herdr_fs_grep",
                json!({"path": TEST_REPO, "pattern": "foo"}),
            ),
            ("herdr_fs_list", json!({"path": TEST_REPO})),
            (
                "herdr_exec_read",
                json!({"workspace": "w1", "session_id": "s1"}),
            ),
            ("herdr_inspect", json!({"workspace": "w1"})),
            (
                "herdr_exec",
                json!({"project_root": TEST_REPO, "command": "hc wait t1"}),
            ),
            (
                "herdr_exec",
                json!({"project_root": TEST_REPO, "command": "hc read t1"}),
            ),
            (
                "herdr_exec",
                json!({"project_root": TEST_REPO, "command": "sleep 5"}),
            ),
        ] {
            assert!(
                !may_record_tool_call(tool, &args),
                "expected {tool} {args} to be filtered in may_record_tool_call"
            );
            assert!(
                event_for_tool_call(tool, &args, &snapshot).is_none(),
                "expected {tool} {args} to be filtered in event_for_tool_call"
            );
        }

        // Compound command with real work must NOT be dropped.
        let compound = json!({"project_root": TEST_REPO, "command": "hc wait t1 && cargo test"});
        assert!(may_record_tool_call("herdr_exec", &compound));
        assert!(event_for_tool_call("herdr_exec", &compound, &snapshot).is_some());
    }
}

#[cfg(test)]
mod redact_idempotence_tests {
    #[test]
    fn known_token_after_assignment_is_not_double_bracketed() {
        let out = super::redact("echo token=ghp_FAKEe2eTOKEN1234567890abcdefABCDEF12 && ls");
        assert_eq!(out, "echo token=[REDACTED] && ls");
    }
}

#[cfg(test)]
mod strip_handoff_tests {
    use super::strip_handoff_context;

    #[test]
    fn injected_handoff_block_is_stripped() {
        let injected = "## Handoff context\n\n## Recent\n- [read] x\n\n---\n\ndo the next thing";
        assert_eq!(
            strip_handoff_context(injected).as_deref(),
            Some("do the next thing")
        );
        assert_eq!(
            strip_handoff_context("## Handoff context\n\nonly handoff\n\n---\n\n  "),
            None
        );
        assert_eq!(
            strip_handoff_context("## Handoff context\n\nno separator"),
            None
        );
        assert_eq!(
            strip_handoff_context("plain prompt").as_deref(),
            Some("plain prompt")
        );
        assert_eq!(strip_handoff_context("   "), None);
    }

    #[test]
    fn herdr_prompt_audit_drops_injected_block() {
        let event = super::event_for_tool_call(
            "herdr_prompt",
            &serde_json::json!({"prompt": "## Handoff context\n\nold\n\n---\n\nreal task", "cwd": "/repo"}),
            &serde_json::json!({}),
        );
        if let Some(event) = event {
            assert!(!event.summary.contains("Handoff context"));
        }
    }
}

#[cfg(test)]
mod bounded_scope_tests {
    use super::*;
    use serde_json::json;

    struct CaptureResolutionFaultGuard;

    impl CaptureResolutionFaultGuard {
        fn new() -> Self {
            crate::fs_security::clear_resolution_faults();
            Self
        }
    }

    impl Drop for CaptureResolutionFaultGuard {
        fn drop(&mut self) {
            crate::fs_security::clear_resolution_faults();
        }
    }

    /// user tool call capture rejects escape and timeout while capturing
    /// ordinary projects | Given an ordinary operational root and an unrelated
    /// root whose resolution times out | When tool calls target an ordinary
    /// path, a parent traversal, a symlink escape, or a timed-out candidate |
    /// Then the ordinary project still captures, unrelated timed-out roots do
    /// not interfere, and traversal/symlink/timeout candidates return None.
    #[test]
    fn user_tool_call_capture_rejects_escape_and_timeout_while_capturing_ordinary_projects() {
        let _fault_guard = CaptureResolutionFaultGuard::new();
        let base =
            std::env::temp_dir().join(format!("herdr-capture-bounded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ordinary = base.join("ordinary");
        let other_root = base.join("other_root");
        std::fs::create_dir_all(&ordinary).unwrap();
        std::fs::create_dir_all(&other_root).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        let base = std::fs::canonicalize(&base).unwrap();
        let ordinary = std::fs::canonicalize(&ordinary).unwrap();
        let other_root = std::fs::canonicalize(&other_root).unwrap();

        let snapshot = json!({
            "panes": [
                {"pane_id": "w1:p1", "workspace_id": "w1", "cwd": ordinary.to_string_lossy()},
                {"pane_id": "w2:p1", "workspace_id": "w2", "cwd": other_root.to_string_lossy()}
            ],
            "agents": []
        });

        // Unrelated root times out: ordinary project must still capture cleanly.
        crate::fs_security::inject_resolution_fault(
            &other_root,
            0,
            crate::fs_security::ResolvedPath::TimedOut,
        );
        let ok_child = ordinary.join("notes.md");
        let captured = event_for_tool_call(
            "herdr_fs_write",
            &json!({"path": ok_child.to_string_lossy()}),
            &snapshot,
        )
        .expect("ordinary project capture must succeed despite unrelated root timeout");
        assert_eq!(captured.worktree, ordinary.to_string_lossy());

        // `..` traversal outside the ordinary root is rejected lexically.
        let dotdot = ordinary.join("../outside/secret.txt");
        assert!(
            event_for_tool_call(
                "herdr_fs_write",
                &json!({"path": dotdot.to_string_lossy()}),
                &snapshot,
            )
            .is_none()
        );

        // Symlink escape (both direct target and non-existent child) is rejected.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = std::fs::canonicalize(base.join("outside")).unwrap();
            let escape_dir = ordinary.join("escape");
            symlink(&outside, &escape_dir).unwrap();
            assert!(
                event_for_tool_call(
                    "herdr_fs_write",
                    &json!({"path": escape_dir.to_string_lossy()}),
                    &snapshot,
                )
                .is_none()
            );
            assert!(
                event_for_tool_call(
                    "herdr_fs_write",
                    &json!({"path": escape_dir.join("new.txt").to_string_lossy()}),
                    &snapshot,
                )
                .is_none()
            );
        }

        // Resolution timeout on the candidate itself fails closed without workspace fallback.
        let timed_child = ordinary.join("gated.txt");
        crate::fs_security::inject_resolution_fault(
            &timed_child,
            0,
            crate::fs_security::ResolvedPath::TimedOut,
        );
        assert!(
            event_for_tool_call(
                "herdr_fs_write",
                &json!({"workspace": "w1", "path": timed_child.to_string_lossy()}),
                &snapshot,
            )
            .is_none()
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// user unvalidated topology project does not block workspace fallback |
    /// Given a validated workspace project and an unvalidated $HOME pane in
    /// the live topology | When a tool call targets a path under $HOME outside
    /// validated roots with the validated workspace | Then capture falls back
    /// to that workspace instead of dropping the event.
    #[test]
    fn user_unvalidated_topology_project_does_not_block_workspace_fallback() {
        let _env_guard = crate::test_env::lock();
        let base = std::env::temp_dir().join(format!(
            "herdr-capture-unvalidated-fallback-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let fake_home = base.join("home");
        let proj = fake_home.join("proj");
        let outside = fake_home.join("outside");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let fake_home = std::fs::canonicalize(&fake_home).unwrap();
        let proj = std::fs::canonicalize(&proj).unwrap();
        let outside = std::fs::canonicalize(&outside).unwrap();

        struct RestoreHome(Option<std::ffi::OsString>);
        impl Drop for RestoreHome {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(prev) => unsafe { std::env::set_var("HOME", prev) },
                    None => unsafe { std::env::remove_var("HOME") },
                }
            }
        }
        let _home_restore = RestoreHome(std::env::var_os("HOME"));
        unsafe {
            std::env::set_var("HOME", &fake_home);
        }

        let snapshot = json!({
            "panes": [
                {"pane_id": "w1:p1", "workspace_id": "w1", "cwd": proj.to_string_lossy()},
                {"pane_id": "w2:p1", "workspace_id": "w2", "cwd": fake_home.to_string_lossy()}
            ],
            "agents": []
        });

        let captured = event_for_tool_call(
            "herdr_fs_write",
            &json!({"workspace": "w1", "path": outside.join("note.txt").to_string_lossy()}),
            &snapshot,
        )
        .expect("unvalidated $HOME project must not block explicit workspace fallback");
        assert_eq!(captured.worktree, proj.to_string_lossy());

        let _ = std::fs::remove_dir_all(&base);
    }

    /// user nested root timeout does not fall through to parent or workspace |
    /// Given nested operational roots A ⊃ B | When resolving root B itself
    /// times out | Then paths under B fail closed (even when A's workspace is
    /// passed) while paths directly under A continue capturing.
    #[test]
    fn user_nested_root_timeout_does_not_fall_through_to_parent_or_workspace() {
        let _fault_guard = CaptureResolutionFaultGuard::new();
        let base = std::env::temp_dir().join(format!(
            "herdr-capture-nested-timeout-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let parent = base.join("parent");
        let child = parent.join("child");
        std::fs::create_dir_all(&child).unwrap();
        let parent = std::fs::canonicalize(&parent).unwrap();
        let child = std::fs::canonicalize(&child).unwrap();

        let snapshot = json!({
            "panes": [
                {"pane_id": "w1:p1", "workspace_id": "w1", "cwd": parent.to_string_lossy()},
                {"pane_id": "w2:p1", "workspace_id": "w2", "cwd": child.to_string_lossy()}
            ],
            "agents": []
        });

        crate::fs_security::inject_resolution_fault(
            &child,
            0,
            crate::fs_security::ResolvedPath::TimedOut,
        );

        let child_file = child.join("file.txt");
        assert!(
            event_for_tool_call(
                "herdr_fs_write",
                &json!({"path": child_file.to_string_lossy()}),
                &snapshot,
            )
            .is_none()
        );
        assert!(
            event_for_tool_call(
                "herdr_fs_write",
                &json!({"workspace": "w1", "path": child_file.to_string_lossy()}),
                &snapshot,
            )
            .is_none()
        );

        let parent_file = parent.join("other.txt");
        let captured = event_for_tool_call(
            "herdr_fs_write",
            &json!({"path": parent_file.to_string_lossy()}),
            &snapshot,
        )
        .expect("parent root outside timed-out child must still capture");
        assert_eq!(captured.worktree, parent.to_string_lossy());

        let _ = std::fs::remove_dir_all(&base);
    }
}
