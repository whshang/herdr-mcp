//! Strongly-verified local session JSONL baseline capture and bounded
//! post-timeout delivery evidence probing (#1009 Phase B).
//!
//! All functions in this module are pure or filesystem-only and MUST NEVER
//! acquire `PromptRegistryInner::task_mutations` or `StateStore` locks.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::env;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

pub(crate) const SESSION_JSONL_MAX_SCAN_BYTES: u64 = 2 * 1024 * 1024;
pub(crate) const SESSION_JSONL_MAX_LINES: usize = 4_096;
pub(crate) const SESSION_JSONL_MAX_LINE_BYTES: usize = 512 * 1024;
pub(crate) const SESSION_JSONL_ANCHOR_BYTES: usize = 256;

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SessionJsonlBaseline {
    pub canonical_path: String,
    pub baseline_offset: u64,
    /// SHA-256 hex (64 chars) of `normalize_prompt_text(&dispatch_text)`.
    /// Raw prompt text is never persisted here.
    pub prompt_sha256: String,
    /// Timestamp captured right before `agent.prompt` to eliminate
    /// `created_at_ms` inversion against concurrent dispatches.
    #[serde(default)]
    pub baseline_captured_at_ms: u64,
    /// Process-local monotonic dispatch sequence (`local_dispatch_seq`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub injected_task_identity: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_dev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_ino: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail_anchor_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AllowedSessionRoot {
    pub path: PathBuf,
    pub require_sessions_component: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeSealReason {
    Truncated,
    IdentityChanged,
    ContentAnchorMismatch,
    SymlinkOrPathViolation,
    FileMissing,
    LaterDispatchOverlap,
    ScanBudgetExceeded,
}

impl ProbeSealReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Truncated => "truncated",
            Self::IdentityChanged => "identity_changed",
            Self::ContentAnchorMismatch => "content_anchor_mismatch",
            Self::SymlinkOrPathViolation => "symlink_or_path_violation",
            Self::FileMissing => "file_missing",
            Self::LaterDispatchOverlap => "later_dispatch_overlap",
            Self::ScanBudgetExceeded => "scan_budget_exceeded",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JsonlProbeOutcome {
    Matched { matched_end_offset: u64 },
    NoMatchYet,
    Sealed(ProbeSealReason),
    Unavailable,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SessionJsonlMatcher<'a> {
    pub expected_marker: Option<&'a str>,
}

#[cfg(test)]
std::thread_local! {
    static TEST_ALLOWED_SESSION_ROOTS: std::cell::RefCell<Option<Vec<AllowedSessionRoot>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct TestAllowedSessionRootsGuard {
    previous: Option<Vec<AllowedSessionRoot>>,
}

#[cfg(test)]
impl Drop for TestAllowedSessionRootsGuard {
    fn drop(&mut self) {
        TEST_ALLOWED_SESSION_ROOTS.with(|slot| {
            *slot.borrow_mut() = self.previous.take();
        });
    }
}

#[cfg(test)]
pub(crate) fn set_test_allowed_session_roots(
    roots: Vec<AllowedSessionRoot>,
) -> TestAllowedSessionRootsGuard {
    let previous = TEST_ALLOWED_SESSION_ROOTS.with(|slot| slot.borrow_mut().replace(roots));
    TestAllowedSessionRootsGuard { previous }
}

pub(crate) fn normalize_prompt_text(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .to_owned()
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

pub(crate) fn allowed_session_roots() -> Vec<AllowedSessionRoot> {
    #[cfg(test)]
    if let Some(roots) = TEST_ALLOWED_SESSION_ROOTS.with(|slot| slot.borrow().clone()) {
        return roots;
    }
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let codex_home = env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|path| path.join(".codex")));
    let mut roots = Vec::new();
    if let Some(codex) = codex_home {
        roots.push(AllowedSessionRoot {
            path: codex.join("sessions"),
            require_sessions_component: false,
        });
    }
    if let Some(home) = home {
        for (rel, req_sessions) in [
            (".claude/projects", false),
            (".pi/agent/sessions", false),
            (".omp", true),
            (".factory/sessions", false),
            (".grok/sessions", false),
            (".cursor/projects", false),
        ] {
            roots.push(AllowedSessionRoot {
                path: home.join(rel),
                require_sessions_component: req_sessions,
            });
        }
    }
    roots
}

fn normalize_platform_path_for_prefix(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        if let Some(stripped) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
        path.to_path_buf()
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(rest) = path.strip_prefix("/private") {
            let mut out = PathBuf::from("/");
            out.push(rest);
            return out;
        }
        path.to_path_buf()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        path.to_path_buf()
    }
}

fn components_match(left: Component<'_>, right: Component<'_>) -> bool {
    #[cfg(windows)]
    {
        left.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

pub(crate) fn strip_root_prefix(path: &Path, root: &Path) -> Option<PathBuf> {
    let norm_path = normalize_platform_path_for_prefix(path);
    let norm_root = normalize_platform_path_for_prefix(root);
    let mut path_comps = norm_path.components();
    for root_comp in norm_root.components() {
        let path_comp = path_comps.next()?;
        if !components_match(path_comp, root_comp) {
            return None;
        }
    }
    let rel: PathBuf = path_comps.collect();
    (!rel.as_os_str().is_empty()).then_some(rel)
}

fn has_sessions_component(rel: &Path) -> bool {
    rel.components().any(|comp| match comp {
        Component::Normal(seg) => {
            #[cfg(windows)]
            {
                seg.to_string_lossy().eq_ignore_ascii_case("sessions")
            }
            #[cfg(not(windows))]
            {
                seg == "sessions"
            }
        }
        _ => false,
    })
}

fn is_jsonl_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
}

fn metadata_is_symlink_or_reparse(meta: &Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if (meta.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT)
            != 0
        {
            return true;
        }
    }
    false
}

