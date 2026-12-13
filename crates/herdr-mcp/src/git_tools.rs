use crate::child_process;
use crate::fs_security;
use serde_json::{Map, Value, json};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

const DEFAULT_MAX_BYTES: usize = 65_536;
const MAX_BYTES: usize = 512_000;
const DEFAULT_LOG_COUNT: u64 = 20;
const MAX_LOG_COUNT: u64 = 100;
const TIMEOUT: Duration = Duration::from_secs(15);
const STATUS_COMPACT_AFTER: usize = 24;
const DIFF_COMPACT_AFTER_FILES: usize = 8;
const DIFF_COMPACT_AFTER_BYTES: usize = 8192;
const LOG_COMPACT_AFTER: usize = 40;
// Untracked workspace changes surfaced on `action=diff` when not staged. Git
// cannot diff an untracked file, so we expose bounded structured metadata
// (path, size, kind, truncation indicator) instead of fabricating a unified
// diff. Sampling is capped so classification stays bounded for huge files.
const UNTRACKED_SAMPLE_BYTES: usize = 8192;
const UNTRACKED_MAX_FILES: usize = 1000;
const UNTRACKED_STATUS_BUDGET: usize = 512 * 1024;

pub fn run(snapshot: &Value, args: &Value) -> Value {
    let root_input = match required_str(args, "root") {
        Ok(value) => value,
        Err(error) => return error,
    };
    let action = match required_str(args, "action") {
        Ok(value @ ("status" | "diff" | "log" | "identity")) => value,
        Ok(_) => return invalid("action must be one of status, diff, log, identity"),
        Err(error) => return error,
    };
    let managed = match fs_security::validate_existing(snapshot, root_input) {
        Ok(value) => value,
        Err(error) => return error,
    };
    run_validated(managed, action, args)
}

pub fn run_with_topology(topology: &crate::projects::ProjectTopology, args: &Value) -> Value {
    let root_input = match required_str(args, "root") {
        Ok(value) => value,
        Err(error) => return error,
    };
    let action = match required_str(args, "action") {
        Ok(value @ ("status" | "diff" | "log" | "identity")) => value,
        Ok(_) => return invalid("action must be one of status, diff, log, identity"),
        Err(error) => return error,
    };
    let managed = match fs_security::validate_existing_with_topology(topology, root_input) {
        Ok(value) => value,
        Err(error) => return error,
    };
    run_validated(managed, action, args)
}

pub(crate) fn run_with_snapshot_and_topology(
    snapshot: &Value,
    topology: &crate::projects::ProjectTopology,
    args: &Value,
) -> Value {
    let root_input = match required_str(args, "root") {
        Ok(value) => value,
        Err(error) => return error,
    };
    let action = match required_str(args, "action") {
        Ok(value @ ("status" | "diff" | "log" | "identity")) => value,
        Ok(_) => return invalid("action must be one of status, diff, log, identity"),
        Err(error) => return error,
    };
    let managed = match fs_security::validate_existing_with_snapshot_and_topology(
        snapshot, topology, root_input,
    ) {
        Ok(value) => value,
        Err(error) => return error,
    };
    run_validated(managed, action, args)
}

fn run_validated(managed: fs_security::ManagedPath, action: &str, args: &Value) -> Value {
    if !managed.root.is_dir() {
        return json!({"ok": false, "reason": "not_a_git_repo", "root": managed.root.to_string_lossy()});
    }
    let budget = match optional_usize(args, "max_bytes", 1, MAX_BYTES) {
        Ok(value) => value.unwrap_or(DEFAULT_MAX_BYTES),
        Err(error) => return error,
    };
    let staged = match optional_bool(args, "staged") {
        Ok(value) => value.unwrap_or(false),
        Err(error) => return error,
    };
    let max_count = match optional_u64(args, "max_count", 1, MAX_LOG_COUNT) {
        Ok(value) => value.unwrap_or(DEFAULT_LOG_COUNT),
        Err(error) => return error,
    };
    let path = match optional_str(args, "path") {
        Ok(value) => value,
        Err(error) => return error,
    };

    if action == "identity" {
        return git_identity(&managed.root);
    }

    let mut safe_diff_target: Option<PathBuf> = None;
    let mut command_args = Vec::<String>::new();
    match action {
        "status" => command_args.extend(["status".into(), "--porcelain".into(), "-b".into()]),
        "diff" => {
            command_args.push("diff".into());
            if staged {
                command_args.push("--staged".into());
            }
            if let Some(path) = path {
                let safe_path = match safe_diff_path(&managed.root, path) {
                    Ok(value) => value,
                    Err(error) => return error,
                };
                safe_diff_target = Some(safe_path.clone());
                command_args.push("--".into());
                command_args.push(safe_path.to_string_lossy().into_owned());
            }
        }
        "log" => command_args.extend([
            "log".into(),
            format!("-n{max_count}"),
            "--oneline".into(),
            "--decorate".into(),
        ]),
        _ => unreachable!(),
    }

    let result = match run_git(&managed.root, &command_args, budget, TIMEOUT) {
        Ok(value) => value,
        Err(message) => {
            return crate::macos_permissions::git_failure_to_value(&managed.root, action, message);
        }
    };
    let mut output = Map::new();
    output.insert("ok".to_owned(), json!(result.exit_code == 0));
    output.insert("root".to_owned(), json!(managed.root.to_string_lossy()));
    output.insert("action".to_owned(), json!(action));
    output.insert("exit_code".to_owned(), json!(result.exit_code));
    output.insert("truncated".to_owned(), json!(result.truncated));
    output.insert("output".to_owned(), json!(result.stdout));
    if action == "status"
        && !result.truncated
        && let Some(compact) = compact_git_status(&result.stdout)
    {
        output.insert("counts".to_owned(), compact.counts);
        if compact.files > STATUS_COMPACT_AFTER {
            output.insert("output".to_owned(), json!(compact.grouped));
            output.insert("compacted".to_owned(), json!(true));
        }
    }
    if action == "diff"
        && result.exit_code == 0
        && !result.truncated
        && let Some(compact) = compact_git_diff(&result.stdout)
    {
        output.insert("counts".to_owned(), compact.counts);
        if compact.files > DIFF_COMPACT_AFTER_FILES
            || result.stdout.len() > DIFF_COMPACT_AFTER_BYTES
        {
            output.insert("output".to_owned(), json!(compact.grouped));
            output.insert("compacted".to_owned(), json!(true));
        }
    }
    if action == "log"
        && result.exit_code == 0
        && !result.truncated
        && let Some(compact) = compact_git_log(&result.stdout)
    {
        output.insert("counts".to_owned(), compact.counts);
        if compact.commits > LOG_COMPACT_AFTER {
            output.insert("output".to_owned(), json!(compact.grouped));
            output.insert("compacted".to_owned(), json!(true));
        }
    }
    // `git diff` cannot represent untracked files. When the caller asks for the
    // working-tree diff (staged=false), surface untracked changes as bounded
    // metadata. A staged diff stays strictly staged-only: it must NOT include
    // untracked files.
    if action == "diff" && !staged && result.exit_code == 0 {
        match collect_untracked(&managed.root, safe_diff_target.as_ref()) {
            Ok((untracked, listing_truncated)) => {
                let metadata: Vec<Value> = untracked
                    .iter()
                    .map(|file| {
                        json!({
                            "path": file.path,
                            "size": file.size,
                            "kind": file.kind,
                            "truncated": file.truncated,
                        })
                    })
                    .collect();
                output.insert("untracked".to_owned(), Value::Array(metadata));
                output.insert("untracked_count".to_owned(), json!(untracked.len()));
                output.insert("untracked_truncated".to_owned(), json!(listing_truncated));
            }
            Err(_) => {
                output.insert("untracked".to_owned(), json!([]));
                output.insert("untracked_count".to_owned(), json!(0));
                output.insert("untracked_error".to_owned(), json!(true));
            }
        }
    }
    if !result.stderr.is_empty() {
        output.insert("stderr".to_owned(), json!(result.stderr));
    }
    crate::macos_permissions::map_fs_git_result(Value::Object(output))
}

