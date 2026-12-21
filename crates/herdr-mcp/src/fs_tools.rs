use crate::child_process;
use crate::fs_security;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, Rgb, RgbImage};
use regex::{Regex, RegexBuilder};
use serde_json::{Map, Value, json};
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

const READ_DEFAULT_LINES: usize = 200;
const READ_DEFAULT_BYTES: usize = 16 * 1024;
const READ_MAX_BYTES: usize = 256 * 1024;
const LIST_DEFAULT_ENTRIES: usize = 200;
/// Hard ceiling the `fs_list` wire operation accepts for `max_entries`. Exposed
/// so the protected project-Skill scope can enumerate every directory entry the
/// wire allows while still capping accepted skills separately.
pub(crate) const LIST_MAX_ENTRIES: usize = 2000;
const GREP_DEFAULT_MATCHES: usize = 50;
const GREP_MAX_MATCHES: usize = 1000;
// Keep the default bounded, but large enough for ordinary implementation files.
// A 64 KiB ceiling discarded valid rg hits in normal source files and could
// turn a real match into a successful-looking empty result.
const GREP_DEFAULT_FILE_BYTES: u64 = 2 * 1024 * 1024;
const GREP_MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const GREP_COMPACT_AFTER: usize = 24;
const GREP_RG_TIMEOUT: Duration = Duration::from_secs(5);
// Remote Link frames default to 256 KiB. Keeping the binary preview at or
// below 160 KiB leaves room for base64 expansion plus the MCP/relay envelope.
const IMAGE_INLINE_SAFE_BYTES: usize = 160 * 1024;
const IMAGE_PREVIEW_MAX_PIXELS: u64 = 40_000_000;
const IMAGE_PREVIEW_START_MAX_DIM: u32 = 1600;
const IMAGE_PREVIEW_MIN_MAX_DIM: u32 = 320;

/// Maximum entries accepted in one `herdr_fs_read` `reads[]` batch.
const READ_BATCH_MAX_ENTRIES: usize = 32;

pub fn read(snapshot: &Value, args: &Value) -> Value {
    if args.get("reads").is_some() {
        return read_batch_with(args, |entry| read_one(snapshot, entry));
    }
    read_one(snapshot, args)
}

#[cfg(test)]
pub fn read_with_topology(topology: &crate::projects::ProjectTopology, args: &Value) -> Value {
    if args.get("reads").is_some() {
        return read_batch_with(args, |entry| read_one_with_topology(topology, entry));
    }
    read_one_with_topology(topology, args)
}

/// Validate the `reads[]` batch envelope and return the entry list. Shared by
/// the in-process path, `mcp.rs`, and the TCC-broker fan-out so all enforce
/// identical structure before any read executes.
pub(crate) fn validate_read_batch_args(args: &Value) -> Result<Vec<Value>, Value> {
    for key in ["path", "start_line", "end_line", "max_bytes"] {
        if args.get(key).is_some() {
            return Err(
                json!({"ok": false, "code": "invalid_params", "message": format!("{key} is not accepted at the top level of a reads[] batch; put it inside each reads[] entry")}),
            );
        }
    }
    let entries = match args.get("reads").and_then(Value::as_array) {
        Some(entries) if !entries.is_empty() && entries.len() <= READ_BATCH_MAX_ENTRIES => entries,
        _ => {
            return Err(
                json!({"ok": false, "code": "invalid_params", "message": format!("reads must be a non-empty array of at most {READ_BATCH_MAX_ENTRIES} {{path, start_line, end_line, max_bytes}} objects")}),
            );
        }
    };
    Ok(entries.clone())
}

/// Non-recursive batch executor for `reads[]` of `{path, start_line, end_line,
/// max_bytes}`. Every entry must be a single-file object (nested `reads[]` is
/// refused) and goes through the caller's single-entry reader.
fn read_batch_with(args: &Value, read_entry: impl Fn(&Value) -> Value) -> Value {
    let entries = match validate_read_batch_args(args) {
        Ok(entries) => entries,
        Err(error) => return error,
    };
    let results = entries
        .iter()
        .map(|entry| {
            if !entry.is_object() {
                return json!({"ok": false, "code": "invalid_params", "message": "reads[] entries must be objects"});
            }
            if entry.get("reads").is_some() {
                return json!({"ok": false, "code": "invalid_params", "message": "nested reads[] inside a reads[] entry is not allowed"});
            }
            read_entry(entry)
        })
        .collect::<Vec<_>>();
    let ok = results
        .iter()
        .all(|entry| entry.get("ok").and_then(Value::as_bool) == Some(true));
    json!({"ok": ok, "reads": results})
}

pub(crate) fn read_one(snapshot: &Value, args: &Value) -> Value {
    let path = match required_str(args, "path") {
        Ok(value) => value,
        Err(error) => return error,
    };
    let managed = match fs_security::validate_existing_validated(snapshot, path) {
        Ok(value) => value,
        Err(error) => return error,
    };
    read_validated(managed, args)
}

pub(crate) fn read_one_with_topology(
    topology: &crate::projects::ProjectTopology,
    args: &Value,
) -> Value {
    let path = match required_str(args, "path") {
        Ok(value) => value,
        Err(error) => return error,
    };
    let managed = match fs_security::validate_existing_validated_with_topology(topology, path) {
        Ok(value) => value,
        Err(error) => return error,
    };
    read_validated(managed, args)
}

fn read_validated(managed: fs_security::ManagedPath, args: &Value) -> Value {
    let metadata = match fs::metadata(&managed.real) {
        Ok(value) if value.is_file() => value,
        Ok(_) => return fail("not_a_file", &managed.resolved, None),
        Err(error) => {
            return crate::macos_permissions::io_error_to_fs_value(
                "stat_failed",
                &managed.resolved,
                error,
            );
        }
    };
    let data = match fs::read(&managed.real) {
        Ok(value) => value,
        Err(error) => {
            return crate::macos_permissions::io_error_to_fs_value(
                "read_failed",
                &managed.resolved,
                error,
            );
        }
    };
    let text = String::from_utf8_lossy(&data);
    let lines = text.split('\n').collect::<Vec<_>>();
    let start = match optional_usize(args, "start_line", 1, usize::MAX) {
        Ok(value) => value.unwrap_or(1),
        Err(error) => return error,
    };
    let requested_end = match optional_usize(args, "end_line", 1, usize::MAX) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let budget = match optional_usize(args, "max_bytes", 1, READ_MAX_BYTES) {
        Ok(value) => value.unwrap_or(READ_DEFAULT_BYTES),
        Err(error) => return error,
    };

    let start_index = start.saturating_sub(1).min(lines.len());
    let default_end = start.saturating_add(READ_DEFAULT_LINES - 1);
    let end = requested_end.unwrap_or(default_end).min(lines.len());
    if requested_end.is_some_and(|requested| requested < start) {
        return json!({"ok": false, "code": "invalid_params", "message": "end_line must be >= start_line"});
    }
    let selected = if start_index < end {
        &lines[start_index..end]
    } else {
        &[]
    };
    let full_content = selected.join("\n");
    let line_truncated = end < lines.len();
    let (content, delivered, byte_truncated) = truncate_complete_lines(selected, budget);
    let truncated = line_truncated || byte_truncated;
    let truncated_by = if byte_truncated {
        Some("bytes")
    } else if line_truncated {
        Some("lines")
    } else {
        None
    };
    let next_start_line = if truncated {
        if byte_truncated {
            Some(start.saturating_add(delivered))
        } else {
            Some(end.saturating_add(1))
        }
    } else {
        None
    };
    let delivered_end = if byte_truncated {
        start.saturating_add(delivered).saturating_sub(1)
    } else {
        end
    };

    json!({
        "ok": true,
        "path": managed.resolved.to_string_lossy(),
        "root": managed.root.to_string_lossy(),
        "lines": {"start": start, "end": delivered_end, "total": lines.len()},
        "next_start_line": next_start_line,
        "truncated_by": truncated_by,
        "bytes": metadata.len(),
        "budget": budget,
        "truncated": truncated,
        "content": if byte_truncated { content } else { full_content },
    })
}

#[derive(Debug, Clone)]
pub struct ImageData {
    pub meta: Value,
    pub data: String,
    pub mime_type: &'static str,
}

struct PreparedImage {
    data: Vec<u8>,
    mime_type: &'static str,
    preview: bool,
    width: Option<u32>,
    height: Option<u32>,
}

pub fn image(snapshot: &Value, args: &Value) -> Result<ImageData, Value> {
    let path = required_str(args, "path")?;
    let managed = fs_security::validate_existing_validated(snapshot, path)?;
    image_validated(managed, args)
}

pub fn image_with_topology(
    topology: &crate::projects::ProjectTopology,
    args: &Value,
) -> Result<ImageData, Value> {
    let path = required_str(args, "path")?;
    let managed = fs_security::validate_existing_validated_with_topology(topology, path)?;
    image_validated(managed, args)
}