fn file_created_ns(meta: &Metadata) -> Option<u64> {
    let created = meta.created().ok()?;
    let duration = created.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(duration.as_nanos()).ok()
}

enum OpenVerifiedError {
    Sealed(ProbeSealReason),
    Unavailable,
}

fn open_verified_session_file(
    raw_path: &Path,
    allowed_roots: &[AllowedSessionRoot],
) -> Result<(File, PathBuf, Option<u64>, Option<u64>), OpenVerifiedError> {
    if !raw_path.is_absolute()
        || raw_path
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        || !is_jsonl_extension(raw_path)
    {
        return Err(OpenVerifiedError::Sealed(
            ProbeSealReason::SymlinkOrPathViolation,
        ));
    }

    let lexical = crate::fs_security::normalize_lexical(raw_path);
    if crate::macos_permissions::runtime_must_not_probe(&lexical) {
        return Err(OpenVerifiedError::Sealed(
            ProbeSealReason::SymlinkOrPathViolation,
        ));
    }

    let mut matched: Option<(&AllowedSessionRoot, PathBuf, PathBuf)> = None;
    for root in allowed_roots {
        if !root.path.is_absolute() {
            continue;
        }
        let lexical_root = crate::fs_security::normalize_lexical(&root.path);
        if crate::macos_permissions::runtime_must_not_probe(&lexical_root) {
            continue;
        }
        let Ok(canon_root) = fs::canonicalize(&root.path) else {
            continue;
        };
        if crate::macos_permissions::resolved_path_must_not_probe(&canon_root) {
            continue;
        }
        if let Some(rel) = strip_root_prefix(raw_path, &root.path) {
            matched = Some((root, root.path.clone(), rel));
            break;
        }
        if let Some(rel) = strip_root_prefix(raw_path, &canon_root) {
            matched = Some((root, canon_root, rel));
            break;
        }
    }

    let Some((matched_root, base_root, rel_path)) = matched else {
        return Err(OpenVerifiedError::Sealed(
            ProbeSealReason::SymlinkOrPathViolation,
        ));
    };

    if matched_root.require_sessions_component && !has_sessions_component(&rel_path) {
        return Err(OpenVerifiedError::Sealed(
            ProbeSealReason::SymlinkOrPathViolation,
        ));
    }

    // Walk every component from matched root down to the leaf using symlink_metadata.
    let mut cur = base_root.clone();
    let mut leaf_meta: Option<Metadata> = None;
    let rel_components: Vec<Component<'_>> = rel_path.components().collect();
    for (idx, comp) in rel_components.iter().enumerate() {
        let Component::Normal(seg) = comp else {
            return Err(OpenVerifiedError::Sealed(
                ProbeSealReason::SymlinkOrPathViolation,
            ));
        };
        cur.push(seg);
        let meta = match fs::symlink_metadata(&cur) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Err(OpenVerifiedError::Sealed(ProbeSealReason::FileMissing));
            }
            Err(_) => return Err(OpenVerifiedError::Unavailable),
        };
        if metadata_is_symlink_or_reparse(&meta) {
            return Err(OpenVerifiedError::Sealed(
                ProbeSealReason::SymlinkOrPathViolation,
            ));
        }
        let is_leaf = idx + 1 == rel_components.len();
        if is_leaf {
            if !meta.file_type().is_file() {
                return Err(OpenVerifiedError::Sealed(
                    ProbeSealReason::SymlinkOrPathViolation,
                ));
            }
            leaf_meta = Some(meta);
        } else if !meta.file_type().is_dir() {
            return Err(OpenVerifiedError::Sealed(
                ProbeSealReason::SymlinkOrPathViolation,
            ));
        }
    }

    let Some(leaf_meta) = leaf_meta else {
        return Err(OpenVerifiedError::Sealed(
            ProbeSealReason::SymlinkOrPathViolation,
        ));
    };

    let canon_root = match fs::canonicalize(&matched_root.path) {
        Ok(path) => path,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(OpenVerifiedError::Sealed(ProbeSealReason::FileMissing));
        }
        Err(_) => return Err(OpenVerifiedError::Unavailable),
    };
    let canon_path = match fs::canonicalize(raw_path) {
        Ok(path) => path,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(OpenVerifiedError::Sealed(ProbeSealReason::FileMissing));
        }
        Err(_) => return Err(OpenVerifiedError::Unavailable),
    };
    if crate::macos_permissions::resolved_path_must_not_probe(&canon_path) {
        return Err(OpenVerifiedError::Sealed(
            ProbeSealReason::SymlinkOrPathViolation,
        ));
    }
    let Some(canon_rel) = strip_root_prefix(&canon_path, &canon_root) else {
        return Err(OpenVerifiedError::Sealed(
            ProbeSealReason::SymlinkOrPathViolation,
        ));
    };
    if matched_root.require_sessions_component && !has_sessions_component(&canon_rel) {
        return Err(OpenVerifiedError::Sealed(
            ProbeSealReason::SymlinkOrPathViolation,
        ));
    }

    open_regular_file_no_follow(&canon_path, &leaf_meta)
}

#[cfg(unix)]
fn open_regular_file_no_follow(
    canon_path: &Path,
    leaf_meta: &Metadata,
) -> Result<(File, PathBuf, Option<u64>, Option<u64>), OpenVerifiedError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(canon_path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(OpenVerifiedError::Sealed(ProbeSealReason::FileMissing));
        }
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(OpenVerifiedError::Sealed(
                ProbeSealReason::SymlinkOrPathViolation,
            ));
        }
        Err(_) => return Err(OpenVerifiedError::Unavailable),
    };
    let fd_meta = file
        .metadata()
        .map_err(|_| OpenVerifiedError::Unavailable)?;
    if !fd_meta.file_type().is_file() {
        return Err(OpenVerifiedError::Sealed(
            ProbeSealReason::SymlinkOrPathViolation,
        ));
    }
    if fd_meta.dev() != leaf_meta.dev() || fd_meta.ino() != leaf_meta.ino() {
        return Err(OpenVerifiedError::Sealed(ProbeSealReason::IdentityChanged));
    }
    Ok((
        file,
        canon_path.to_path_buf(),
        Some(fd_meta.dev()),
        Some(fd_meta.ino()),
    ))
}