struct StatusCompact {
    counts: Value,
    grouped: String,
    files: usize,
}

fn compact_git_status(stdout: &str) -> Option<StatusCompact> {
    let mut branch = String::new();
    let mut entries = Vec::<(String, String)>::new();
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("## ") {
            branch = rest.to_owned();
            continue;
        }
        if line.len() < 4 {
            continue;
        }
        let xy = line[..2].to_owned();
        let rest = line[3..].trim();
        if rest.is_empty() {
            continue;
        }
        let path = rest.rsplit(" -> ").next().unwrap_or(rest);
        entries.push((xy, path.replace('\\', "/")));
    }
    if branch.is_empty() && entries.is_empty() {
        return None;
    }

    let mut modified = 0usize;
    let mut untracked = 0usize;
    let mut deleted = 0usize;
    let mut renamed = 0usize;
    for (xy, _) in &entries {
        if xy == "??" {
            untracked += 1;
        } else if xy.contains('R') {
            renamed += 1;
        } else if xy.contains('D') {
            deleted += 1;
        } else {
            modified += 1;
        }
    }

    let mut groups = std::collections::BTreeMap::<String, Vec<(String, String)>>::new();
    for (xy, path) in &entries {
        let (dir, name) = match path.rsplit_once('/') {
            Some((dir, name)) => (dir.to_owned(), name.to_owned()),
            None => (".".to_owned(), path.clone()),
        };
        groups.entry(dir).or_default().push((xy.clone(), name));
    }

    let mut grouped = String::new();
    if !branch.is_empty() {
        grouped.push_str("## ");
        grouped.push_str(&branch);
        grouped.push('\n');
    }
    for (dir, files) in &groups {
        grouped.push_str(&format!("{dir} ({})\n", files.len()));
        for (xy, name) in files {
            grouped.push_str(&format!(" {xy} {name}\n"));
        }
    }

    Some(StatusCompact {
        counts: json!({
            "branch": branch,
            "files": entries.len(),
            "modified": modified,
            "untracked": untracked,
            "deleted": deleted,
            "renamed": renamed,
        }),
        grouped,
        files: entries.len(),
    })
}

struct DiffFile {
    path: String,
    hunks: usize,
    insertions: usize,
    deletions: usize,
    binary: bool,
}

struct DiffCompact {
    counts: Value,
    grouped: String,
    files: usize,
}

fn compact_git_diff(stdout: &str) -> Option<DiffCompact> {
    let mut files = Vec::<DiffFile>::new();
    let mut current: Option<DiffFile> = None;
    let mut in_hunk = false;
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(file) = current.take() {
                files.push(file);
            }
            current = Some(DiffFile {
                path: parse_diff_git_b_path(rest),
                hunks: 0,
                insertions: 0,
                deletions: 0,
                binary: false,
            });
            in_hunk = false;
            continue;
        }
        let Some(file) = current.as_mut() else {
            continue;
        };
        if line.starts_with("@@ ") {
            file.hunks += 1;
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            if let Some(path) = line.strip_prefix("+++ ") {
                let path = path.split('\t').next().unwrap_or(path).trim();
                if path != "/dev/null" {
                    file.path = strip_diff_prefix(&decode_git_path(path));
                }
                continue;
            }
            if line.starts_with("--- ") {
                continue;
            }
        }
        if line.starts_with("Binary files ") {
            file.binary = true;
            continue;
        }
        if line.starts_with('+') {
            file.insertions += 1;
        } else if line.starts_with('-') {
            file.deletions += 1;
        }
    }
    if let Some(file) = current {
        files.push(file);
    }
    if files.is_empty() {
        return None;
    }

    let insertions: usize = files.iter().map(|file| file.insertions).sum();
    let deletions: usize = files.iter().map(|file| file.deletions).sum();
    let hunks: usize = files.iter().map(|file| file.hunks).sum();

    let mut groups = std::collections::BTreeMap::<String, Vec<&DiffFile>>::new();
    for file in &files {
        let dir = match file.path.rsplit_once('/') {
            Some((dir, _)) => dir.to_owned(),
            None => ".".to_owned(),
        };
        groups.entry(dir).or_default().push(file);
    }

    let mut grouped = String::new();
    for (dir, dir_files) in &groups {
        grouped.push_str(&format!("{dir} ({})\n", dir_files.len()));
        for file in dir_files {
            let name = file
                .path
                .rsplit_once('/')
                .map(|(_, name)| name)
                .unwrap_or(file.path.as_str());
            if file.binary {
                grouped.push_str(&format!(" {name}  binary\n"));
            } else {
                grouped.push_str(&format!(
                    " {name}  +{}/-{}  {} hunks\n",
                    file.insertions, file.deletions, file.hunks
                ));
            }
        }
    }

    Some(DiffCompact {
        counts: json!({
            "files": files.len(),
            "insertions": insertions,
            "deletions": deletions,
            "hunks": hunks,
        }),
        grouped,
        files: files.len(),
    })
}