fn image_validated(managed: fs_security::ManagedPath, args: &Value) -> Result<ImageData, Value> {
    let max_bytes = optional_usize(args, "max_bytes", 1, 8_000_000)?.unwrap_or(2_097_152);
    let metadata = fs::metadata(&managed.real).map_err(|error| {
        crate::macos_permissions::io_error_to_fs_value("stat_failed", &managed.resolved, error)
    })?;
    if !metadata.is_file() {
        return Err(fail("not_a_file", &managed.resolved, None));
    }
    if metadata.len() > max_bytes as u64 {
        return Err(json!({
            "ok": false,
            "reason": "image_too_large",
            "path": managed.resolved.to_string_lossy(),
            "bytes": metadata.len(),
            "max_bytes": max_bytes,
        }));
    }
    let mime_type = image_mime(&managed.real).ok_or_else(|| {
        json!({
            "ok": false,
            "reason": "unsupported_image",
            "path": managed.resolved.to_string_lossy(),
            "hint": "png/jpeg/gif/webp only",
        })
    })?;
    let data = fs::read(&managed.real).map_err(|error| {
        crate::macos_permissions::io_error_to_fs_value("read_failed", &managed.resolved, error)
    })?;
    if data.len() > max_bytes {
        return Err(json!({
            "ok": false,
            "reason": "image_too_large",
            "path": managed.resolved.to_string_lossy(),
            "bytes": data.len(),
            "max_bytes": max_bytes,
        }));
    }
    let prepared = prepare_image_for_mcp(&data, mime_type).map_err(|message| {
        json!({
            "ok": false,
            "reason": "image_preview_failed",
            "path": managed.resolved.to_string_lossy(),
            "bytes": data.len(),
            "message": message,
        })
    })?;
    let meta = json!({
        "ok": true,
        "path": managed.resolved.to_string_lossy(),
        "root": managed.root.to_string_lossy(),
        "mime_type": prepared.mime_type,
        "bytes": prepared.data.len(),
        "source_mime_type": mime_type,
        "source_bytes": data.len(),
        "preview": prepared.preview,
        "preview_width": prepared.width,
        "preview_height": prepared.height,
        "inline_budget_bytes": IMAGE_INLINE_SAFE_BYTES,
    });
    Ok(ImageData {
        meta,
        data: STANDARD.encode(prepared.data),
        mime_type: prepared.mime_type,
    })
}

fn prepare_image_for_mcp(data: &[u8], mime_type: &'static str) -> Result<PreparedImage, String> {
    if data.len() <= IMAGE_INLINE_SAFE_BYTES {
        return Ok(PreparedImage {
            data: data.to_vec(),
            mime_type,
            preview: false,
            width: None,
            height: None,
        });
    }

    let reader = image::ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .map_err(|error| format!("image format detection failed: {error}"))?;
    let (source_width, source_height) = reader
        .into_dimensions()
        .map_err(|error| format!("image dimensions unavailable: {error}"))?;
    let pixels = u64::from(source_width).saturating_mul(u64::from(source_height));
    if pixels > IMAGE_PREVIEW_MAX_PIXELS {
        return Err(format!(
            "image has {pixels} pixels; preview limit is {IMAGE_PREVIEW_MAX_PIXELS}"
        ));
    }

    let decoded =
        image::load_from_memory(data).map_err(|error| format!("image decode failed: {error}"))?;
    let source_max_dim = source_width.max(source_height);
    let mut max_dim = source_max_dim.min(IMAGE_PREVIEW_START_MAX_DIM);
    let mut quality = 82_u8;

    loop {
        let resized = if source_max_dim > max_dim {
            decoded.resize(max_dim, max_dim, FilterType::Triangle)
        } else {
            decoded.clone()
        };
        let width = resized.width();
        let height = resized.height();
        let rgb = flatten_to_white(&resized);
        let mut preview = Vec::new();
        JpegEncoder::new_with_quality(&mut preview, quality)
            .encode_image(&DynamicImage::ImageRgb8(rgb))
            .map_err(|error| format!("jpeg preview encode failed: {error}"))?;
        if preview.len() <= IMAGE_INLINE_SAFE_BYTES {
            return Ok(PreparedImage {
                data: preview,
                mime_type: "image/jpeg",
                preview: true,
                width: Some(width),
                height: Some(height),
            });
        }

        if quality > 52 {
            quality = quality.saturating_sub(10);
            continue;
        }
        if max_dim <= IMAGE_PREVIEW_MIN_MAX_DIM {
            return Err(format!(
                "preview remains {} bytes at {}x{}; inline budget is {} bytes",
                preview.len(),
                width,
                height,
                IMAGE_INLINE_SAFE_BYTES
            ));
        }
        max_dim = ((u64::from(max_dim) * 3) / 4).max(u64::from(IMAGE_PREVIEW_MIN_MAX_DIM)) as u32;
        quality = 72;
    }
}

fn flatten_to_white(image: &DynamicImage) -> RgbImage {
    let rgba = image.to_rgba8();
    let mut output = RgbImage::new(rgba.width(), rgba.height());
    for (x, y, pixel) in rgba.enumerate_pixels() {
        let alpha = u16::from(pixel[3]);
        let inverse = 255_u16.saturating_sub(alpha);
        let blend = |channel: u8| -> u8 {
            let value = u16::from(channel) * alpha + 255_u16 * inverse;
            ((value + 127) / 255) as u8
        };
        output.put_pixel(
            x,
            y,
            Rgb([blend(pixel[0]), blend(pixel[1]), blend(pixel[2])]),
        );
    }
    output
}

fn image_mime(path: &Path) -> Option<&'static str> {
    match path
        .extension()?
        .to_string_lossy()
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// Heavy dependency/build-artifact directories kept visible in recursive
/// `fs.list` results but not descended into by default — see issue #1070.
const HEAVY_ARTIFACT_DIRS: [&str; 5] = ["target", "node_modules", "dist", ".next", "build"];

fn is_heavy_artifact_dir(name: &str) -> bool {
    HEAVY_ARTIFACT_DIRS.contains(&name)
}

/// `true` when `path` is itself a heavy artifact directory or lives inside
/// one — the caller explicitly asked to look there, so suppression must not
/// apply anywhere in that walk.
fn path_is_inside_heavy_dir(path: &Path) -> bool {
    path.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(is_heavy_artifact_dir)
    })
}

/// `true` when the caller's glob explicitly names the directory (e.g.
/// `node_modules/**` or `**/dist/*`), re-enabling descent into it.
fn glob_targets_dir(glob: Option<&str>, name: &str) -> bool {
    glob.is_some_and(|pattern| pattern.split('/').any(|segment| segment.contains(name)))
}

pub fn list(snapshot: &Value, args: &Value) -> Value {
    let path = match required_str(args, "path") {
        Ok(value) => value,
        Err(error) => return error,
    };
    let managed = match fs_security::validate_existing_validated(snapshot, path) {
        Ok(value) => value,
        Err(error) => return error,
    };
    list_validated(managed, args)
}

pub fn list_with_topology(topology: &crate::projects::ProjectTopology, args: &Value) -> Value {
    let path = match required_str(args, "path") {
        Ok(value) => value,
        Err(error) => return error,
    };
    let managed = match fs_security::validate_existing_validated_with_topology(topology, path) {
        Ok(value) => value,
        Err(error) => return error,
    };
    list_validated(managed, args)
}

fn list_validated(managed: fs_security::ManagedPath, args: &Value) -> Value {
    if !managed.real.is_dir() {
        return fail("not_a_directory", &managed.resolved, None);
    }
    let recursive = match optional_bool(args, "recursive") {
        Ok(value) => value.unwrap_or(false),
        Err(error) => return error,
    };
    let max_entries = match optional_usize(args, "max_entries", 1, LIST_MAX_ENTRIES) {
        Ok(value) => value.unwrap_or(LIST_DEFAULT_ENTRIES),
        Err(error) => return error,
    };
    let glob = match optional_str(args, "glob") {
        Ok(value) => value,
        Err(error) => return error,
    };
    let glob_re = match glob.map(glob_regex).transpose() {
        Ok(value) => value,
        Err(message) => return json!({"ok": false, "code": "invalid_params", "message": message}),
    };

    let mut entries = Vec::new();
    let mut truncated = false;
    let options = ListWalkOptions {
        base: &managed.real,
        recursive,
        glob: glob_re.as_ref(),
        glob_raw: glob,
        suppress_heavy_dirs: !path_is_inside_heavy_dir(&managed.real),
        max_entries,
    };
    walk_list(&managed.real, &options, &mut entries, &mut truncated);
    json!({
        "ok": true,
        "path": managed.resolved.to_string_lossy(),
        "root": managed.root.to_string_lossy(),
        "count": entries.len(),
        "truncated": truncated,
        "entries": entries,
    })
}

pub fn grep(snapshot: &Value, args: &Value) -> Value {
    grep_with_backend(snapshot, args, discover_rg())
}

pub fn grep_with_topology(topology: &crate::projects::ProjectTopology, args: &Value) -> Value {
    let root = match required_str(args, "root") {
        Ok(value) => value,
        Err(error) => return error,
    };
    let managed = match fs_security::validate_existing_validated_with_topology(topology, root) {
        Ok(value) => value,
        Err(error) => return error,
    };
    grep_validated(managed, args, discover_rg())
}