#[cfg(windows)]
fn open_regular_file_no_follow(
    canon_path: &Path,
    _leaf_meta: &Metadata,
) -> Result<(File, PathBuf, Option<u64>, Option<u64>), OpenVerifiedError> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_TYPE_DISK, GetFileInformationByHandle, GetFileType,
    };

    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(canon_path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(OpenVerifiedError::Sealed(ProbeSealReason::FileMissing));
        }
        Err(_) => return Err(OpenVerifiedError::Unavailable),
    };
    let handle = file.as_raw_handle() as HANDLE;
    if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
        return Err(OpenVerifiedError::Sealed(
            ProbeSealReason::SymlinkOrPathViolation,
        ));
    }
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return Err(OpenVerifiedError::Unavailable);
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(OpenVerifiedError::Sealed(
            ProbeSealReason::SymlinkOrPathViolation,
        ));
    }
    let fd_meta = file
        .metadata()
        .map_err(|_| OpenVerifiedError::Unavailable)?;
    if !fd_meta.file_type().is_file() {
        return Err(OpenVerifiedError::Sealed(
            ProbeSealReason::SymlinkOrPathViolation,
        ));
    }
    let dev = u64::from(info.dwVolumeSerialNumber);
    let ino = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok((file, canon_path.to_path_buf(), Some(dev), Some(ino)))
}

#[cfg(not(any(unix, windows)))]
fn open_regular_file_no_follow(
    canon_path: &Path,
    _leaf_meta: &Metadata,
) -> Result<(File, PathBuf, Option<u64>, Option<u64>), OpenVerifiedError> {
    let file = match OpenOptions::new().read(true).open(canon_path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(OpenVerifiedError::Sealed(ProbeSealReason::FileMissing));
        }
        Err(_) => return Err(OpenVerifiedError::Unavailable),
    };
    let fd_meta = file
        .metadata()
        .map_err(|_| OpenVerifiedError::Unavailable)?;
    if !fd_meta.file_type().is_file() {
        return Err(OpenVerifiedError::Sealed(
            ProbeSealReason::SymlinkOrPathViolation,
        ));
    }
    Ok((file, canon_path.to_path_buf(), None, None))
}

fn read_anchor_digest(file: &mut File, start: u64, len: usize) -> Option<String> {
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).ok()?;
    Some(sha256_hex(&buf))
}

pub(crate) fn capture_session_jsonl_baseline(
    raw_path: &str,
    dispatch_text: &str,
    injected_task_identity: bool,
    captured_at_ms: u64,
    dispatch_seq: Option<u64>,
) -> Option<SessionJsonlBaseline> {
    let roots = allowed_session_roots();
    capture_session_jsonl_baseline_with_roots(
        raw_path,
        dispatch_text,
        injected_task_identity,
        captured_at_ms,
        dispatch_seq,
        &roots,
    )
}

pub(crate) fn capture_session_jsonl_baseline_with_roots(
    raw_path: &str,
    dispatch_text: &str,
    injected_task_identity: bool,
    captured_at_ms: u64,
    dispatch_seq: Option<u64>,
    allowed_roots: &[AllowedSessionRoot],
) -> Option<SessionJsonlBaseline> {
    let normalized = normalize_prompt_text(dispatch_text);
    if normalized.is_empty() {
        return None;
    }
    let prompt_sha256 = sha256_hex(normalized.as_bytes());
    let (mut file, canon_path, file_dev, file_ino) =
        open_verified_session_file(Path::new(raw_path), allowed_roots).ok()?;
    let meta = file.metadata().ok()?;
    let baseline_offset = meta.len();
    let created_ns = file_created_ns(&meta);

    let (prefix_sha256, tail_anchor_sha256) = if baseline_offset > 0 {
        let anchor_len = usize::try_from(baseline_offset.min(SESSION_JSONL_ANCHOR_BYTES as u64))
            .unwrap_or(SESSION_JSONL_ANCHOR_BYTES);
        let prefix = read_anchor_digest(&mut file, 0, anchor_len)?;
        let tail_start = baseline_offset.saturating_sub(anchor_len as u64);
        let tail = read_anchor_digest(&mut file, tail_start, anchor_len)?;
        (Some(prefix), Some(tail))
    } else {
        (None, None)
    };

    Some(SessionJsonlBaseline {
        canonical_path: canon_path.to_string_lossy().into_owned(),
        baseline_offset,
        prompt_sha256,
        baseline_captured_at_ms: captured_at_ms,
        dispatch_seq,
        injected_task_identity,
        file_dev,
        file_ino,
        created_ns,
        prefix_sha256,
        tail_anchor_sha256,
    })
}

pub(crate) fn probe_session_jsonl(
    baseline: &SessionJsonlBaseline,
    scan_cap_offset: Option<u64>,
    matcher: SessionJsonlMatcher<'_>,
) -> JsonlProbeOutcome {
    let roots = allowed_session_roots();
    probe_session_jsonl_with_roots(baseline, scan_cap_offset, matcher, &roots)
}