fn parse_diff_git_b_path(rest: &str) -> String {
    let token = if let Some(idx) = rest.rfind(" \"b/") {
        rest[idx + 1..].trim()
    } else if let Some(idx) = rest.rfind(" b/") {
        rest[idx + 1..].trim()
    } else {
        rest.trim()
    };
    strip_diff_prefix(&decode_git_path(token))
}

fn decode_git_path(raw: &str) -> String {
    let raw = raw.trim();
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        unescape_c_quoted(&raw[1..raw.len() - 1])
    } else {
        raw.to_owned()
    }
}

fn unescape_c_quoted(input: &str) -> String {
    let mut output = String::new();
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            output.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => output.push('\n'),
            Some('t') => output.push('\t'),
            Some('r') => output.push('\r'),
            Some('"') => output.push('"'),
            Some('\\') => output.push('\\'),
            Some(other) => {
                output.push('\\');
                output.push(other);
            }
            None => output.push('\\'),
        }
    }
    output
}

fn strip_diff_prefix(path: &str) -> String {
    path.strip_prefix("b/")
        .or_else(|| path.strip_prefix("a/"))
        .unwrap_or(path)
        .to_owned()
}

/// Bounded metadata for one untracked workspace file surfaced alongside a
/// working-tree `git diff`. We deliberately do not fabricate a unified diff
/// body for untracked files; callers read the raw file when they need content.
struct UntrackedFile {
    path: String,
    size: u64,
    kind: &'static str,
    truncated: bool,
}

fn classify_untracked_file(root: &Path, relative: &Path) -> UntrackedFile {
    let path = relative.to_string_lossy().replace('\\', "/");
    let full = root.join(relative);
    let (size, kind, truncated) = match std::fs::symlink_metadata(&full) {
        Ok(meta) => {
            let size = meta.len();
            if !meta.file_type().is_file() {
                // Never follow untracked symlinks or other special files merely
                // to classify a Git diff. Their presence is visible, but the
                // metadata probe stays inside the repository boundary.
                (size, "unreadable", false)
            } else {
                match sample_classify(&full, size) {
                    Some((kind, truncated)) => (size, kind, truncated),
                    // Metadata readable but the file itself is not openable.
                    None => (size, "unreadable", false),
                }
            }
        }
        // Broken symlink, vanished path, or unreadable metadata.
        Err(_) => (0, "unreadable", false),
    };
    UntrackedFile {
        path,
        size,
        kind,
        truncated,
    }
}

/// Read a bounded prefix to decide text vs binary. Returns (kind, truncated)
/// where truncated is true when the file is larger than the sampled prefix, so
/// callers know classification is approximate but the payload stayed bounded.
fn sample_classify(path: &Path, size: u64) -> Option<(&'static str, bool)> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let sample = size.min(UNTRACKED_SAMPLE_BYTES as u64) as usize;
    let mut buf = vec![0u8; sample];
    let mut read = 0usize;
    loop {
        let n = file.read(&mut buf[read..]).ok()?;
        if n == 0 {
            break;
        }
        read += n;
        if read >= sample {
            break;
        }
    }
    let binary = buf[..read].contains(&0u8);
    let truncated = size > UNTRACKED_SAMPLE_BYTES as u64;
    Some((if binary { "binary" } else { "text" }, truncated))
}

/// Enumerate untracked files under `root` (optionally restricted to `filter`),
/// returning bounded per-file metadata plus whether the listing was truncated.
/// Denied secret paths are excluded and never surfaced.
fn collect_untracked(
    root: &Path,
    filter: Option<&PathBuf>,
) -> Result<(Vec<UntrackedFile>, bool), String> {
    // `--untracked-files=normal` keeps Git's native collapsing of fully
    // untracked directories (they arrive as `?? dir/` records) instead of
    // recursively flattening every file in large unignored output trees —
    // see issue #1071. A caller-supplied `path` filter already scopes the
    // query at a directory they explicitly asked about, so that targeted
    // listing keeps full expansion (`all`).
    let mode = if filter.is_some() { "all" } else { "normal" };
    let mut args = vec![
        "status".to_owned(),
        "--porcelain=v1".to_owned(),
        "-z".to_owned(),
        format!("--untracked-files={mode}"),
        "--no-renames".to_owned(),
    ];
    if let Some(filter) = filter {
        let relative = filter.strip_prefix(root).unwrap_or(filter.as_path());
        args.push("--".to_owned());
        args.push(relative.to_string_lossy().into_owned());
    }
    let result = run_git(root, &args, UNTRACKED_STATUS_BUDGET, TIMEOUT)?;
    let mut files = Vec::new();
    let mut listing_truncated = result.truncated;
    // A byte-budget cut can land in the middle of the final NUL-delimited
    // porcelain record. Never turn that partial path into authoritative file
    // metadata; the explicit listing_truncated flag preserves the uncertainty.
    let complete_stdout = if result.truncated && !result.stdout.ends_with('\0') {
        result
            .stdout
            .rfind('\0')
            .map(|index| &result.stdout[..=index])
            .unwrap_or("")
    } else {
        result.stdout.as_str()
    };
    for entry in complete_stdout.split('\0') {
        if entry.is_empty() || entry.len() < 4 {
            continue;
        }
        if &entry[..2] != "??" {
            continue;
        }
        let rel = &entry[3..];
        if rel.is_empty() {
            continue;
        }
        let rel_path = PathBuf::from(rel);
        if fs_security::denied_secret_path(&root.join(&rel_path)) {
            continue;
        }
        if files.len() >= UNTRACKED_MAX_FILES {
            listing_truncated = true;
            break;
        }
        if rel.ends_with('/') {
            // A directory collapsed by `--untracked-files=normal`: the subtree
            // is intentionally not enumerated or sampled; `kind: "directory"`
            // plus `truncated: true` marks the folded contents.
            files.push(UntrackedFile {
                path: rel.to_owned(),
                size: 0,
                kind: "directory",
                truncated: true,
            });
            continue;
        }
        files.push(classify_untracked_file(root, &rel_path));
    }
    Ok((files, listing_truncated))
}

struct LogCompact {
    counts: Value,
    grouped: String,
    commits: usize,
}