pub(crate) fn grep_prefers_in_process(args: &Value) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::path::Component;

        let Ok(root) = required_str(args, "root") else {
            return false;
        };
        let root = Path::new(root);
        if !root.is_absolute()
            || root
                .components()
                .any(|component| matches!(component, Component::ParentDir))
        {
            return false;
        }
        let Some(home) = std::env::var_os("HOME") else {
            return false;
        };
        root.starts_with(Path::new(&home).join(".herdr/worktrees"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = args;
        false
    }
}

fn grep_with_backend(snapshot: &Value, args: &Value, rg: Option<PathBuf>) -> Value {
    let root = match required_str(args, "root") {
        Ok(value) => value,
        Err(error) => return error,
    };
    let managed = match fs_security::validate_existing_validated(snapshot, root) {
        Ok(value) => value,
        Err(error) => return error,
    };
    grep_validated(managed, args, rg)
}

fn grep_validated(managed: fs_security::ManagedPath, args: &Value, rg: Option<PathBuf>) -> Value {
    let started = Instant::now();
    let started_at_ms = now_ms();
    let pattern = match required_str(args, "pattern") {
        Ok(value) => value,
        Err(error) => return error,
    };
    if !managed.real.is_dir() {
        return fail("not_a_directory", &managed.resolved, None);
    }
    let regex_mode = match optional_bool(args, "regex") {
        Ok(value) => value.unwrap_or(false),
        Err(error) => return error,
    };
    let case_insensitive = match optional_bool(args, "case_insensitive") {
        Ok(value) => value.unwrap_or(false),
        Err(error) => return error,
    };
    let max_matches = match optional_usize(args, "max_matches", 1, GREP_MAX_MATCHES) {
        Ok(value) => value.unwrap_or(GREP_DEFAULT_MATCHES),
        Err(error) => return error,
    };
    let max_bytes = match optional_u64(args, "max_bytes", 1, GREP_MAX_FILE_BYTES) {
        Ok(value) => value.unwrap_or(GREP_DEFAULT_FILE_BYTES),
        Err(error) => return error,
    };
    let glob = match optional_str(args, "glob") {
        Ok(value) => value,
        Err(error) => return error,
    };
    let glob_matcher = match glob.map(grep_glob_matcher).transpose() {
        Ok(value) => value,
        Err(message) => return json!({"ok": false, "code": "invalid_params", "message": message}),
    };
    let matcher = if regex_mode {
        match RegexBuilder::new(pattern)
            .case_insensitive(case_insensitive)
            .build()
        {
            Ok(value) => LineMatcher::Regex(value),
            Err(error) => {
                return json!({"ok": false, "code": "invalid_params", "message": format!("invalid regex: {error}")});
            }
        }
    } else if case_insensitive {
        LineMatcher::LiteralInsensitive(pattern.to_lowercase())
    } else {
        LineMatcher::Literal(pattern.to_owned())
    };

    let linked_worktree = is_linked_worktree(&managed.root);
    if should_try_rg(&managed.root)
        && let Some(rg_path) = rg.as_deref()
    {
        match try_grep_rg(&GrepRgOptions {
            rg: rg_path,
            search_root: &managed.real,
            pattern,
            regex_mode,
            case_insensitive,
            glob,
            max_matches,
            max_bytes,
            timeout: GREP_RG_TIMEOUT,
            linked_worktree,
            #[cfg(test)]
            before_wait: None,
        }) {
            GrepRgOutcome::Complete {
                matches,
                truncated,
                skipped_large_files,
            } => {
                return finish_grep_result(
                    &managed.resolved,
                    matches,
                    truncated,
                    skipped_large_files,
                    "rg",
                    started_at_ms,
                    started.elapsed().as_millis() as u64,
                );
            }
            GrepRgOutcome::TimedOut { pid } => {
                return json!({
                    "ok": false,
                    "code": "grep_timeout",
                    "message": format!("rg command timed out after {}ms", GREP_RG_TIMEOUT.as_millis()),
                    "root": managed.resolved.to_string_lossy(),
                    "pid": pid,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                });
            }
            GrepRgOutcome::Unavailable => {}
        }
    }

    let mut matches = Vec::new();
    let mut truncated = false;
    let mut skipped_large_files = 0_u64;
    let search_root = glob
        .map(|value| resolve_grep_search_root(&managed.real, value))
        .unwrap_or_else(|| managed.real.clone());
    let walk = GrepWalkOptions {
        base: &managed.real,
        glob: glob_matcher.as_ref(),
        matcher: &matcher,
        max_matches,
        max_bytes,
    };
    walk_grep(
        &search_root,
        &walk,
        &mut matches,
        &mut truncated,
        &mut skipped_large_files,
    );
    finish_grep_result(
        &managed.resolved,
        matches,
        truncated,
        skipped_large_files,
        "rust",
        started_at_ms,
        started.elapsed().as_millis() as u64,
    )
}

/// A linked worktree keeps its Git metadata outside the checkout in a
/// `.git` *file*. On macOS that target can live under a TCC-protected
/// directory even when the checkout itself is under `~/.herdr/worktrees`,
/// so such roots get the restricted `rg` flag set instead of Git discovery.
fn is_linked_worktree(managed_root: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        managed_root.join(".git").is_file()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = managed_root;
        false
    }
}

fn should_try_rg(managed_root: &Path) -> bool {
    let _ = managed_root;
    true
}

fn finish_grep_result(
    resolved_root: &Path,
    matches: Vec<Value>,
    truncated: bool,
    skipped_large_files: u64,
    engine: &str,
    started_at_ms: u64,
    elapsed_ms: u64,
) -> Value {
    if matches.is_empty() && truncated {
        return json!({
            "ok": false,
            "code": "grep_incomplete",
            "message": "grep did not complete within the requested limits",
            "root": resolved_root.to_string_lossy(),
            "engine": engine,
            "truncated": true,
            "skipped_large_files": skipped_large_files,
            "started_at": iso_from_ms(started_at_ms),
            "elapsed_ms": elapsed_ms,
        });
    }
    let compact = if truncated {
        None
    } else {
        compact_grep_matches(&matches)
    };
    let files = match &compact {
        Some(compact) => compact
            .counts
            .get("files")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        None => matches
            .iter()
            .filter_map(|item| item.get("file").and_then(Value::as_str))
            .collect::<std::collections::BTreeSet<_>>()
            .len() as u64,
    };
    let match_count = matches.len() as u64;
    let mut output = Map::new();
    output.insert("ok".to_owned(), json!(true));
    output.insert("root".to_owned(), json!(resolved_root.to_string_lossy()));
    output.insert("count".to_owned(), json!(match_count));
    output.insert("truncated".to_owned(), json!(truncated));
    output.insert("engine".to_owned(), json!(engine));
    output.insert("skipped_large_files".to_owned(), json!(skipped_large_files));
    output.insert("started_at".to_owned(), json!(iso_from_ms(started_at_ms)));
    output.insert("phase".to_owned(), json!("completed"));
    output.insert(
        "progress".to_owned(),
        json!({
            "matches": match_count,
            "files": files,
            "elapsed_ms": elapsed_ms,
        }),
    );
    match compact {
        Some(compact) if compact.match_count > GREP_COMPACT_AFTER => {
            output.insert("matches".to_owned(), json!(compact.grouped));
            output.insert("counts".to_owned(), compact.counts);
            output.insert("compacted".to_owned(), json!(true));
        }
        Some(compact) => {
            output.insert("matches".to_owned(), json!(matches));
            output.insert("counts".to_owned(), compact.counts);
        }
        None => {
            output.insert("matches".to_owned(), json!(matches));
        }
    }
    Value::Object(output)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

fn iso_from_ms(ms: u64) -> String {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .ok()
        .and_then(|value| value.format(&Rfc3339).ok())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned())
}

struct GrepCompact {
    counts: Value,
    grouped: String,
    match_count: usize,
}

fn compact_grep_matches(matches: &[Value]) -> Option<GrepCompact> {
    let mut order = Vec::<String>::new();
    let mut groups = std::collections::HashMap::<String, Vec<(u64, String)>>::new();
    for item in matches {
        let file = item.get("file")?.as_str()?.replace('\\', "/");
        let line = item.get("line")?.as_u64()?;
        let content = item.get("content")?.as_str()?.to_owned();
        groups
            .entry(file.clone())
            .or_insert_with(|| {
                order.push(file);
                Vec::new()
            })
            .push((line, content));
    }

    let mut grouped = String::new();
    for file in &order {
        let hits = groups.get(file)?;
        grouped.push_str(&format!("{file} ({})\n", hits.len()));
        for (line, content) in hits {
            grouped.push_str(&format!(" {line}: {content}\n"));
        }
    }

    Some(GrepCompact {
        counts: json!({
            "files": order.len(),
            "matches": matches.len(),
        }),
        grouped,
        match_count: matches.len(),
    })
}