pub(crate) fn probe_session_jsonl_with_roots(
    baseline: &SessionJsonlBaseline,
    scan_cap_offset: Option<u64>,
    matcher: SessionJsonlMatcher<'_>,
    allowed_roots: &[AllowedSessionRoot],
) -> JsonlProbeOutcome {
    let (mut file, canon_path, current_dev, current_ino) =
        match open_verified_session_file(Path::new(&baseline.canonical_path), allowed_roots) {
            Ok(opened) => opened,
            Err(OpenVerifiedError::Sealed(reason)) => return JsonlProbeOutcome::Sealed(reason),
            Err(OpenVerifiedError::Unavailable) => return JsonlProbeOutcome::Unavailable,
        };
    if canon_path.to_string_lossy() != baseline.canonical_path {
        return JsonlProbeOutcome::Sealed(ProbeSealReason::IdentityChanged);
    }
    if baseline.file_dev.is_some() != current_dev.is_some()
        || baseline.file_ino.is_some() != current_ino.is_some()
        || baseline.file_dev != current_dev
        || baseline.file_ino != current_ino
    {
        return JsonlProbeOutcome::Sealed(ProbeSealReason::IdentityChanged);
    }

    let Ok(meta) = file.metadata() else {
        return JsonlProbeOutcome::Unavailable;
    };
    if let (Some(expected_created), Some(actual_created)) =
        (baseline.created_ns, file_created_ns(&meta))
        && expected_created != actual_created
    {
        return JsonlProbeOutcome::Sealed(ProbeSealReason::IdentityChanged);
    }

    let current_len = meta.len();
    if current_len < baseline.baseline_offset {
        return JsonlProbeOutcome::Sealed(ProbeSealReason::Truncated);
    }

    if baseline.baseline_offset > 0 {
        let (Some(expected_prefix), Some(expected_tail)) = (
            baseline.prefix_sha256.as_deref(),
            baseline.tail_anchor_sha256.as_deref(),
        ) else {
            return JsonlProbeOutcome::Sealed(ProbeSealReason::ContentAnchorMismatch);
        };
        let anchor_len = usize::try_from(
            baseline
                .baseline_offset
                .min(SESSION_JSONL_ANCHOR_BYTES as u64),
        )
        .unwrap_or(SESSION_JSONL_ANCHOR_BYTES);
        let Some(actual_prefix) = read_anchor_digest(&mut file, 0, anchor_len) else {
            return JsonlProbeOutcome::Sealed(ProbeSealReason::ContentAnchorMismatch);
        };
        let tail_start = baseline.baseline_offset.saturating_sub(anchor_len as u64);
        let Some(actual_tail) = read_anchor_digest(&mut file, tail_start, anchor_len) else {
            return JsonlProbeOutcome::Sealed(ProbeSealReason::ContentAnchorMismatch);
        };
        if actual_prefix != expected_prefix || actual_tail != expected_tail {
            return JsonlProbeOutcome::Sealed(ProbeSealReason::ContentAnchorMismatch);
        }
    }

    let window_end = match scan_cap_offset {
        Some(cap) if cap <= baseline.baseline_offset => {
            return JsonlProbeOutcome::Sealed(ProbeSealReason::LaterDispatchOverlap);
        }
        Some(cap) => current_len.min(cap),
        None => current_len,
    };
    let max_scan_end = baseline
        .baseline_offset
        .saturating_add(SESSION_JSONL_MAX_SCAN_BYTES);
    let effective_end = window_end.min(max_scan_end);
    if effective_end <= baseline.baseline_offset {
        return if scan_cap_offset.is_some_and(|cap| current_len >= cap) {
            JsonlProbeOutcome::Sealed(ProbeSealReason::LaterDispatchOverlap)
        } else {
            JsonlProbeOutcome::NoMatchYet
        };
    }

    if file
        .seek(SeekFrom::Start(baseline.baseline_offset))
        .is_err()
    {
        return JsonlProbeOutcome::Unavailable;
    }
    let max_read = effective_end - baseline.baseline_offset;
    let mut reader = BufReader::new(file.take(max_read));
    let mut offset = baseline.baseline_offset;
    let mut lines_scanned = 0usize;

    while offset < effective_end && lines_scanned < SESSION_JSONL_MAX_LINES {
        let mut line = Vec::new();
        let read = match reader
            .by_ref()
            .take(SESSION_JSONL_MAX_LINE_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
        {
            Ok(read) => read,
            Err(_) => return JsonlProbeOutcome::Unavailable,
        };
        if read == 0 {
            break;
        }
        if !line.ends_with(b"\n") {
            if read <= SESSION_JSONL_MAX_LINE_BYTES {
                // Incomplete trailing line without '\n' or hit effective_end mid-line.
                break;
            }
            // Oversized line (> 512 KiB): drain until '\n' or window end without allocating.
            let mut drained = read as u64;
            let mut found_nl = false;
            loop {
                let buf = match reader.fill_buf() {
                    Ok(buf) => buf,
                    Err(_) => return JsonlProbeOutcome::Unavailable,
                };
                if buf.is_empty() {
                    break;
                }
                if let Some(pos) = buf.iter().position(|b| *b == b'\n') {
                    let step = pos + 1;
                    reader.consume(step);
                    drained = drained.saturating_add(step as u64);
                    found_nl = true;
                    break;
                }
                let step = buf.len();
                reader.consume(step);
                drained = drained.saturating_add(step as u64);
            }
            offset = offset.saturating_add(drained);
            if !found_nl {
                break;
            }
            lines_scanned += 1;
            continue;
        }

        offset = offset.saturating_add(read as u64);
        lines_scanned += 1;

        let Ok(value) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if entry_matches_dispatch(&value, baseline, matcher) {
            return JsonlProbeOutcome::Matched {
                matched_end_offset: offset,
            };
        }
    }

    if scan_cap_offset.is_some_and(|cap| current_len >= cap) {
        JsonlProbeOutcome::Sealed(ProbeSealReason::LaterDispatchOverlap)
    } else if window_end > max_scan_end
        || (lines_scanned >= SESSION_JSONL_MAX_LINES && offset < window_end)
    {
        JsonlProbeOutcome::Sealed(ProbeSealReason::ScanBudgetExceeded)
    } else {
        JsonlProbeOutcome::NoMatchYet
    }
}

fn entry_matches_dispatch(
    value: &Value,
    baseline: &SessionJsonlBaseline,
    matcher: SessionJsonlMatcher<'_>,
) -> bool {
    let candidates = extract_user_message_texts(value);
    if candidates.is_empty() {
        return false;
    }
    for candidate in &candidates {
        if sha256_hex(candidate.as_bytes()) == baseline.prompt_sha256 {
            return true;
        }
        if baseline.injected_task_identity
            && let Some(expected_marker) = matcher.expected_marker
            && candidate.lines().any(|line| line.trim() == expected_marker)
        {
            return true;
        }
    }
    false
}

fn has_synthetic_or_meta_flag(obj: &Value) -> bool {
    obj.get("isMeta").and_then(Value::as_bool) == Some(true)
        || obj.get("is_meta").and_then(Value::as_bool) == Some(true)
        || obj.get("visibility").and_then(Value::as_str) == Some("llm_only")
        || obj.get("synthetic_reason").is_some_and(|v| !v.is_null())
}

fn is_synthetic_or_meta_entry(value: &Value) -> bool {
    has_synthetic_or_meta_flag(value)
        || value.get("message").is_some_and(has_synthetic_or_meta_flag)
        || value.get("payload").is_some_and(has_synthetic_or_meta_flag)
}

fn collect_text_candidates(content: &Value, out: &mut Vec<String>) {
    let mut raw_texts = Vec::new();
    match content {
        Value::String(text) => raw_texts.push(text.clone()),
        Value::Array(blocks) => {
            let mut joined_parts = Vec::new();
            for block in blocks {
                let kind = block.get("type").and_then(Value::as_str);
                if matches!(kind, Some("text" | "input_text"))
                    && let Some(text) = block.get("text").and_then(Value::as_str)
                {
                    raw_texts.push(text.to_owned());
                    joined_parts.push(text);
                }
            }
            if joined_parts.len() > 1 {
                raw_texts.push(joined_parts.join("\n"));
            }
        }
        _ => {}
    }
    for raw in raw_texts {
        let norm = normalize_prompt_text(&raw);
        if !norm.is_empty() {
            if let Some(after) = norm.find("<user_query>") {
                let inner_slice = &norm[after + "<user_query>".len()..];
                if let Some(end) = inner_slice.find("</user_query>") {
                    let inner = normalize_prompt_text(&inner_slice[..end]);
                    if !inner.is_empty() {
                        out.push(inner);
                    }
                }
            }
            out.push(norm);
        }
    }
}

pub(crate) fn extract_user_message_texts(value: &Value) -> Vec<String> {
    if !value.is_object() || is_synthetic_or_meta_entry(value) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let top_type = value.get("type").and_then(Value::as_str);

    // 1. Codex rollout: {"type":"response_item","payload":{"type":"message","role":"user","content":...}}
    if top_type == Some("response_item")
        && let Some(payload) = value.get("payload")
        && payload.get("type").and_then(Value::as_str) == Some("message")
        && payload.get("role").and_then(Value::as_str) == Some("user")
    {
        if let Some(content) = payload.get("content") {
            collect_text_candidates(content, &mut out);
        }
        return out;
    }

    // 2. Codex event: {"type":"event_msg","payload":{"type":"user_message","message":"..."}}
    if top_type == Some("event_msg")
        && let Some(payload) = value.get("payload")
        && payload.get("type").and_then(Value::as_str) == Some("user_message")
    {
        if let Some(msg) = payload.get("message") {
            collect_text_candidates(msg, &mut out);
        }
        return out;
    }

    // 3. Claude Code / Pi / Omp / Droid / Cursor user messages.
    if matches!(
        top_type,
        Some(
            "assistant"
                | "system"
                | "tool_use"
                | "tool_result"
                | "compaction"
                | "heartbeat"
                | "summary"
                | "session_meta"
                | "turn_context"
                | "progress"
                | "queue-operation"
                | "file-history-snapshot"
                | "reasoning"
        )
    ) {
        return out;
    }
    let message = value.get("message");
    let message_role = message.and_then(|m| m.get("role")).and_then(Value::as_str);
    let top_role = value.get("role").and_then(Value::as_str);
    let is_user = message_role == Some("user")
        || (message_role.is_none()
            && (top_role == Some("user") || (top_role.is_none() && top_type == Some("user"))));

    if is_user
        && let Some(content) = message
            .and_then(|m| m.get("content"))
            .or_else(|| value.get("content"))
    {
        collect_text_candidates(content, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs::{self, OpenOptions};
    use std::io::Write;

    fn temp_session_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "herdr-mcp-1009b-unit-{tag}-{}-{}",
            std::process::id(),
            crate::prompt::NEXT_DISPATCH_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn i1009b_t1_allowed_roots_symlink_and_path_validation() {
        let base = temp_session_dir("t1");
        let pi_root = base.join(".pi/agent/sessions");
        let omp_root = base.join(".omp");
        let outside = base.join("outside");
        fs::create_dir_all(&pi_root).unwrap();
        fs::create_dir_all(omp_root.join("sessions")).unwrap();
        fs::create_dir_all(omp_root.join("other")).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let valid = pi_root.join("sess.jsonl");
        fs::write(&valid, "{\"role\":\"user\",\"content\":\"hi\"}\n").unwrap();
        let omp_valid = omp_root.join("sessions/omp.jsonl");
        fs::write(&omp_valid, "{}\n").unwrap();
        let omp_invalid = omp_root.join("other/omp.jsonl");
        fs::write(&omp_invalid, "{}\n").unwrap();
        let outside_file = outside.join("out.jsonl");
        fs::write(&outside_file, "{}\n").unwrap();
        let wrong_ext = pi_root.join("sess.txt");
        fs::write(&wrong_ext, "{}\n").unwrap();

        let roots = vec![
            AllowedSessionRoot {
                path: pi_root.clone(),
                require_sessions_component: false,
            },
            AllowedSessionRoot {
                path: omp_root.clone(),
                require_sessions_component: true,
            },
        ];

        assert!(
            capture_session_jsonl_baseline_with_roots(
                valid.to_str().unwrap(),
                "hello",
                false,
                1000,
                Some(1),
                &roots,
            )
            .is_some()
        );
        assert!(
            capture_session_jsonl_baseline_with_roots(
                omp_valid.to_str().unwrap(),
                "hello",
                false,
                1000,
                Some(1),
                &roots,
            )
            .is_some()
        );
        assert!(
            capture_session_jsonl_baseline_with_roots(
                omp_invalid.to_str().unwrap(),
                "hello",
                false,
                1000,
                Some(1),
                &roots,
            )
            .is_none()
        );
        assert!(
            capture_session_jsonl_baseline_with_roots(
                outside_file.to_str().unwrap(),
                "hello",
                false,
                1000,
                Some(1),
                &roots,
            )
            .is_none()
        );
        assert!(
            capture_session_jsonl_baseline_with_roots(
                wrong_ext.to_str().unwrap(),
                "hello",
                false,
                1000,
                Some(1),
                &roots,
            )
            .is_none()
        );
        let traversal = pi_root.join("../outside/out.jsonl");
        assert!(
            capture_session_jsonl_baseline_with_roots(
                traversal.to_str().unwrap(),
                "hello",
                false,
                1000,
                Some(1),
                &roots,
            )
            .is_none()
        );

        #[cfg(unix)]
        {
            let link_leaf = pi_root.join("link.jsonl");
            std::os::unix::fs::symlink(&outside_file, &link_leaf).unwrap();
            assert!(
                capture_session_jsonl_baseline_with_roots(
                    link_leaf.to_str().unwrap(),
                    "hello",
                    false,
                    1000,
                    Some(1),
                    &roots,
                )
                .is_none()
            );

            let link_dir = pi_root.join("sublink");
            std::os::unix::fs::symlink(&outside, &link_dir).unwrap();
            let under_link_dir = link_dir.join("out.jsonl");
            assert!(
                capture_session_jsonl_baseline_with_roots(
                    under_link_dir.to_str().unwrap(),
                    "hello",
                    false,
                    1000,
                    Some(1),
                    &roots,
                )
                .is_none()
            );

            let ext_alias = base.join("alias_pi");
            std::os::unix::fs::symlink(&pi_root, &ext_alias).unwrap();
            let aliased = ext_alias.join("sess.jsonl");
            assert!(
                capture_session_jsonl_baseline_with_roots(
                    aliased.to_str().unwrap(),
                    "hello",
                    false,
                    1000,
                    Some(1),
                    &roots,
                )
                .is_none()
            );
        }

        // Pure cross-platform prefix stripping check (Windows \\?\ and case).
        #[cfg(windows)]
        {
            let p = Path::new(r"\\?\C:\Users\Alice\.pi\agent\sessions\s.jsonl");
            let r = Path::new(r"c:\users\alice\.pi\agent\sessions");
            assert_eq!(strip_root_prefix(p, r), Some(PathBuf::from("s.jsonl")));
        }

        {
            let _guard = set_test_allowed_session_roots(roots.clone());
            assert_eq!(allowed_session_roots(), roots);
            assert!(
                capture_session_jsonl_baseline(
                    valid.to_str().unwrap(),
                    "hello",
                    false,
                    1000,
                    Some(1)
                )
                .is_some()
            );
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn i1009b_t2_anchors_truncation_rotation_and_missing_anchor_fail_closed() {
        let base = temp_session_dir("t2");
        let root = base.join("sessions");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("sess.jsonl");
        let prefill = "{\"role\":\"user\",\"content\":\"prior turn\"}\n".repeat(12);
        fs::write(&path, &prefill).unwrap();

        let roots = vec![AllowedSessionRoot {
            path: root.clone(),
            require_sessions_component: false,
        }];
        let baseline = capture_session_jsonl_baseline_with_roots(
            path.to_str().unwrap(),
            "my exact prompt",
            false,
            1_000,
            Some(1),
            &roots,
        )
        .expect("baseline captured");
        assert!(baseline.baseline_offset > 0);
        assert!(baseline.prefix_sha256.is_some());
        assert!(baseline.tail_anchor_sha256.is_some());

        // P2-2: missing anchor when baseline_offset > 0 must fail closed.
        let mut missing_prefix = baseline.clone();
        missing_prefix.prefix_sha256 = None;
        assert_eq!(
            probe_session_jsonl_with_roots(
                &missing_prefix,
                None,
                SessionJsonlMatcher {
                    expected_marker: None
                },
                &roots,
            ),
            JsonlProbeOutcome::Sealed(ProbeSealReason::ContentAnchorMismatch)
        );
        let mut missing_tail = baseline.clone();
        missing_tail.tail_anchor_sha256 = None;
        assert_eq!(
            probe_session_jsonl_with_roots(
                &missing_tail,
                None,
                SessionJsonlMatcher {
                    expected_marker: None
                },
                &roots,
            ),
            JsonlProbeOutcome::Sealed(ProbeSealReason::ContentAnchorMismatch)
        );

        // Normal append matches.
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(f, "{{\"role\":\"user\",\"content\":\"my exact prompt\"}}").unwrap();
        }
        assert!(matches!(
            probe_session_jsonl_with_roots(
                &baseline,
                None,
                SessionJsonlMatcher {
                    expected_marker: None
                },
                &roots,
            ),
            JsonlProbeOutcome::Matched { .. }
        ));

        // Truncate shorter -> Sealed(Truncated).
        fs::write(&path, "{\"role\":\"user\",\"content\":\"short\"}\n").unwrap();
        assert_eq!(
            probe_session_jsonl_with_roots(
                &baseline,
                None,
                SessionJsonlMatcher {
                    expected_marker: None
                },
                &roots,
            ),
            JsonlProbeOutcome::Sealed(ProbeSealReason::Truncated)
        );

        // Same-inode truncate + refill past baseline_offset -> Sealed(ContentAnchorMismatch).
        let refill = format!(
            "{}{{\"role\":\"user\",\"content\":\"my exact prompt\"}}\n",
            "{\"role\":\"user\",\"content\":\"rewritten\"}\n".repeat(16)
        );
        {
            let mut f = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            f.write_all(refill.as_bytes()).unwrap();
        }
        assert_eq!(
            probe_session_jsonl_with_roots(
                &baseline,
                None,
                SessionJsonlMatcher {
                    expected_marker: None
                },
                &roots,
            ),
            JsonlProbeOutcome::Sealed(ProbeSealReason::ContentAnchorMismatch)
        );

        // created_ns mismatch -> Sealed(IdentityChanged).
        let mut wrong_created = baseline.clone();
        wrong_created.created_ns = Some(wrong_created.created_ns.unwrap_or(1) ^ 0xff);
        assert_eq!(
            probe_session_jsonl_with_roots(
                &wrong_created,
                None,
                SessionJsonlMatcher {
                    expected_marker: None
                },
                &roots,
            ),
            JsonlProbeOutcome::Sealed(ProbeSealReason::IdentityChanged)
        );

        // Replace file with new inode -> Sealed(IdentityChanged).
        let replacement = root.join("replacement.jsonl");
        fs::write(&replacement, &prefill).unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert_eq!(
            probe_session_jsonl_with_roots(
                &baseline,
                None,
                SessionJsonlMatcher {
                    expected_marker: None
                },
                &roots,
            ),
            JsonlProbeOutcome::Sealed(ProbeSealReason::IdentityChanged)
        );

        // Delete file -> Sealed(FileMissing).
        fs::remove_file(&path).unwrap();
        assert_eq!(
            probe_session_jsonl_with_roots(
                &baseline,
                None,
                SessionJsonlMatcher {
                    expected_marker: None
                },
                &roots,
            ),
            JsonlProbeOutcome::Sealed(ProbeSealReason::FileMissing)
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn i1009b_t3_structured_user_entries_and_content_correlation() {
        let base = temp_session_dir("t3");
        let root = base.join("sessions");
        fs::create_dir_all(&root).unwrap();
        let roots = vec![AllowedSessionRoot {
            path: root.clone(),
            require_sessions_component: false,
        }];

        // Unit extraction checks (P2-1: Cursor message.content + three-layer meta filtering).
        let codex_rollout = json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "<environment_context>ok</environment_context>"},
                    {"type": "input_text", "text": "actual prompt"}
                ]
            }
        });
        assert!(extract_user_message_texts(&codex_rollout).contains(&"actual prompt".to_owned()));

        let codex_event = json!({
            "type": "event_msg",
            "payload": {"type": "user_message", "message": "event prompt"}
        });
        assert!(extract_user_message_texts(&codex_event).contains(&"event prompt".to_owned()));

        let cursor_msg = json!({
            "role": "user",
            "message": {"content": [{"type": "text", "text": "<user_query>cursor task</user_query>"}]}
        });
        assert!(extract_user_message_texts(&cursor_msg).contains(&"cursor task".to_owned()));

        for rejected in [
            json!({"role": "assistant", "content": "actual prompt"}),
            json!({"role": "system", "content": "actual prompt"}),
            json!({"role": "developer", "content": "actual prompt"}),
            json!({"type": "compaction", "summary": "actual prompt"}),
            json!({"role": "user", "isMeta": true, "content": "actual prompt"}),
            json!({"role": "user", "message": {"is_meta": true, "content": "actual prompt"}}),
            json!({"type": "response_item", "payload": {"type": "message", "role": "user", "visibility": "llm_only", "content": "actual prompt"}}),
            json!({"type": "user", "payload": {"synthetic_reason": "auto", "content": "actual prompt"}}),
            json!({"role": "user", "content": [{"type": "tool_result", "text": "actual prompt"}]}),
        ] {
            assert!(
                extract_user_message_texts(&rejected).is_empty(),
                "must reject {rejected}"
            );
        }

        // Probe correlation: uninjected rejects forged marker & non-JSON & assistant; accepts exact SHA-256.
        let path_uninj = root.join("uninj.jsonl");
        fs::write(&path_uninj, "").unwrap();
        let baseline_uninj = capture_session_jsonl_baseline_with_roots(
            path_uninj.to_str().unwrap(),
            "do exact work",
            false,
            1_000,
            Some(1),
            &roots,
        )
        .unwrap();
        let marker = "[herdr-task task_id=t1 dispatch_id=t1 turn_id=turn:1]";
        {
            let mut f = OpenOptions::new().append(true).open(&path_uninj).unwrap();
            writeln!(f, "not json at all").unwrap();
            writeln!(f, "{{\"type\":\"heartbeat\"}}").unwrap();
            writeln!(
                f,
                "{{\"role\":\"assistant\",\"content\":\"do exact work\"}}"
            )
            .unwrap();
            writeln!(f, "{{\"role\":\"user\",\"content\":\"{marker}\"}}").unwrap();
        }
        assert_eq!(
            probe_session_jsonl_with_roots(
                &baseline_uninj,
                None,
                SessionJsonlMatcher {
                    expected_marker: None
                },
                &roots,
            ),
            JsonlProbeOutcome::NoMatchYet
        );
        {
            let mut f = OpenOptions::new().append(true).open(&path_uninj).unwrap();
            writeln!(f, "{{\"role\":\"user\",\"content\":\"  do exact work  \"}}").unwrap();
        }
        assert!(matches!(
            probe_session_jsonl_with_roots(
                &baseline_uninj,
                None,
                SessionJsonlMatcher {
                    expected_marker: None
                },
                &roots,
            ),
            JsonlProbeOutcome::Matched { .. }
        ));

        // Probe correlation: injected accepts standalone marker line, rejects inline-quoted marker.
        let path_inj = root.join("inj.jsonl");
        fs::write(&path_inj, "").unwrap();
        let baseline_inj = capture_session_jsonl_baseline_with_roots(
            path_inj.to_str().unwrap(),
            &format!("work\n{marker}\nReport completion"),
            true,
            1_000,
            Some(2),
            &roots,
        )
        .unwrap();
        {
            let mut f = OpenOptions::new().append(true).open(&path_inj).unwrap();
            writeln!(
                f,
                "{{\"role\":\"user\",\"content\":\"please inspect {marker} now\"}}"
            )
            .unwrap();
        }
        assert_eq!(
            probe_session_jsonl_with_roots(
                &baseline_inj,
                None,
                SessionJsonlMatcher {
                    expected_marker: Some(marker)
                },
                &roots,
            ),
            JsonlProbeOutcome::NoMatchYet
        );
        {
            let mut f = OpenOptions::new().append(true).open(&path_inj).unwrap();
            writeln!(
                f,
                "{{\"role\":\"user\",\"content\":\"other wrapper\\n{marker}\\ntrailer\"}}"
            )
            .unwrap();
        }
        assert!(matches!(
            probe_session_jsonl_with_roots(
                &baseline_inj,
                None,
                SessionJsonlMatcher {
                    expected_marker: Some(marker)
                },
                &roots,
            ),
            JsonlProbeOutcome::Matched { .. }
        ));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn i1009b_t4_bounded_scan_oversized_line_incomplete_tail_and_2mib_cap() {
        let base = temp_session_dir("t4");
        let root = base.join("sessions");
        fs::create_dir_all(&root).unwrap();
        let roots = vec![AllowedSessionRoot {
            path: root.clone(),
            require_sessions_component: false,
        }];

        let path = root.join("bounded.jsonl");
        fs::write(&path, "").unwrap();
        let baseline = capture_session_jsonl_baseline_with_roots(
            path.to_str().unwrap(),
            "target prompt",
            false,
            1_000,
            Some(1),
            &roots,
        )
        .unwrap();

        // Incomplete trailing line without '\n' must NOT match yet.
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"{\"role\":\"user\",\"content\":\"target prompt\"}")
                .unwrap();
        }
        assert_eq!(
            probe_session_jsonl_with_roots(
                &baseline,
                None,
                SessionJsonlMatcher {
                    expected_marker: None
                },
                &roots,
            ),
            JsonlProbeOutcome::NoMatchYet
        );

        // Completing the newline allows match.
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"\n").unwrap();
        }
        assert!(matches!(
            probe_session_jsonl_with_roots(
                &baseline,
                None,
                SessionJsonlMatcher {
                    expected_marker: None
                },
                &roots,
            ),
            JsonlProbeOutcome::Matched { .. }
        ));

        // Oversized line (> 512 KiB) is drained safely without blocking subsequent valid line.
        let path_big = root.join("bigline.jsonl");
        fs::write(&path_big, "").unwrap();
        let baseline_big = capture_session_jsonl_baseline_with_roots(
            path_big.to_str().unwrap(),
            "after huge line",
            false,
            1_000,
            Some(2),
            &roots,
        )
        .unwrap();
        {
            let mut f = OpenOptions::new().append(true).open(&path_big).unwrap();
            let huge = "x".repeat(SESSION_JSONL_MAX_LINE_BYTES + 1024);
            writeln!(f, "{{\"role\":\"user\",\"content\":\"{huge}\"}}").unwrap();
            writeln!(f, "{{\"role\":\"user\",\"content\":\"after huge line\"}}").unwrap();
        }
        assert!(matches!(
            probe_session_jsonl_with_roots(
                &baseline_big,
                None,
                SessionJsonlMatcher {
                    expected_marker: None
                },
                &roots,
            ),
            JsonlProbeOutcome::Matched { .. }
        ));

        // > 2 MiB unrelated growth returns Sealed(ScanBudgetExceeded).
        let path_cap = root.join("cap.jsonl");
        fs::write(&path_cap, "").unwrap();
        let baseline_cap = capture_session_jsonl_baseline_with_roots(
            path_cap.to_str().unwrap(),
            "never reached",
            false,
            1_000,
            Some(3),
            &roots,
        )
        .unwrap();
        {
            let mut f = OpenOptions::new().append(true).open(&path_cap).unwrap();
            let line = "{\"type\":\"progress\"}\n";
            let count = (SESSION_JSONL_MAX_SCAN_BYTES as usize / line.len()) + 50;
            for _ in 0..count {
                f.write_all(line.as_bytes()).unwrap();
            }
        }
        assert_eq!(
            probe_session_jsonl_with_roots(
                &baseline_cap,
                None,
                SessionJsonlMatcher {
                    expected_marker: None
                },
                &roots,
            ),
            JsonlProbeOutcome::Sealed(ProbeSealReason::ScanBudgetExceeded)
        );

        let _ = fs::remove_dir_all(&base);
    }
}