fn compact_git_log(stdout: &str) -> Option<LogCompact> {
    let mut commits = Vec::<(String, String)>::new();
    for line in stdout.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        let (sha, subject) = parse_oneline_log(line)?;
        commits.push((sha, subject));
    }
    if commits.is_empty() {
        return None;
    }

    let mut grouped = String::new();
    for (sha, subject) in &commits {
        grouped.push_str(sha);
        if !subject.is_empty() {
            grouped.push(' ');
            grouped.push_str(subject);
        }
        grouped.push('\n');
    }

    Some(LogCompact {
        counts: json!({ "commits": commits.len() }),
        grouped,
        commits: commits.len(),
    })
}

fn parse_oneline_log(line: &str) -> Option<(String, String)> {
    let (sha, rest) = match line.split_once(' ') {
        Some((sha, rest)) => (sha, rest.trim()),
        None => (line, ""),
    };
    if sha.len() < 4 || !sha.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    let subject = if let Some(inner) = decoration_inner(rest) {
        rest[inner.len() + 2..].trim().to_owned()
    } else {
        rest.to_owned()
    };
    Some((sha.to_owned(), subject))
}

fn decoration_inner(rest: &str) -> Option<&str> {
    let rest = rest.strip_prefix('(')?;
    let end = rest.find(')')?;
    let inner = &rest[..end];
    if inner.contains("HEAD")
        || inner.contains(" -> ")
        || inner.contains("tag:")
        || inner.contains("refs/")
        || inner.contains(", ")
        || inner.starts_with("origin/")
    {
        Some(inner)
    } else {
        None
    }
}

pub fn file_dirty(root: &Path, file: &Path) -> Result<bool, String> {
    let root_real = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let file_real = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let relative = file_real
        .strip_prefix(&root_real)
        .map_err(|_| "file is outside git root".to_owned())?;
    let args = vec![
        "status".to_owned(),
        "--porcelain".to_owned(),
        "--".to_owned(),
        relative.to_string_lossy().into_owned(),
    ];
    let result = run_git(&root_real, &args, 4096, Duration::from_secs(2))?;
    if result.exit_code != 0 {
        return Err(if result.stderr.is_empty() {
            format!("git status exited {}", result.exit_code)
        } else {
            result.stderr
        });
    }
    Ok(!result.stdout.trim().is_empty())
}

/// Return the first dirty path among a set using one `git status` process.
pub fn first_dirty_file(root: &Path, files: &[PathBuf]) -> Result<Option<PathBuf>, String> {
    if files.is_empty() {
        return Ok(None);
    }
    let root_real = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut relatives = Vec::<PathBuf>::new();
    for file in files {
        let file_real = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
        let relative = file_real
            .strip_prefix(&root_real)
            .map_err(|_| "file is outside git root".to_owned())?
            .to_path_buf();
        if !relatives.contains(&relative) {
            relatives.push(relative);
        }
    }
    if relatives.is_empty() {
        return Ok(None);
    }

    let mut args = vec![
        "status".to_owned(),
        "--porcelain=v1".to_owned(),
        "-z".to_owned(),
        "--no-renames".to_owned(),
        "--untracked-files=normal".to_owned(),
        "--".to_owned(),
    ];
    args.extend(
        relatives
            .iter()
            .map(|path| path.to_string_lossy().into_owned()),
    );
    let budget = 4096usize
        .saturating_add(relatives.len().saturating_mul(4096))
        .min(256 * 1024);
    let result = run_git(&root_real, &args, budget, Duration::from_secs(2))?;
    if result.exit_code != 0 {
        return Err(if result.stderr.is_empty() {
            format!("git status exited {}", result.exit_code)
        } else {
            result.stderr
        });
    }
    let Some(entry) = result.stdout.split('\0').find(|entry| !entry.is_empty()) else {
        return Ok(None);
    };
    let Some(reported) = entry.get(3..).filter(|path| !path.is_empty()) else {
        return Err("git status returned malformed porcelain output".to_owned());
    };
    let reported = PathBuf::from(reported);
    let matched = relatives
        .iter()
        .find(|relative| **relative == reported)
        .cloned()
        .unwrap_or(reported);
    Ok(Some(root_real.join(matched)))
}

struct GitResult {
    exit_code: i32,
    stdout: String,
    stderr: String,
    truncated: bool,
}

fn run_git(
    cwd: &Path,
    args: &[String],
    budget: usize,
    timeout: Duration,
) -> Result<GitResult, String> {
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(cwd)
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    child_process::configure_process_group(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot start git: {error}"))?;
    let _registration = child_process::register_owned_child("git", &child);
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "git stdout unavailable".to_owned())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "git stderr unavailable".to_owned())?;
    let stdout_reader = thread::spawn(move || read_capped(stdout, budget.saturating_add(1)));
    let stderr_reader = thread::spawn(move || read_capped(stderr, 2001));
    let status = match child_process::wait_bounded(&mut child, timeout)
        .map_err(|error| format!("cannot wait for git: {error}"))?
    {
        Some(status) => status,
        None => {
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err(format!(
                "git command timed out after {}ms",
                timeout.as_millis()
            ));
        }
    };
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    let truncated = stdout.len() > budget;
    let stdout = String::from_utf8_lossy(&stdout[..stdout.len().min(budget)]).into_owned();
    let stderr = String::from_utf8_lossy(&stderr[..stderr.len().min(2000)]).into_owned();
    Ok(GitResult {
        exit_code: status.code().unwrap_or(1),
        stdout,
        stderr,
        truncated,
    })
}

/// Exact `HEAD` identity for one managed root: fixed `rev-parse` argv executed
/// by the stable broker identity, so the rotating runtime never becomes the
/// TCC client for protected Git metadata and no caller-supplied Git argument
/// reaches this path. `branch` is `null` for a detached HEAD.
fn git_identity(root: &Path) -> Value {
    let failed =
        |message: String| crate::macos_permissions::git_failure_to_value(root, "identity", message);
    let commit = match git_identity_rev_parse(root, &["rev-parse", "HEAD"]) {
        Ok(value) => value,
        Err(message) => return failed(message),
    };
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return failed(format!(
            "git rev-parse HEAD returned invalid object id '{commit}'"
        ));
    }
    let branch = match git_identity_rev_parse(root, &["rev-parse", "--abbrev-ref", "HEAD"]) {
        Ok(value) => value,
        Err(message) => return failed(message),
    };
    let detached = branch == "HEAD";
    json!({
        "ok": true,
        "root": root.to_string_lossy(),
        "action": "identity",
        "commit": commit.to_ascii_lowercase(),
        "branch": (!detached).then_some(branch),
        "detached": detached,
    })
}