fn discover_rg() -> Option<PathBuf> {
    let path = crate::exec_sessions::enriched_exec_path();
    for directory in std::env::split_paths(std::ffi::OsStr::new(&path)) {
        let candidate = directory.join(if cfg!(windows) { "rg.exe" } else { "rg" });
        if rg_is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn rg_is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn rg_is_executable(path: &Path) -> bool {
    path.is_file()
}

struct GrepRgOptions<'a> {
    rg: &'a Path,
    search_root: &'a Path,
    pattern: &'a str,
    regex_mode: bool,
    case_insensitive: bool,
    glob: Option<&'a str>,
    max_matches: usize,
    max_bytes: u64,
    timeout: Duration,
    /// macOS linked worktree: never let `rg` discover Git metadata — the
    /// `.git` file can point under a TCC-protected directory.
    linked_worktree: bool,
    #[cfg(test)]
    before_wait: Option<&'a dyn Fn(u32)>,
}

enum GrepRgOutcome {
    Complete {
        matches: Vec<Value>,
        truncated: bool,
        skipped_large_files: u64,
    },
    TimedOut {
        pid: u32,
    },
    Unavailable,
}

fn try_grep_rg(options: &GrepRgOptions<'_>) -> GrepRgOutcome {
    let mut args = vec![
        "--line-number".to_owned(),
        "--no-heading".to_owned(),
        "--color".to_owned(),
        "never".to_owned(),
    ];
    if options.linked_worktree {
        // Never touch external Git metadata: a worktree's `.git` file points
        // outside the checkout, potentially under a TCC-protected directory.
        // These flags keep `rg` fast without any Git/ignore discovery, and the
        // explicit exclude keeps the `.git` entry itself out of the walk.
        args.extend([
            "--no-require-git".to_owned(),
            "--no-ignore-vcs".to_owned(),
            "--no-ignore-parent".to_owned(),
            "--no-config".to_owned(),
            "-g".to_owned(),
            "!.git".to_owned(),
            "-g".to_owned(),
            "!.git/**".to_owned(),
        ]);
    }
    if !options.regex_mode {
        args.push("-F".to_owned());
    }
    if options.case_insensitive {
        args.push("-i".to_owned());
    }
    if let Some(glob) = options.glob {
        args.push("-g".to_owned());
        args.push(glob.to_owned());
    }
    args.push("--max-count".to_owned());
    args.push(options.max_matches.to_string());
    args.push(options.pattern.to_owned());
    args.push(".".to_owned());

    let mut command = Command::new(options.rg);
    command
        .args(&args)
        .current_dir(options.search_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    child_process::configure_process_group(&mut command);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => return GrepRgOutcome::Unavailable,
    };
    let _registration = child_process::register_owned_child("rg", &child);
    let pid = child.id();
    let Some(mut stdout) = child.stdout.take() else {
        child_process::terminate_and_reap(&mut child);
        return GrepRgOutcome::Unavailable;
    };
    let stdout_ceiling = options.max_bytes.saturating_mul(8).min(8 * 1024 * 1024);
    let reader = std::thread::spawn(move || {
        let mut output = Vec::with_capacity((stdout_ceiling as usize).min(64 * 1024));
        let mut buffer = [0_u8; 8192];
        let retain_cap = stdout_ceiling.saturating_add(1) as usize;
        loop {
            match stdout.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    if output.len() < retain_cap {
                        let keep = count.min(retain_cap - output.len());
                        output.extend_from_slice(&buffer[..keep]);
                    }
                }
                Err(_) => break,
            }
        }
        output
    });

    #[cfg(test)]
    if let Some(before_wait) = options.before_wait {
        before_wait(pid);
    }

    let status = match child_process::wait_bounded(&mut child, options.timeout) {
        Ok(Some(status)) => status,
        Ok(None) => {
            let _ = reader.join();
            return GrepRgOutcome::TimedOut { pid };
        }
        Err(_) => {
            child_process::terminate_and_reap(&mut child);
            let _ = reader.join();
            return GrepRgOutcome::Unavailable;
        }
    };
    let output = match reader.join() {
        Ok(output) => output,
        Err(_) => return GrepRgOutcome::Unavailable,
    };
    if status.code() != Some(0) && status.code() != Some(1) {
        return GrepRgOutcome::Unavailable;
    }

    let mut matches = Vec::new();
    let mut truncated = output.len() as u64 > stdout_ceiling;
    let mut skipped_files = std::collections::HashSet::new();
    let retained = &output[..output.len().min(stdout_ceiling as usize)];
    for line in String::from_utf8_lossy(retained).lines() {
        if line.trim().is_empty() {
            continue;
        }
        if matches.len() >= options.max_matches {
            truncated = true;
            break;
        }
        let Some((file, line_no, content)) = parse_rg_line(line) else {
            continue;
        };
        let file_path = PathBuf::from(&file);
        let abs = if file_path.is_absolute() {
            file_path
        } else {
            options.search_root.join(file_path)
        };
        if !fs_security::path_within(options.search_root, &abs)
            || fs_security::denied_secret_path(&abs)
            || skipped_files.contains(&abs)
        {
            continue;
        }
        if fs::metadata(&abs).is_ok_and(|metadata| metadata.len() > options.max_bytes) {
            truncated = true;
            skipped_files.insert(abs);
            continue;
        }
        matches.push(json!({
            "file": abs.to_string_lossy(),
            "line": line_no,
            "content": content,
        }));
    }
    GrepRgOutcome::Complete {
        matches,
        truncated,
        skipped_large_files: skipped_files.len() as u64,
    }
}

fn parse_rg_line(line: &str) -> Option<(String, usize, String)> {
    let (file, rest) = line.split_once(':')?;
    let (line_no, content) = rest.split_once(':')?;
    Some((file.to_owned(), line_no.parse().ok()?, content.to_owned()))
}

struct ListWalkOptions<'a> {
    base: &'a Path,
    recursive: bool,
    glob: Option<&'a Regex>,
    glob_raw: Option<&'a str>,
    suppress_heavy_dirs: bool,
    max_entries: usize,
}

fn walk_list(
    dir: &Path,
    options: &ListWalkOptions<'_>,
    output: &mut Vec<Value>,
    truncated: &mut bool,
) {
    let max_entries = options.max_entries;
    if output.len() >= max_entries {
        *truncated = true;
        return;
    }
    let mut children = match fs::read_dir(dir) {
        Ok(value) => value.filter_map(Result::ok).collect::<Vec<_>>(),
        Err(_) => return,
    };
    children.sort_by_key(|entry| entry.file_name());
    for entry in children {
        if output.len() >= max_entries {
            *truncated = true;
            return;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" {
            continue;
        }
        let full = entry.path();
        if fs_security::denied_secret_path(&full) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let kind = if file_type.is_dir() {
            "dir"
        } else if file_type.is_symlink() {
            "symlink"
        } else if file_type.is_file() {
            "file"
        } else {
            "other"
        };
        if file_type.is_dir() && options.recursive {
            // Descend unless this is a suppressed heavy dir the caller did
            // not ask for: the glob accepting the dir's own name (e.g. `*`
            // or `node_*`) or literally naming it opts the dir back in.
            let descend = !options.suppress_heavy_dirs
                || !is_heavy_artifact_dir(&name)
                || options.glob.is_some_and(|pattern| pattern.is_match(&name))
                || glob_targets_dir(options.glob_raw, &name);
            if descend {
                walk_list(&full, options, output, truncated);
            }
        }
        if options.glob.is_some_and(|pattern| !pattern.is_match(&name)) {
            continue;
        }
        let mut record = Map::new();
        record.insert("name".to_owned(), json!(name));
        record.insert("type".to_owned(), json!(kind));
        record.insert("path".to_owned(), json!(full.to_string_lossy()));
        record.insert(
            "relative_path".to_owned(),
            json!(
                full.strip_prefix(options.base)
                    .unwrap_or(&full)
                    .to_string_lossy()
            ),
        );
        if file_type.is_file()
            && let Ok(metadata) = entry.metadata()
        {
            record.insert("size".to_owned(), json!(metadata.len()));
            if let Ok(modified) = metadata.modified() {
                let timestamp = OffsetDateTime::from(modified)
                    .format(&Rfc3339)
                    .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned());
                record.insert("mtime".to_owned(), json!(timestamp));
            }
        }
        output.push(Value::Object(record));
    }
}

struct GrepWalkOptions<'a> {
    base: &'a Path,
    glob: Option<&'a GlobMatcher>,
    matcher: &'a LineMatcher,
    max_matches: usize,
    max_bytes: u64,
}

fn walk_grep(
    dir: &Path,
    options: &GrepWalkOptions<'_>,
    output: &mut Vec<Value>,
    truncated: &mut bool,
    skipped_large_files: &mut u64,
) {
    if output.len() >= options.max_matches {
        *truncated = true;
        return;
    }
    let mut children = match fs::read_dir(dir) {
        Ok(value) => value.filter_map(Result::ok).collect::<Vec<_>>(),
        Err(_) => return,
    };
    children.sort_by_key(|entry| entry.file_name());
    for entry in children {
        if output.len() >= options.max_matches {
            *truncated = true;
            return;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" {
            continue;
        }
        let full = entry.path();
        if fs_security::denied_secret_path(&full) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            walk_grep(&full, options, output, truncated, skipped_large_files);
            continue;
        }
        if !file_type.is_file()
            || options
                .glob
                .is_some_and(|pattern| !pattern.matches(options.base, &full, &name))
        {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.len() > options.max_bytes {
            *truncated = true;
            *skipped_large_files += 1;
            continue;
        }
        let Ok(data) = fs::read(&full) else {
            continue;
        };
        let text = String::from_utf8_lossy(&data);
        for (index, line) in text.split('\n').enumerate() {
            if output.len() >= options.max_matches {
                *truncated = true;
                return;
            }
            if options.matcher.matches(line) {
                output.push(json!({
                    "file": full.to_string_lossy(),
                    "line": index + 1,
                    "content": line,
                }));
            }
        }
    }
}