fn git_identity_rev_parse(root: &Path, args: &[&str]) -> Result<String, String> {
    let argv = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
    let result = run_git(root, &argv, 4096, TIMEOUT)?;
    if result.exit_code != 0 || result.truncated {
        return Err(format!(
            "git {} exited with status {}: {}",
            args.join(" "),
            result.exit_code,
            result.stderr.trim()
        ));
    }
    let value = result.stdout.trim().to_owned();
    if value.is_empty() {
        return Err(format!("git {} returned no output", args.join(" ")));
    }
    Ok(value)
}

fn read_capped<R: Read>(mut input: R, cap: usize) -> Vec<u8> {
    let mut output = Vec::with_capacity(cap.min(64 * 1024));
    let mut buffer = [0u8; 8192];
    loop {
        let read = match input.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        if output.len() < cap {
            let keep = read.min(cap - output.len());
            output.extend_from_slice(&buffer[..keep]);
        }
    }
    output
}

fn safe_diff_path(root: &Path, input: &str) -> Result<PathBuf, Value> {
    let candidate = if Path::new(input).is_absolute() {
        PathBuf::from(input)
    } else {
        root.join(input)
    };
    let candidate = normalize_lexical(&candidate);
    if !fs_security::path_within(root, &candidate) {
        return Err(
            json!({"ok": false, "reason": "outside_managed_roots", "path": candidate.to_string_lossy()}),
        );
    }
    if fs_security::denied_secret_path(&candidate) {
        return Err(
            json!({"ok": false, "reason": "secret_path_denied", "path": candidate.to_string_lossy()}),
        );
    }
    Ok(candidate)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut output = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                output.pop();
            }
            other => output.push(other.as_os_str()),
        }
    }
    output
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, Value> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(&format!("{key} must be a string")))
}

fn optional_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, Value> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        _ => Err(invalid(&format!("{key} must be a string"))),
    }
}

fn optional_bool(args: &Value, key: &str) -> Result<Option<bool>, Value> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        _ => Err(invalid(&format!("{key} must be a boolean"))),
    }
}

fn optional_usize(args: &Value, key: &str, min: usize, max: usize) -> Result<Option<usize>, Value> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .filter(|value| *value >= min && *value <= max)
        {
            Some(value) => Ok(Some(value)),
            None => Err(invalid(&format!(
                "{key} must be an integer in {min}..={max}"
            ))),
        },
    }
}

fn optional_u64(args: &Value, key: &str, min: u64, max: u64) -> Result<Option<u64>, Value> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value
            .as_u64()
            .filter(|value| *value >= min && *value <= max)
        {
            Some(value) => Ok(Some(value)),
            None => Err(invalid(&format!(
                "{key} must be an integer in {min}..={max}"
            ))),
        },
    }
}

fn invalid(message: &str) -> Value {
    json!({"ok": false, "code": "invalid_params", "message": message})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn diff_path_cannot_escape_root() {
        let root = PathBuf::from("/tmp/project");
        assert!(safe_diff_path(&root, "src/lib.rs").is_ok());
        assert_eq!(
            safe_diff_path(&root, "../secret.txt").unwrap_err()["reason"],
            "outside_managed_roots"
        );
    }
    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn status_runs_only_inside_managed_git_root() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "herdr-mcp-git-tool-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        fs::write(root.join("new.txt"), "new\n").unwrap();
        let snapshot = json!({"panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": root}], "agents": []});
        let result = run(
            &snapshot,
            &json!({"root": root, "action": "status", "max_bytes": 4096}),
        );
        assert_eq!(result["ok"], true);
        assert!(result["output"].as_str().unwrap().contains("new.txt"));
        assert_eq!(result["counts"]["untracked"], 1);
        assert!(result.get("compacted").is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn compact_git_status_groups_by_directory() {
        let porcelain = "## main\n M src/a.rs\n M src/b.rs\n?? docs/x.md\n D gone.txt\n";
        let compact = compact_git_status(porcelain).unwrap();
        assert_eq!(compact.files, 4);
        assert_eq!(compact.counts["modified"], 2);
        assert_eq!(compact.counts["untracked"], 1);
        assert_eq!(compact.counts["deleted"], 1);
        assert!(compact.grouped.contains("src (2)"));
        assert!(compact.grouped.contains("a.rs"));
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn status_compacts_output_when_many_files() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "herdr-mcp-git-compact-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        for index in 0..20 {
            fs::write(root.join("src").join(format!("f{index}.txt")), "x\n").unwrap();
        }
        for index in 0..10 {
            fs::write(root.join("docs").join(format!("d{index}.txt")), "x\n").unwrap();
        }
        assert!(
            Command::new("git")
                .args(["add", "."])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        let snapshot = json!({"panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": root}], "agents": []});
        let result = run(
            &snapshot,
            &json!({"root": root, "action": "status", "max_bytes": 65536}),
        );
        assert_eq!(result["ok"], true);
        assert_eq!(result["compacted"], true);
        assert_eq!(result["counts"]["files"], 30);
        assert_eq!(result["counts"]["modified"], 30);
        let output = result["output"].as_str().unwrap();
        assert!(output.contains("src (20)"));
        assert!(output.contains("docs (10)"));
        assert!(output.contains("f0.txt"));
        assert!(!output.contains("?? src/f0.txt"));

        let truncated = run(
            &snapshot,
            &json!({"root": root, "action": "status", "max_bytes": 64}),
        );
        assert_eq!(truncated["ok"], true);
        assert_eq!(truncated["truncated"], true);
        assert!(truncated.get("compacted").is_none());
        assert!(truncated.get("counts").is_none());
        assert!(!truncated["output"].as_str().unwrap().contains("src (20)"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn first_dirty_file_checks_multiple_paths_with_one_status_result() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "herdr-mcp-git-dirty-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        let first = root.join("first.txt");
        let second = root.join("second.txt");
        fs::write(&first, "first\n").unwrap();
        fs::write(&second, "second\n").unwrap();
        assert!(
            Command::new("git")
                .args(["add", "."])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args([
                    "-c",
                    "user.name=Herdr Test",
                    "-c",
                    "user.email=herdr@example.invalid",
                    "commit",
                    "-q",
                    "-m",
                    "baseline"
                ])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        fs::write(&second, "dirty\n").unwrap();

        let dirty = first_dirty_file(&root, &[first.clone(), second.clone()]).unwrap();
        assert_eq!(dirty, Some(fs::canonicalize(second).unwrap()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn first_dirty_file_handles_renamed_path_with_no_rename_detection() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "herdr-mcp-git-rename-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        let original = root.join("original.txt");
        let renamed = root.join("renamed.txt");
        fs::write(&original, "tracked\n").unwrap();
        assert!(
            Command::new("git")
                .args(["add", "."])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args([
                    "-c",
                    "user.name=Herdr Test",
                    "-c",
                    "user.email=herdr@example.invalid",
                    "commit",
                    "-q",
                    "-m",
                    "baseline"
                ])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        fs::rename(&original, &renamed).unwrap();

        let dirty = first_dirty_file(&root, std::slice::from_ref(&renamed)).unwrap();
        assert_eq!(dirty, Some(fs::canonicalize(renamed).unwrap()));
        fs::remove_dir_all(root).unwrap();
    }

    fn unique_temp_dir(label: &str) -> PathBuf {
        use std::time::{SystemTime, UNIX_EPOCH};
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("herdr-mcp-{label}-{}-{unique}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn git_init(root: &Path) {
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["config", "user.name", "Herdr Test"])
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["config", "user.email", "herdr@example.invalid"])
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        );
        // These repositories are short-lived test fixtures. A write command may
        // otherwise launch detached auto-maintenance that races remove_dir_all
        // after the assertions have already completed on busy CI runners.
        for (key, value) in [("maintenance.auto", "false"), ("gc.auto", "0")] {
            assert!(
                Command::new("git")
                    .args(["config", key, value])
                    .current_dir(root)
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }

    fn git_commit(root: &Path, message: &str) {
        assert!(
            Command::new("git")
                .args(["add", "."])
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["commit", "-q", "--allow-empty", "-m", message])
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        );
    }

    fn snapshot_for(root: &Path) -> Value {
        json!({"panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": root}], "agents": []})
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn git_diff_collapses_fully_untracked_directories() {
        let root = unique_temp_dir("git-diff-untracked-dir");
        fs::create_dir_all(root.join("bigdir")).unwrap();
        fs::write(root.join("tracked.txt"), "base\n").unwrap();
        git_init(&root);
        git_commit(&root, "baseline");
        for index in 0..50 {
            fs::write(root.join("bigdir").join(format!("f{index}.txt")), "x\n").unwrap();
        }
        fs::write(root.join("loose.txt"), "loose\n").unwrap();

        let result = run(
            &snapshot_for(&root),
            &json!({"root": root, "action": "diff"}),
        );
        assert_eq!(result["ok"], true, "{result}");
        let untracked = result["untracked"].as_array().unwrap();
        let bigdir = untracked
            .iter()
            .find(|entry| entry["path"].as_str() == Some("bigdir/"))
            .unwrap_or_else(|| panic!("collapsed dir entry missing: {untracked:?}"));
        assert_eq!(bigdir["kind"], "directory");
        assert_eq!(bigdir["truncated"], true);
        assert!(
            !untracked.iter().any(|entry| entry["path"]
                .as_str()
                .is_some_and(|p| p.starts_with("bigdir/f"))),
            "collapsed dir must not list individual files: {untracked:?}"
        );
        let loose = untracked
            .iter()
            .find(|entry| entry["path"].as_str() == Some("loose.txt"))
            .unwrap_or_else(|| panic!("scattered file entry missing: {untracked:?}"));
        assert_eq!(loose["kind"], "text");
        assert_eq!(loose["size"], 6);
        assert_eq!(result["untracked_count"], 2);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn git_diff_clean_workspace_returns_empty_untracked() {
        let root = unique_temp_dir("git-diff-clean");
        fs::write(root.join("tracked.txt"), "base\n").unwrap();
        git_init(&root);
        git_commit(&root, "baseline");

        let result = run(
            &snapshot_for(&root),
            &json!({"root": root, "action": "diff"}),
        );
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["untracked"], json!([]));
        assert_eq!(result["untracked_count"], 0);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn git_diff_untracked_partially_tracked_dir_still_lists_files() {
        let root = unique_temp_dir("git-diff-partial-dir");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/tracked.txt"), "base\n").unwrap();
        git_init(&root);
        git_commit(&root, "baseline");
        fs::write(root.join("src/new.rs"), "fn new() {}\n").unwrap();
        fs::write(root.join("src/other.rs"), "fn other() {}\n").unwrap();

        let result = run(
            &snapshot_for(&root),
            &json!({"root": root, "action": "diff"}),
        );
        assert_eq!(result["ok"], true, "{result}");
        let paths: Vec<&str> = result["untracked"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["path"].as_str())
            .collect();
        assert!(paths.contains(&"src/new.rs"), "{paths:?}");
        assert!(paths.contains(&"src/other.rs"), "{paths:?}");
        assert!(
            !paths.iter().any(|path| path == &"src/"),
            "partially tracked dir must not collapse: {paths:?}"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn compact_git_diff_counts_files_and_hunks() {
        let diff = "\
diff --git a/src/a.rs b/src/a.rs
index 1111111..2222222 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,3 +1,4 @@
 context
-removed
+added
+also
diff --git a/docs/x.md b/docs/x.md
index 3333333..4444444 100644
--- a/docs/x.md
+++ b/docs/x.md
@@ -1 +1 @@
-old
+new
";
        let compact = compact_git_diff(diff).unwrap();
        assert_eq!(compact.files, 2);
        assert_eq!(compact.counts["insertions"], 3);
        assert_eq!(compact.counts["deletions"], 2);
        assert_eq!(compact.counts["hunks"], 2);
        assert!(compact.grouped.contains("src (1)"));
        assert!(compact.grouped.contains("a.rs"));
        assert!(compact.grouped.contains("+2/-1"));
        assert!(!compact.grouped.contains("context"));
    }

    #[test]
    fn compact_git_diff_counts_hunk_lines_that_look_like_headers() {
        let diff = "\
diff --git a/sample.txt b/sample.txt
index 1111111..2222222 100644
--- a/sample.txt
+++ b/sample.txt
@@ -1,2 +1,2 @@
 context
--- removed
+++ generated
";
        let compact = compact_git_diff(diff).unwrap();
        assert_eq!(compact.counts["insertions"], 1);
        assert_eq!(compact.counts["deletions"], 1);
        assert_eq!(compact.counts["hunks"], 1);
        assert!(compact.grouped.contains("sample.txt"));
        assert!(compact.grouped.contains("+1/-1"));
    }

    #[test]
    fn compact_git_diff_decodes_c_quoted_paths() {
        let diff = r#"diff --git "a/src/a\tb.txt" "b/src/a\tb.txt"
index 1111111..2222222 100644
--- "a/src/a\tb.txt"
+++ "b/src/a\tb.txt"
@@ -1 +1 @@
-old
+new
"#;
        let compact = compact_git_diff(diff).unwrap();
        assert_eq!(compact.files, 1);
        assert!(compact.grouped.contains("src (1)"));
        assert!(compact.grouped.contains("a\tb.txt"));
        assert!(!compact.grouped.contains("a/tb.txt"));
        assert!(!compact.grouped.contains("b/src"));
    }

    #[test]
    fn compact_git_log_strips_decorations() {
        let log = "\
abc1234 (HEAD -> main, origin/main) Fix the thing
def5678 (tag: v1.0.0) Release
aaa1111 (api) preserve this prefix
";
        let compact = compact_git_log(log).unwrap();
        assert_eq!(compact.commits, 3);
        assert_eq!(compact.counts["commits"], 3);
        assert!(compact.grouped.contains("abc1234 Fix the thing"));
        assert!(compact.grouped.contains("def5678 Release"));
        assert!(
            compact
                .grouped
                .contains("aaa1111 (api) preserve this prefix")
        );
        assert!(!compact.grouped.contains("HEAD"));
        assert!(!compact.grouped.contains("tag:"));
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn small_git_diff_keeps_raw_hunk_body() {
        let root = unique_temp_dir("git-diff-small");
        git_init(&root);
        fs::write(
            root.join("keep.txt"),
            "line one\nKEEP_HUNK_BODY\nline three\n",
        )
        .unwrap();
        git_commit(&root, "baseline");
        fs::write(
            root.join("keep.txt"),
            "line one\nKEEP_HUNK_BODY\nline three\nadded line\n",
        )
        .unwrap();
        let result = run(
            &snapshot_for(&root),
            &json!({"root": root, "action": "diff", "max_bytes": 65536}),
        );
        assert_eq!(result["ok"], true);
        assert!(result.get("compacted").is_none());
        assert_eq!(result["counts"]["files"], 1);
        let output = result["output"].as_str().unwrap();
        assert!(output.contains("KEEP_HUNK_BODY"));
        assert!(output.contains("@@"));
        assert!(output.contains("+added line"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn large_git_diff_compacts_to_grouped_listing() {
        let root = unique_temp_dir("git-diff-large");
        git_init(&root);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        for index in 0..6 {
            fs::write(
                root.join("src").join(format!("f{index}.txt")),
                format!("base-{index}\n"),
            )
            .unwrap();
        }
        for index in 0..4 {
            fs::write(
                root.join("docs").join(format!("d{index}.txt")),
                format!("doc-{index}\n"),
            )
            .unwrap();
        }
        git_commit(&root, "baseline");
        for index in 0..6 {
            fs::write(
                root.join("src").join(format!("f{index}.txt")),
                format!("changed-{index}\nCONTEXT_SHOULD_DROP\n"),
            )
            .unwrap();
        }
        for index in 0..4 {
            fs::write(
                root.join("docs").join(format!("d{index}.txt")),
                format!("updated-{index}\n"),
            )
            .unwrap();
        }
        let result = run(
            &snapshot_for(&root),
            &json!({"root": root, "action": "diff", "max_bytes": 65536}),
        );
        assert_eq!(result["ok"], true);
        assert_eq!(result["compacted"], true);
        assert_eq!(result["counts"]["files"], 10);
        let output = result["output"].as_str().unwrap();
        assert!(output.contains("src (6)"));
        assert!(output.contains("docs (4)"));
        assert!(output.contains("f0.txt"));
        assert!(output.contains("d0.txt"));
        assert!(!output.contains("CONTEXT_SHOULD_DROP"));
        assert!(!output.contains("@@"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn large_single_file_git_diff_compacts_by_size() {
        let root = unique_temp_dir("git-diff-bytes");
        git_init(&root);
        let mut original = String::new();
        let mut changed = String::new();
        for index in 0..400 {
            original.push_str(&format!("line {index}\n"));
            changed.push_str(&format!("changed {index}\n"));
        }
        fs::write(root.join("big.txt"), original).unwrap();
        git_commit(&root, "baseline");
        fs::write(root.join("big.txt"), changed).unwrap();
        let result = run(
            &snapshot_for(&root),
            &json!({"root": root, "action": "diff", "max_bytes": 65536}),
        );
        assert_eq!(result["ok"], true);
        assert_eq!(result["compacted"], true);
        assert_eq!(result["counts"]["files"], 1);
        assert!(result["counts"]["insertions"].as_u64().unwrap() > 0);
        let output = result["output"].as_str().unwrap();
        assert!(output.contains("big.txt"));
        assert!(!output.contains("changed 0"));
        assert!(!output.contains("@@"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn truncated_git_diff_skips_compact() {
        let root = unique_temp_dir("git-diff-trunc");
        git_init(&root);
        fs::create_dir_all(root.join("src")).unwrap();
        for index in 0..10 {
            fs::write(
                root.join("src").join(format!("f{index}.txt")),
                format!("base-{index}\n"),
            )
            .unwrap();
        }
        git_commit(&root, "baseline");
        for index in 0..10 {
            fs::write(
                root.join("src").join(format!("f{index}.txt")),
                format!("changed-{index}\n"),
            )
            .unwrap();
        }
        let result = run(
            &snapshot_for(&root),
            &json!({"root": root, "action": "diff", "max_bytes": 64}),
        );
        assert_eq!(result["ok"], true);
        assert_eq!(result["truncated"], true);
        assert!(result.get("compacted").is_none());
        assert!(result.get("counts").is_none());
        assert!(!result["output"].as_str().unwrap().contains("src ("));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn git_log_attaches_counts_without_compacting_default() {
        let root = unique_temp_dir("git-log-small");
        git_init(&root);
        for index in 0..25 {
            git_commit(&root, &format!("commit-{index}"));
        }
        let result = run(
            &snapshot_for(&root),
            &json!({"root": root, "action": "log", "max_bytes": 65536}),
        );
        assert_eq!(result["ok"], true);
        assert!(result.get("compacted").is_none());
        assert_eq!(result["counts"]["commits"], 20);
        let output = result["output"].as_str().unwrap();
        assert!(output.contains("commit-24"));
        assert!(!output.contains("commit-0"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn git_log_compacts_when_many_commits() {
        let root = unique_temp_dir("git-log-large");
        git_init(&root);
        git_commit(&root, "(api) preserve this prefix");
        for index in 0..49 {
            git_commit(&root, &format!("commit-{index}"));
        }
        let result = run(
            &snapshot_for(&root),
            &json!({"root": root, "action": "log", "max_count": 50, "max_bytes": 65536}),
        );
        assert_eq!(result["ok"], true);
        assert_eq!(result["compacted"], true);
        assert_eq!(result["counts"]["commits"], 50);
        let output = result["output"].as_str().unwrap();
        assert!(output.contains("commit-0"));
        assert!(output.contains("commit-48"));
        assert!(output.contains("(api) preserve this prefix"));
        assert!(!output.contains("(HEAD"));
        let first = output.lines().next().unwrap();
        let sha = first.split_whitespace().next().unwrap();
        assert!(sha.chars().all(|ch| ch.is_ascii_hexdigit()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn truncated_git_log_skips_compact() {
        let root = unique_temp_dir("git-log-trunc");
        git_init(&root);
        for index in 0..50 {
            git_commit(&root, &format!("commit-{index}"));
        }
        let result = run(
            &snapshot_for(&root),
            &json!({"root": root, "action": "log", "max_count": 50, "max_bytes": 64}),
        );
        assert_eq!(result["ok"], true);
        assert_eq!(result["truncated"], true);
        assert!(result.get("compacted").is_none());
        assert!(result.get("counts").is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn diff_untracked_only_exposes_bounded_metadata() {
        let root = unique_temp_dir("git-diff-untracked");
        git_init(&root);
        // No tracked changes at all: git diff body is empty, but untracked files
        // must still be surfaced as structured metadata (never a fake diff).
        fs::write(root.join("brand-new.txt"), "hello\nworld\n").unwrap();
        let result = run(
            &snapshot_for(&root),
            &json!({"root": root, "action": "diff", "max_bytes": 65536}),
        );
        assert_eq!(result["ok"], true);
        assert_eq!(result["untracked_count"], 1);
        assert_eq!(result["untracked_truncated"], false);
        let untracked = result["untracked"].as_array().unwrap();
        assert_eq!(untracked.len(), 1);
        assert_eq!(untracked[0]["path"], "brand-new.txt");
        assert_eq!(untracked[0]["size"], 12);
        assert_eq!(untracked[0]["kind"], "text");
        assert_eq!(untracked[0]["truncated"], false);
        // No unified diff body is fabricated for the untracked file.
        assert!(!result["output"].as_str().unwrap().contains("hello"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn diff_tracked_plus_untracked_reports_both() {
        let root = unique_temp_dir("git-diff-mixed");
        git_init(&root);
        fs::write(root.join("tracked.txt"), "base\n").unwrap();
        git_commit(&root, "baseline");
        fs::write(root.join("tracked.txt"), "base\nCHANGED\n").unwrap();
        fs::write(root.join("fresh.txt"), "untracked\n").unwrap();
        let result = run(
            &snapshot_for(&root),
            &json!({"root": root, "action": "diff", "max_bytes": 65536}),
        );
        assert_eq!(result["ok"], true);
        assert!(result["output"].as_str().unwrap().contains("tracked.txt"));
        assert!(result["output"].as_str().unwrap().contains("CHANGED"));
        assert_eq!(result["untracked_count"], 1);
        assert_eq!(result["untracked"][0]["path"], "fresh.txt");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn staged_diff_excludes_untracked() {
        let root = unique_temp_dir("git-diff-staged");
        git_init(&root);
        fs::write(root.join("tracked.txt"), "base\n").unwrap();
        git_commit(&root, "baseline");
        fs::write(root.join("tracked.txt"), "base\nSTAGED\n").unwrap();
        fs::write(root.join("fresh.txt"), "untracked\n").unwrap();
        assert!(
            Command::new("git")
                .args(["add", "tracked.txt"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        let result = run(
            &snapshot_for(&root),
            &json!({"root": root, "action": "diff", "staged": true, "max_bytes": 65536}),
        );
        assert_eq!(result["ok"], true);
        assert!(result["output"].as_str().unwrap().contains("STAGED"));
        assert!(result.get("untracked").is_none());
        assert!(result.get("untracked_count").is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn diff_untracked_binary_and_large_are_bounded() {
        let root = unique_temp_dir("git-diff-untracked-binary");
        git_init(&root);
        fs::write(root.join("blob.bin"), [0u8, 1, 2, 0, 255, 7, 0]).unwrap();
        let big = vec![b'x'; UNTRACKED_SAMPLE_BYTES + 4096];
        fs::write(root.join("big.txt"), big).unwrap();
        let result = run(
            &snapshot_for(&root),
            &json!({"root": root, "action": "diff", "max_bytes": 65536}),
        );
        assert_eq!(result["ok"], true);
        assert_eq!(result["untracked_count"], 2);
        let untracked = result["untracked"].as_array().unwrap();
        let blob = untracked
            .iter()
            .find(|file| file["path"] == "blob.bin")
            .unwrap();
        assert_eq!(blob["kind"], "binary");
        assert_eq!(blob["truncated"], false);
        let big = untracked
            .iter()
            .find(|file| file["path"] == "big.txt")
            .unwrap();
        assert_eq!(big["kind"], "text");
        assert_eq!(big["truncated"], true);
        assert_eq!(big["size"], (UNTRACKED_SAMPLE_BYTES + 4096) as u64);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn diff_untracked_respects_path_filter_and_secret_denial() {
        let root = unique_temp_dir("git-diff-untracked-path");
        git_init(&root);
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/a.txt"), "inside\n").unwrap();
        fs::write(root.join("outside.txt"), "outside\n").unwrap();
        fs::write(root.join(".env"), "SECRET=1\n").unwrap();

        let result = run(
            &snapshot_for(&root),
            &json!({"root": root, "action": "diff", "path": "sub", "max_bytes": 65536}),
        );
        assert_eq!(result["ok"], true);
        assert_eq!(result["untracked_count"], 1);
        assert_eq!(result["untracked"][0]["path"], "sub/a.txt");

        let full = run(
            &snapshot_for(&root),
            &json!({"root": root, "action": "diff", "max_bytes": 65536}),
        );
        assert_eq!(full["ok"], true);
        let paths: Vec<&str> = full["untracked"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| file["path"].as_str().unwrap())
            .collect();
        assert!(paths.contains(&"outside.txt"));
        assert!(!paths.contains(&".env"));
        fs::remove_dir_all(root).unwrap();
    }
}