enum LineMatcher {
    Regex(Regex),
    Literal(String),
    LiteralInsensitive(String),
}

impl LineMatcher {
    fn matches(&self, line: &str) -> bool {
        match self {
            Self::Regex(regex) => regex.is_match(line),
            Self::Literal(pattern) => line.contains(pattern),
            Self::LiteralInsensitive(pattern) => line.to_lowercase().contains(pattern),
        }
    }
}

fn glob_regex(glob: &str) -> Result<Regex, String> {
    let mut pattern = String::from("^");
    for ch in glob.chars() {
        match ch {
            '*' => pattern.push_str(".*"),
            '?' => pattern.push('.'),
            other => pattern.push_str(&regex::escape(&other.to_string())),
        }
    }
    pattern.push('$');
    Regex::new(&pattern).map_err(|error| format!("invalid glob: {error}"))
}

struct GlobMatcher {
    regex: Regex,
    path_aware: bool,
}

impl GlobMatcher {
    fn matches(&self, base: &Path, full: &Path, name: &str) -> bool {
        if !self.path_aware {
            return self.regex.is_match(name);
        }
        let relative = full
            .strip_prefix(base)
            .unwrap_or(full)
            .to_string_lossy()
            .replace('\\', "/");
        self.regex.is_match(&relative)
    }
}

fn grep_glob_matcher(glob: &str) -> Result<GlobMatcher, String> {
    let normalized = glob.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err("glob must be root-relative".to_owned());
    }
    let path_aware = normalized.contains('/');
    if !path_aware {
        return glob_regex(&normalized).map(|regex| GlobMatcher { regex, path_aware });
    }

    let chars = normalized.chars().collect::<Vec<_>>();
    let mut pattern = String::from("^");
    let mut index = 0usize;
    while index < chars.len() {
        match chars[index] {
            '*' if chars.get(index + 1) == Some(&'*') => {
                index += 2;
                if chars.get(index) == Some(&'/') {
                    pattern.push_str("(?:.*/)?");
                    index += 1;
                } else {
                    pattern.push_str(".*");
                }
            }
            '*' => {
                pattern.push_str("[^/]*");
                index += 1;
            }
            '?' => {
                pattern.push_str("[^/]");
                index += 1;
            }
            other => {
                pattern.push_str(&regex::escape(&other.to_string()));
                index += 1;
            }
        }
    }
    pattern.push('$');
    Regex::new(&pattern)
        .map(|regex| GlobMatcher { regex, path_aware })
        .map_err(|error| format!("invalid glob: {error}"))
}

fn grep_search_root(base: &Path, glob: &str) -> PathBuf {
    let normalized = glob.replace('\\', "/");
    if !normalized.contains('/') || normalized.starts_with('/') {
        return base.to_path_buf();
    }
    let wildcard = normalized
        .char_indices()
        .find_map(|(index, ch)| matches!(ch, '*' | '?').then_some(index))
        .unwrap_or(normalized.len());
    let literal_prefix = &normalized[..wildcard];
    if literal_prefix.split('/').any(|part| part == "..") {
        return base.to_path_buf();
    }
    let directory_prefix = if literal_prefix.ends_with('/') {
        literal_prefix.trim_end_matches('/')
    } else {
        literal_prefix
            .rsplit_once('/')
            .map(|(dir, _)| dir)
            .unwrap_or("")
    };
    if directory_prefix.is_empty() {
        base.to_path_buf()
    } else {
        base.join(directory_prefix)
    }
}

fn resolve_grep_search_root(base: &Path, glob: &str) -> PathBuf {
    let candidate = grep_search_root(base, glob);
    if candidate == base {
        return base.to_path_buf();
    }
    let Ok(metadata) = fs::symlink_metadata(&candidate) else {
        return base.to_path_buf();
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return base.to_path_buf();
    }
    let Ok(real) = fs::canonicalize(&candidate) else {
        return base.to_path_buf();
    };
    if fs_security::path_within(base, &real) {
        real
    } else {
        base.to_path_buf()
    }
}

fn truncate_complete_lines(lines: &[&str], budget: usize) -> (String, usize, bool) {
    let joined = lines.join("\n");
    if joined.len() <= budget {
        return (joined, lines.len(), false);
    }
    let mut output = String::new();
    let mut delivered = 0usize;
    for line in lines {
        let additional = line.len() + usize::from(!output.is_empty());
        if output.len().saturating_add(additional) > budget {
            break;
        }
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(line);
        delivered += 1;
    }
    (output, delivered, true)
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, Value> {
    args.get(key).and_then(Value::as_str).ok_or_else(|| {
        json!({"ok": false, "code": "invalid_params", "message": format!("{key} must be a string")})
    })
}

fn optional_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, Value> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        _ => Err(
            json!({"ok": false, "code": "invalid_params", "message": format!("{key} must be a string")}),
        ),
    }
}

fn optional_bool(args: &Value, key: &str) -> Result<Option<bool>, Value> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        _ => Err(
            json!({"ok": false, "code": "invalid_params", "message": format!("{key} must be a boolean")}),
        ),
    }
}

fn optional_usize(args: &Value, key: &str, min: usize, max: usize) -> Result<Option<usize>, Value> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let number = value.as_u64().and_then(|value| usize::try_from(value).ok());
            match number.filter(|value| *value >= min && *value <= max) {
                Some(value) => Ok(Some(value)),
                None => Err(
                    json!({"ok": false, "code": "invalid_params", "message": format!("{key} must be an integer in {min}..={max}")}),
                ),
            }
        }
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
            None => Err(
                json!({"ok": false, "code": "invalid_params", "message": format!("{key} must be an integer in {min}..={max}")}),
            ),
        },
    }
}

fn fail(reason: &str, path: &Path, message: Option<String>) -> Value {
    let mut output = Map::new();
    output.insert("ok".to_owned(), json!(false));
    output.insert("reason".to_owned(), json!(reason));
    output.insert("path".to_owned(), json!(path.to_string_lossy()));
    if let Some(message) = message {
        output.insert("message".to_owned(), json!(message));
    }
    Value::Object(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEST_ROOT: AtomicU64 = AtomicU64::new(0);

    /// A fresh directory per call. `SystemTime::now()` resolves to microseconds
    /// on macOS, so parallel test threads can read the same tick and land on the
    /// same name; the process-wide sequence keeps their roots apart.
    fn test_root(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = NEXT_TEST_ROOT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "herdr-mcp-{label}-{}-{unique}-{sequence}",
            std::process::id()
        ))
    }

    /// A vcs-less directory whose cwd is proven exactly by the live snapshot.
    fn operational_root() -> PathBuf {
        let root = test_root("fs-operational");
        fs::create_dir_all(root.join("nested")).unwrap();
        root
    }

    fn operational_snapshot(root: &Path) -> Value {
        json!({
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": root}],
            "agents": []
        })
    }

    #[test]
    fn read_list_and_grep_accept_a_vcs_less_operational_root() {
        let root = operational_root();
        let file = root.join("notes.md");
        fs::write(&file, "alpha line\nbeta line\n").unwrap();
        fs::write(root.join("nested/inner.md"), "gamma line\n").unwrap();
        let snap = operational_snapshot(&root);

        let read_result = read(&snap, &json!({"path": file}));
        assert_eq!(read_result["ok"], true, "{read_result}");
        assert_eq!(read_result["root"], json!(root.to_string_lossy()));
        assert!(
            read_result["content"]
                .as_str()
                .unwrap()
                .contains("alpha line")
        );

        let listed = list(&snap, &json!({"path": root, "recursive": true}));
        assert_eq!(listed["ok"], true, "{listed}");
        assert_eq!(listed["root"], json!(root.to_string_lossy()));
        assert!(listed["count"].as_u64().unwrap() >= 2);

        let grepped = grep(&snap, &json!({"root": root, "pattern": "line"}));
        assert_eq!(grepped["ok"], true, "{grepped}");
        assert!(grepped["matches"].as_array().unwrap().len() >= 2);

        // `herdr_fs_image` shares the same validated-root entry point: the
        // operational root is accepted and the content gate is what rejects a
        // non-image, never the root gate.
        let imaged = image(&snap, &json!({"path": file}));
        assert_eq!(
            imaged.unwrap_err()["reason"],
            "unsupported_image",
            "image must reach the content gate on an operational root"
        );

        // A sibling outside the proven root stays refused.
        let sibling = std::env::temp_dir().join(format!(
            "herdr-mcp-fs-operational-sibling-{}",
            std::process::id()
        ));
        fs::create_dir_all(&sibling).unwrap();
        fs::write(sibling.join("other.md"), "other\n").unwrap();
        let refused = read(&snap, &json!({"path": sibling.join("other.md")}));
        assert_eq!(refused["reason"], "outside_managed_roots");
        let image_outside = image(&snap, &json!({"path": sibling.join("other.md")}));
        assert_eq!(
            image_outside.unwrap_err()["reason"],
            "outside_managed_roots"
        );
        fs::remove_dir_all(&sibling).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reads_batch_applies_the_same_gates_and_per_entry_budget() {
        let root = operational_root();
        let first = root.join("a.md");
        let second = root.join("nested/b.md");
        fs::write(&first, "one\ntwo\nthree\n").unwrap();
        fs::write(&second, "inner\n").unwrap();
        let snap = operational_snapshot(&root);

        let batch = read(
            &snap,
            &json!({
                "reads": [
                    {"path": first, "start_line": 2, "end_line": 3},
                    {"path": second},
                    {"path": std::env::temp_dir().join(format!("herdr-mcp-fs-outside-{}", std::process::id())).join("x.md")}
                ]
            }),
        );
        // A refused entry reports its own ok:false without aborting the batch.
        assert_eq!(batch["ok"], false, "{batch}");
        let entries = batch["reads"].as_array().unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0]["ok"], true);
        assert_eq!(entries[0]["content"], "two\nthree");
        assert_eq!(entries[1]["ok"], true);
        assert_eq!(entries[1]["content"], "inner\n");
        assert_eq!(entries[2]["reason"], "outside_managed_roots");

        // read_with_topology also supports reads[] batch mode.
        let topology = crate::projects::derive_routing(&snap);
        let topo_batch = read_with_topology(
            &topology,
            &json!({"reads": [{"path": first, "start_line": 1, "end_line": 1}, {"path": second}]}),
        );
        assert_eq!(topo_batch["ok"], true, "{topo_batch}");
        assert_eq!(topo_batch["reads"][0]["content"], "one");
        assert_eq!(topo_batch["reads"][1]["content"], "inner\n");

        // Single-mode keys must not leak in alongside reads[].
        for args in [
            json!({"reads": [{"path": first}], "path": first}),
            json!({"reads": [{"path": first}], "max_bytes": 8}),
        ] {
            let refused = read(&snap, &args);
            assert_eq!(refused["code"], "invalid_params", "{refused}");
        }
        // Shape validation: non-array, empty, oversized batches, non-object and nested reads[] refuse.
        for args in [
            json!({"reads": "a.md"}),
            json!({"reads": []}),
            json!({"reads": vec![json!({"path": first}); 33]}),
            json!({"reads": [1]}),
            json!({"reads": [{"reads": [{"path": first}]}]}),
        ] {
            let refused = read(&snap, &args);
            assert_eq!(refused["ok"], false, "{refused}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn byte_budget_never_returns_partial_line() {
        let lines = ["1234", "5678", "9"];
        let (content, delivered, truncated) = truncate_complete_lines(&lines, 7);
        assert_eq!(content, "1234");
        assert_eq!(delivered, 1);
        assert!(truncated);
    }

    #[test]
    fn glob_matches_expected_names() {
        let regex = glob_regex("*.rs").unwrap();
        assert!(regex.is_match("main.rs"));
        assert!(!regex.is_match("main.ts"));
    }

    #[cfg(unix)]
    #[test]
    fn rg_timeout_reaps_the_exact_child() {
        use std::os::unix::fs::PermissionsExt;
        let root = test_root("rg-timeout");
        fs::create_dir_all(&root).unwrap();
        let fake_rg = root.join("rg");
        // `wait_bounded` starts its window at spawn, so the window covers the
        // child's fork/exec + dash startup. A 30ms window raced that startup on
        // loaded CI runners: the timeout SIGTERM landed while the child was
        // still `/bin/sh`, the shell died by signal before `exec sleep`, and
        // the outcome was misclassified as Unavailable instead of TimedOut.
        //
        // The fake rg therefore makes premature termination benign and its
        // progress observable:
        // - `trap '' TERM` keeps a startup-phase SIGTERM from killing the
        //   child, so only a genuine timeout can end it (and the production
        //   TERM -> grace -> SIGKILL -> reap chain is exercised for real);
        // - `$0.started` records that the script actually reached its
        //   long-running state, turning any residual race into a named
        //   failure instead of a silent classification flip;
        // - `exec /bin/sleep 30` uses an absolute path so no PATH mutation
        //   can turn the run into a fast exit-code failure.
        // The window is sized orders of magnitude above worst-case startup
        // latency; beating it would require a multi-second scheduling stall.
        fs::write(
            &fake_rg,
            "#!/bin/sh\ntrap '' TERM\n: > \"$0.started\"\nexec /bin/sleep 30\n",
        )
        .unwrap();
        fs::set_permissions(&fake_rg, fs::Permissions::from_mode(0o755)).unwrap();
        let started = root.join("rg.started");
        let wait_until_script_started = |_: u32| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !started.is_file() {
                assert!(
                    Instant::now() < deadline,
                    "fake rg never reached its long-running state"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        let outcome = try_grep_rg(&GrepRgOptions {
            rg: &fake_rg,
            search_root: &root,
            pattern: "needle",
            regex_mode: false,
            case_insensitive: false,
            glob: None,
            max_matches: 10,
            max_bytes: 1024,
            timeout: Duration::from_millis(100),
            linked_worktree: false,
            before_wait: Some(&wait_until_script_started),
        });
        let GrepRgOutcome::TimedOut { pid } = outcome else {
            panic!(
                "expected timed-out fake rg (script_started={})",
                started.exists()
            );
        };
        assert!(
            started.is_file(),
            "fake rg never reached its long-running state before the timeout"
        );
        assert!(unsafe { libc::kill(pid as i32, 0) } != 0);
        fs::remove_dir_all(root).unwrap();
    }

    /// user operator | Given one oversized file that rg reports many hits in
    /// plus a small file with a hit | When fs_grep finishes with matches |
    /// Then the oversized file is counted once and the count reaches the
    /// successful result.
    #[cfg(unix)]
    #[test]
    fn rg_counts_each_oversized_file_once_and_reports_it_on_success() {
        use std::os::unix::fs::PermissionsExt;
        let root = test_root("rg-skip-dedup");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("big.rs"), "needle\n".repeat(512)).unwrap();
        fs::write(root.join("small.rs"), "needle\n").unwrap();
        let fake_rg = root.join("rg");
        fs::write(
            &fake_rg,
            "#!/bin/sh\nprintf 'big.rs:1:needle\\nbig.rs:2:needle\\nbig.rs:3:needle\\nsmall.rs:1:needle\\n'\n",
        )
        .unwrap();
        fs::set_permissions(&fake_rg, fs::Permissions::from_mode(0o755)).unwrap();

        let outcome = try_grep_rg(&GrepRgOptions {
            rg: &fake_rg,
            search_root: &root,
            pattern: "needle",
            regex_mode: false,
            case_insensitive: false,
            glob: None,
            max_matches: 64,
            max_bytes: 1024,
            timeout: Duration::from_secs(10),
            linked_worktree: false,
            before_wait: None,
        });
        let GrepRgOutcome::Complete {
            matches,
            truncated,
            skipped_large_files,
        } = outcome
        else {
            panic!("fake rg should complete");
        };
        assert_eq!(matches.len(), 1);
        assert!(truncated);
        assert_eq!(skipped_large_files, 1);

        let result = finish_grep_result(&root, matches, truncated, skipped_large_files, "rg", 0, 1);
        assert_eq!(result["ok"], true);
        assert_eq!(result["skipped_large_files"], 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn parse_rg_line_splits_file_line_content() {
        let (file, line, content) = parse_rg_line("/repo/src/lib.rs:3:alpha two").unwrap();
        assert_eq!(file, "/repo/src/lib.rs");
        assert_eq!(line, 3);
        assert_eq!(content, "alpha two");
        assert!(parse_rg_line("not a match").is_none());
    }

    #[test]
    fn empty_truncated_grep_fails_closed() {
        let result = finish_grep_result(Path::new("/repo"), vec![], true, 2, "rust", 0, 1);
        assert_eq!(result["ok"], false);
        assert_eq!(result["code"], "grep_incomplete");
        assert_eq!(result["skipped_large_files"], 2);
    }

    /// user operator | Given a project file larger than `max_bytes` | When
    /// fs_grep finds no other hit | Then `grep_incomplete` names how many
    /// files were skipped for size so the caller can raise `max_bytes`.
    #[test]
    fn oversized_file_skip_is_counted_in_grep_incomplete() {
        let root = test_root("grep-large");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("big.rs"), "needle\n".repeat(2048)).unwrap();

        let snapshot = json!({
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": root}],
            "agents": []
        });
        // `rg: None` exercises the in-process walk path deterministically.
        let args = json!({"root": root, "pattern": "needle", "max_bytes": 1024});
        let result = grep_with_backend(&snapshot, &args, None);
        assert_eq!(result["ok"], false);
        assert_eq!(result["code"], "grep_incomplete");
        assert_eq!(result["skipped_large_files"], 1);

        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn herdr_worktree_grep_prefers_in_process_without_touching_git_metadata() {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let worktree = home.join(".herdr/worktrees/project/crates/herdr-mcp/src");
        let outside = home.join("Documents/project");
        let parent_escape = home.join(".herdr/worktrees/../Documents/project");

        assert!(grep_prefers_in_process(&json!({"root": worktree})));
        assert!(!grep_prefers_in_process(&json!({"root": outside})));
        assert!(!grep_prefers_in_process(&json!({"root": parent_escape})));
    }

    /// user operator | Given a macOS linked worktree whose `.git` file points
    /// under a TCC-protected directory | When fs_grep runs | Then `rg` still
    /// serves the search, but only with flags that disable all Git/ignore
    /// discovery and exclude the `.git` entry itself.
    #[cfg(target_os = "macos")]
    #[test]
    fn linked_worktree_uses_restricted_rg_without_git_discovery() {
        use std::os::unix::fs::PermissionsExt;
        let root = test_root("linked-worktree-grep");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join(".git"),
            "gitdir: /Users/example/Documents/repo/.git/worktrees/uat\n",
        )
        .unwrap();
        fs::write(root.join("src/lib.rs"), "needle\n").unwrap();

        let marker = root.join("fake-rg-args");
        let fake_rg = root.join("fake-rg");
        fs::write(
            &fake_rg,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf 'src/lib.rs:1:needle\\n'\nexit 0\n",
                marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_rg, fs::Permissions::from_mode(0o755)).unwrap();

        let snapshot = json!({
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": root}],
            "agents": []
        });
        let args = json!({"root": root, "pattern": "needle", "glob": "*.rs"});
        let result = grep_with_backend(&snapshot, &args, Some(fake_rg));
        assert_eq!(result["ok"], true);
        assert_eq!(result["engine"], "rg");
        assert_eq!(result["count"], 1);

        let invoked = fs::read_to_string(&marker).unwrap();
        for flag in [
            "--no-require-git",
            "--no-ignore-vcs",
            "--no-ignore-parent",
            "--no-config",
            "!.git",
            "!.git/**",
        ] {
            assert!(
                invoked.lines().any(|arg| arg == flag),
                "restricted rg invocation missing {flag}: {invoked}"
            );
        }

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn grep_glob_matches_root_relative_paths_and_prunes_literal_prefix() {
        let matcher = grep_glob_matcher("extension/**/*.js").unwrap();
        let base = Path::new("/repo");
        assert!(matcher.matches(
            base,
            Path::new("/repo/extension/background.js"),
            "background.js"
        ));
        assert!(matcher.matches(
            base,
            Path::new("/repo/extension/content/wake.js"),
            "wake.js"
        ));
        assert!(!matcher.matches(base, Path::new("/repo/src/server.js"), "server.js"));
        assert_eq!(
            grep_search_root(base, "extension/**/*.js"),
            Path::new("/repo/extension")
        );
        assert_eq!(grep_search_root(base, "*.js"), base);
    }

    #[test]
    fn image_mime_accepts_only_supported_types() {
        assert_eq!(image_mime(Path::new("shot.PNG")), Some("image/png"));
        assert_eq!(image_mime(Path::new("photo.jpeg")), Some("image/jpeg"));
        assert_eq!(image_mime(Path::new("anim.gif")), Some("image/gif"));
        assert_eq!(image_mime(Path::new("screen.webp")), Some("image/webp"));
        assert_eq!(image_mime(Path::new("vector.svg")), None);
    }

    #[test]
    fn image_preview_stays_within_remote_frame_budget() {
        let width = 1024_u32;
        let height = 768_u32;
        let source = RgbImage::from_fn(width, height, |x, y| {
            let seed = x
                .wrapping_mul(1_664_525)
                .wrapping_add(y.wrapping_mul(1_013_904_223));
            Rgb([
                (seed & 0xff) as u8,
                ((seed >> 8) & 0xff) as u8,
                ((seed >> 16) & 0xff) as u8,
            ])
        });
        let mut cursor = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(source)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        let png = cursor.into_inner();
        assert!(png.len() > IMAGE_INLINE_SAFE_BYTES);

        let prepared = prepare_image_for_mcp(&png, "image/png").unwrap();
        assert!(prepared.preview);
        assert_eq!(prepared.mime_type, "image/jpeg");
        assert!(prepared.data.len() <= IMAGE_INLINE_SAFE_BYTES);
        assert!(prepared.width.unwrap() <= width);
        assert!(prepared.height.unwrap() <= height);
        image::load_from_memory(&prepared.data).unwrap();
    }

    #[test]
    fn small_image_payload_is_preserved_without_preview() {
        let bytes = vec![1_u8, 2, 3, 4];
        let prepared = prepare_image_for_mcp(&bytes, "image/png").unwrap();
        assert!(!prepared.preview);
        assert_eq!(prepared.mime_type, "image/png");
        assert_eq!(prepared.data, bytes);
    }

    /// Recursive listing keeps heavy artifact dirs visible but does not
    /// descend into them, so a huge `node_modules` cannot crowd source
    /// files out of the default entry window.
    #[test]
    fn recursive_list_keeps_heavy_dirs_visible_but_unexpanded() {
        let root = operational_root();
        fs::create_dir_all(root.join("node_modules")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        for index in 0..210 {
            fs::write(root.join(format!("node_modules/dep{index}.js")), "x").unwrap();
        }
        fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        let snap = operational_snapshot(&root);

        let listed = list(&snap, &json!({"path": root, "recursive": true}));
        assert_eq!(listed["ok"], true, "{listed}");
        let names: Vec<&str> = listed["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["name"].as_str())
            .collect();
        assert!(names.contains(&"node_modules"), "{names:?}");
        assert!(names.contains(&"src"), "{names:?}");
        assert!(names.contains(&"main.rs"), "{names:?}");
        assert!(
            !names.iter().any(|name| name.starts_with("dep")),
            "{names:?}"
        );
        assert_eq!(listed["truncated"], false, "{listed}");

        fs::remove_dir_all(&root).unwrap();
    }

    /// A glob that accepts the heavy dir's own name (e.g. `*`) opts it back
    /// into recursion; a glob like `*.js` that does not name the dir still
    /// suppresses descent.
    #[test]
    fn recursive_list_glob_opt_in_controls_heavy_dir_descent() {
        let root = operational_root();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("node_modules/pkg/index.js"), "x").unwrap();
        fs::write(root.join("src/tool.js"), "x").unwrap();
        let snap = operational_snapshot(&root);

        let everything = list(
            &snap,
            &json!({"path": root, "recursive": true, "glob": "*"}),
        );
        assert_eq!(everything["ok"], true, "{everything}");
        let paths: Vec<&str> = everything["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["relative_path"].as_str())
            .collect();
        assert!(
            paths.iter().any(|path| path
                .replace('\\', "/")
                .contains("node_modules/pkg/index.js")),
            "glob=* must descend into node_modules: {paths:?}"
        );

        let js_only = list(
            &snap,
            &json!({"path": root, "recursive": true, "glob": "*.js"}),
        );
        assert_eq!(js_only["ok"], true, "{js_only}");
        let js_paths: Vec<&str> = js_only["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["relative_path"].as_str())
            .collect();
        assert!(
            js_paths
                .iter()
                .any(|path| path.replace('\\', "/").contains("src/tool.js")),
            "{js_paths:?}"
        );
        assert!(
            !js_paths.iter().any(|path| path.contains("node_modules")),
            "glob=*.js must not descend into node_modules: {js_paths:?}"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    /// A start path already inside a heavy directory lists it fully.
    #[test]
    fn recursive_list_descends_when_start_is_inside_heavy_dir() {
        let root = operational_root();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::write(root.join("node_modules/pkg/index.js"), "x").unwrap();
        let snap = operational_snapshot(&root);

        let listed = list(
            &snap,
            &json!({"path": root.join("node_modules"), "recursive": true}),
        );
        assert_eq!(listed["ok"], true, "{listed}");
        let paths: Vec<&str> = listed["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["relative_path"].as_str())
            .collect();
        assert!(
            paths
                .iter()
                .any(|path| path.replace('\\', "/").contains("pkg/index.js")),
            "{paths:?}"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn read_list_and_grep_share_managed_root_and_secret_gate() {
        use std::process::Command;
        let root = test_root("fs-tools");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("extension/content")).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        fs::write(root.join("src/lib.rs"), "alpha\nbeta\nalpha two\n").unwrap();
        fs::write(
            root.join("extension/content/wake.js"),
            "const autoContinue = 'SCROLL independent';\n",
        )
        .unwrap();
        fs::write(root.join(".env"), "DO_NOT_READ=1\n").unwrap();
        let snapshot = json!({"panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": root}], "agents": []});

        let read_result = read(
            &snapshot,
            &json!({"path": root.join("src/lib.rs"), "start_line": 2, "end_line": 3}),
        );
        assert_eq!(read_result["ok"], true);
        assert_eq!(read_result["content"], "beta\nalpha two");

        let list_result = list(
            &snapshot,
            &json!({"path": root, "recursive": true, "glob": "*.rs"}),
        );
        assert_eq!(list_result["ok"], true);
        assert_eq!(list_result["count"], 1);
        assert_eq!(list_result["entries"][0]["name"], "lib.rs");

        let grep_result = grep(
            &snapshot,
            &json!({"root": root, "pattern": "alpha", "glob": "*.rs"}),
        );
        assert_eq!(grep_result["ok"], true);
        assert_eq!(grep_result["phase"], "completed");
        assert!(grep_result["started_at"].as_str().is_some());
        assert_eq!(grep_result["progress"]["matches"], 2);
        assert_eq!(grep_result["progress"]["files"], 1);
        assert!(grep_result["progress"]["elapsed_ms"].as_u64().is_some());
        assert_eq!(grep_result["count"], 2);
        let engine = grep_result["engine"].as_str().unwrap();
        if discover_rg().is_some() {
            assert_eq!(engine, "rg");
        } else {
            assert_eq!(engine, "rust");
        }
        assert_eq!(grep_result["counts"]["files"], 1);
        assert_eq!(grep_result["counts"]["matches"], 2);
        assert!(grep_result.get("compacted").is_none());
        assert!(grep_result["matches"].as_array().is_some());
        assert!(
            grep_result["matches"][0]["file"]
                .as_str()
                .unwrap()
                .contains("lib.rs")
        );

        let rust_only = grep_with_backend(
            &snapshot,
            &json!({"root": root, "pattern": "alpha", "glob": "*.rs"}),
            None,
        );
        assert_eq!(rust_only["ok"], true);
        assert_eq!(rust_only["engine"], "rust");
        assert_eq!(rust_only["count"], 2);
        assert_eq!(rust_only["counts"]["files"], 1);
        assert_eq!(rust_only["counts"]["matches"], 2);
        assert!(rust_only.get("compacted").is_none());

        let secret_grep = grep(&snapshot, &json!({"root": root, "pattern": "DO_NOT_READ"}));
        assert_eq!(secret_grep["ok"], true);
        assert_eq!(secret_grep["count"], 0);
        let secret_engine = secret_grep["engine"].as_str().unwrap();
        assert!(secret_engine == "rg" || secret_engine == "rust");
        assert_eq!(secret_grep["counts"]["files"], 0);
        assert_eq!(secret_grep["counts"]["matches"], 0);
        assert!(secret_grep.get("compacted").is_none());
        let secret_matches = secret_grep["matches"].as_array().unwrap();
        assert!(secret_matches.is_empty());
        assert!(
            !serde_json::to_string(&secret_grep)
                .unwrap()
                .contains(".env")
        );

        let path_glob_result = grep(
            &snapshot,
            &json!({
                "root": root,
                "pattern": "scroll",
                "case_insensitive": true,
                "glob": "extension/**/*.js",
                "max_matches": 200,
            }),
        );
        assert_eq!(path_glob_result["ok"], true);
        assert_eq!(path_glob_result["count"], 1);
        let path_engine = path_glob_result["engine"].as_str().unwrap();
        assert!(path_engine == "rg" || path_engine == "rust");
        assert!(
            path_glob_result["matches"][0]["file"]
                .as_str()
                .unwrap()
                .ends_with("extension/content/wake.js")
        );
        assert_eq!(resolve_grep_search_root(&root, "missing/**/*.js"), root);
        let absolute_glob = grep(
            &snapshot,
            &json!({"root": root, "pattern": "scroll", "glob": "/extension/**/*.js"}),
        );
        assert_eq!(absolute_glob["ok"], false);
        assert_eq!(absolute_glob["code"], "invalid_params");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = test_root("fs-tools-outside");
            fs::create_dir_all(&outside).unwrap();
            fs::write(outside.join("escaped.js"), "scroll\n").unwrap();
            symlink(&outside, root.join("escape")).unwrap();
            assert_eq!(resolve_grep_search_root(&root, "escape/**/*.js"), root);
            let escaped = grep(
                &snapshot,
                &json!({"root": root, "pattern": "scroll", "glob": "escape/**/*.js"}),
            );
            assert_eq!(escaped["ok"], true);
            assert_eq!(escaped["count"], 0);
            fs::remove_dir_all(outside).unwrap();
        }

        let secret_result = read(&snapshot, &json!({"path": root.join(".env")}));
        assert_eq!(secret_result["reason"], "secret_path_denied");

        // Credential *directories* are denied as whole subtrees, not only their
        // secret-looking files (#938): a read is refused and a listing/grep must
        // not disclose the credential file names either.
        fs::create_dir_all(root.join(".ssh")).unwrap();
        fs::write(root.join(".ssh/config"), "Host example\n").unwrap();
        fs::create_dir_all(root.join(".config/gh")).unwrap();
        fs::write(root.join(".config/gh/hosts.yml"), "github.com:\n").unwrap();
        for relative in [".ssh/config", ".config/gh/hosts.yml"] {
            let denied = read(&snapshot, &json!({"path": root.join(relative)}));
            assert_eq!(denied["ok"], false, "{relative}: {denied}");
            assert_eq!(
                denied["reason"], "secret_path_denied",
                "{relative}: {denied}"
            );
        }
        let listed = list(&snapshot, &json!({"path": root, "recursive": true}));
        assert_eq!(listed["ok"], true, "{listed}");
        assert!(
            !listed.to_string().contains(".ssh") && !listed.to_string().contains("hosts.yml"),
            "credential directories must not be listed: {listed}"
        );
        let grepped = grep(&snapshot, &json!({"root": root, "pattern": "Host"}));
        assert_eq!(grepped["count"], 0, "{grepped}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn compact_grep_matches_groups_by_file() {
        let matches = vec![
            json!({"file": "src/lib.rs", "line": 10, "content": "fn foo"}),
            json!({"file": "src/lib.rs", "line": 20, "content": "fn bar"}),
            json!({"file": "src/lib.rs", "line": 30, "content": "fn baz"}),
            json!({"file": "docs/x.md", "line": 1, "content": "note"}),
        ];
        let compact = compact_grep_matches(&matches).unwrap();
        assert_eq!(compact.match_count, 4);
        assert_eq!(compact.counts["files"], 2);
        assert_eq!(compact.counts["matches"], 4);
        assert!(compact.grouped.contains("src/lib.rs (3)"));
        assert!(compact.grouped.contains(" 10: fn foo"));
        assert!(compact.grouped.contains(" 20: fn bar"));
        assert!(compact.grouped.contains("docs/x.md (1)"));
        assert!(compact.grouped.contains(" 1: note"));
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn grep_compacts_matches_when_many_hits_across_dirs() {
        use std::process::Command;
        let root = test_root("fs-grep-compact");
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
        let mut src_lib = String::new();
        for index in 0..15 {
            src_lib.push_str(&format!("fn hit_{index}()\n"));
        }
        fs::write(root.join("src/lib.rs"), src_lib).unwrap();
        let mut src_util = String::new();
        for index in 0..10 {
            src_util.push_str(&format!("fn hit_util_{index}()\n"));
        }
        fs::write(root.join("src/util.rs"), src_util).unwrap();
        let mut docs = String::new();
        for index in 0..5 {
            docs.push_str(&format!("hit doc {index}\n"));
        }
        fs::write(root.join("docs/notes.md"), docs).unwrap();
        fs::write(root.join(".env"), "hit DO_NOT_READ=1\n").unwrap();
        fs::write(
            root.join("src/big.txt"),
            format!("{}\nhit huge\n", "x".repeat(400)),
        )
        .unwrap();

        let snapshot = json!({"panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": root}], "agents": []});
        let result = grep(
            &snapshot,
            &json!({"root": root, "pattern": "hit", "max_matches": 200}),
        );
        assert_eq!(result["ok"], true);
        assert_eq!(result["truncated"], false);
        assert_eq!(result["compacted"], true);
        assert_eq!(result["counts"]["files"], 4);
        assert_eq!(result["counts"]["matches"], 31);
        assert_eq!(result["count"], 31);
        let engine = result["engine"].as_str().unwrap();
        assert!(engine == "rg" || engine == "rust");
        let listing = result["matches"].as_str().unwrap();
        assert!(listing.contains("lib.rs (15)"));
        assert!(listing.contains("util.rs (10)"));
        assert!(listing.contains("notes.md (5)"));
        assert!(listing.contains("big.txt (1)"));
        assert!(listing.contains(" 1: fn hit_0()"));
        assert!(listing.contains(" 15: fn hit_14()"));
        assert!(listing.contains(" 1: fn hit_util_0()"));
        assert!(listing.contains(" 1: hit doc 0"));
        assert!(listing.contains("hit huge"));
        assert!(!listing.contains(".env"));
        assert!(!listing.contains("DO_NOT_READ"));

        let truncated_count = grep(
            &snapshot,
            &json!({"root": root, "pattern": "hit", "max_matches": 10}),
        );
        assert_eq!(truncated_count["ok"], true);
        assert_eq!(truncated_count["truncated"], true);
        assert_eq!(truncated_count["count"], 10);
        assert!(truncated_count.get("compacted").is_none());
        assert!(truncated_count.get("counts").is_none());
        assert!(truncated_count["matches"].as_array().is_some());
        assert!(
            !truncated_count["matches"][0]["file"]
                .as_str()
                .unwrap()
                .contains(".env")
        );

        let truncated_bytes = grep(
            &snapshot,
            &json!({
                "root": root,
                "pattern": "hit",
                "max_matches": 200,
                "max_bytes": 200,
            }),
        );
        assert_eq!(truncated_bytes["ok"], true);
        assert_eq!(truncated_bytes["truncated"], true);
        assert!(truncated_bytes.get("compacted").is_none());
        assert!(truncated_bytes.get("counts").is_none());
        assert!(truncated_bytes["matches"].as_array().is_some());
        let listing = serde_json::to_string(&truncated_bytes["matches"]).unwrap();
        assert!(!listing.contains("lib.rs (15)"));
        assert!(!listing.contains(".env"));

        fs::remove_dir_all(root).unwrap();
    }
}
