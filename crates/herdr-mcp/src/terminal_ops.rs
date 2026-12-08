use crate::fs_security::{denied_home_credential_path, denied_secret_path};
use crate::runtime_adapter::validate_core_spawn_cwd;
use crate::state_store::{OperationLedgerInput, StateStore};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) const TERMINAL_PUT_MAX_BYTES: usize = crate::core_terminal::CORE_TERMINAL_PUT_MAX_BYTES;

#[derive(Debug, Clone)]
pub(crate) struct PutError {
    pub(crate) code: &'static str,
    pub(crate) message: String,
    pub(crate) delivery_state: &'static str,
}

impl PutError {
    pub(crate) fn not_delivered(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            delivery_state: "not_delivered",
        }
    }

    pub(crate) fn unknown(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            delivery_state: "unknown",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PutPayload {
    pub(crate) name: String,
    pub(crate) bytes: Vec<u8>,
    pub(crate) sha256: String,
    pub(crate) source_root: Option<PathBuf>,
}

pub(crate) fn validate_put_file_name(name: &str) -> Result<(), PutError> {
    if name.is_empty()
        || name.len() > 255
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.chars().any(char::is_control)
    {
        return Err(PutError::not_delivered(
            "invalid_params",
            "put file name must be a non-empty basename without path separators or control characters",
        ));
    }
    Ok(())
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn sanitize_op_token(raw: &str, max_len: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(max_len)
        .collect();
    if cleaned.is_empty() {
        "op".to_owned()
    } else {
        cleaned
    }
}

fn map_io_put_error(op: &str, err: &std::io::Error) -> PutError {
    if err.kind() == ErrorKind::PermissionDenied {
        return PutError::not_delivered("permission_denied", format!("{op}: {err}"));
    }
    if err.kind() == ErrorKind::AlreadyExists {
        return PutError::not_delivered("path_exists", format!("{op}: {err}"));
    }
    #[cfg(unix)]
    if err.raw_os_error() == Some(libc::ELOOP) {
        return PutError::not_delivered(
            "symlink_not_allowed",
            format!("{op}: symlink is not allowed"),
        );
    }
    PutError::not_delivered("put_failed", format!("{op}: {err}"))
}

fn validate_allowed_root_err(refusal: Value) -> PutError {
    let code = match refusal.get("code").and_then(Value::as_str) {
        Some("protected_path") => "protected_path",
        Some("path_outside_allowed_roots") => "path_outside_allowed_roots",
        Some("root_not_whitelisted") => "root_not_whitelisted",
        _ => "invalid_params",
    };
    let message = refusal
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("path is not inside an authorized root");
    PutError::not_delivered(code, message)
}

pub(crate) fn extract_and_validate_put_payload(
    object: &Map<String, Value>,
) -> Result<PutPayload, PutError> {
    let source_path = match object.get("source_path") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.as_str()),
        Some(_) => {
            return Err(PutError::not_delivered(
                "invalid_params",
                "source_path must be a non-empty string",
            ));
        }
    };
    let content_base64 = match object.get("content_base64") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => {
            return Err(PutError::not_delivered(
                "invalid_params",
                "content_base64 must be a string",
            ));
        }
    };
    let explicit_name = match object.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            validate_put_file_name(s)?;
            Some(s.clone())
        }
        Some(_) => {
            return Err(PutError::not_delivered(
                "invalid_params",
                "name must be a valid file basename string",
            ));
        }
    };

    match (source_path, content_base64) {
        (Some(_), Some(_)) => Err(PutError::not_delivered(
            "invalid_params",
            "source_path and content_base64 are mutually exclusive",
        )),
        (None, None) => Err(PutError::not_delivered(
            "invalid_params",
            "terminal.put requires either source_path or content_base64",
        )),
        (None, Some(b64)) => {
            use base64::Engine as _;
            let name = explicit_name.ok_or_else(|| {
                PutError::not_delivered("invalid_params", "name is required with content_base64")
            })?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|err| {
                    PutError::not_delivered(
                        "invalid_params",
                        format!("invalid content_base64: {err}"),
                    )
                })?;
            if bytes.len() > TERMINAL_PUT_MAX_BYTES {
                return Err(PutError::not_delivered(
                    "file_too_large",
                    format!(
                        "file size {} bytes exceeds terminal.put limit of {TERMINAL_PUT_MAX_BYTES} bytes",
                        bytes.len()
                    ),
                ));
            }
            let sha256 = sha256_hex(&bytes);
            Ok(PutPayload {
                name,
                bytes,
                sha256,
                source_root: None,
            })
        }
        (Some(raw_src), None) => {
            if raw_src.len() > 4096
                || raw_src.contains('\0')
                || raw_src.chars().any(char::is_control)
            {
                return Err(PutError::not_delivered(
                    "invalid_params",
                    "source_path must be a valid bounded path without control characters",
                ));
            }
            let src_path = Path::new(raw_src);
            if !src_path.is_absolute() {
                return Err(PutError::not_delivered(
                    "invalid_params",
                    "source_path must be an absolute path",
                ));
            }
            let meta = fs::symlink_metadata(src_path).map_err(|err| {
                if err.kind() == ErrorKind::NotFound {
                    PutError::not_delivered(
                        "path_not_found",
                        format!("source_path not found: {err}"),
                    )
                } else {
                    map_io_put_error("stat source_path", &err)
                }
            })?;
            if meta.file_type().is_symlink() {
                return Err(PutError::not_delivered(
                    "symlink_not_allowed",
                    "source_path must not be a symbolic link",
                ));
            }
            if !meta.file_type().is_file() {
                return Err(PutError::not_delivered(
                    "path_not_file",
                    "source_path must be a regular file",
                ));
            }
            let Some(parent) = src_path.parent() else {
                return Err(PutError::not_delivered(
                    "invalid_params",
                    "source_path must have a parent directory",
                ));
            };
            let parent_meta = fs::symlink_metadata(parent)
                .map_err(|err| map_io_put_error("stat source_path parent", &err))?;
            if parent_meta.file_type().is_symlink() {
                return Err(PutError::not_delivered(
                    "symlink_not_allowed",
                    "source_path parent directory must not be a symbolic link",
                ));
            }
            let canonical_parent = validate_core_spawn_cwd(&parent.to_string_lossy())
                .map_err(validate_allowed_root_err)?;
            let orig_name = src_path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| {
                    PutError::not_delivered(
                        "invalid_params",
                        "source_path must have a valid UTF-8 file name",
                    )
                })?;
            let canonical_file = canonical_parent.join(orig_name);
            if denied_secret_path(src_path)
                || denied_home_credential_path(src_path)
                || denied_secret_path(&canonical_file)
                || denied_home_credential_path(&canonical_file)
            {
                return Err(PutError::not_delivered(
                    "protected_path",
                    "source_path is a protected credential or secret path",
                ));
            }

            let name = match explicit_name {
                Some(n) => n,
                None => {
                    validate_put_file_name(orig_name)?;
                    orig_name.to_owned()
                }
            };

            let mut options = OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            let file = options
                .open(src_path)
                .map_err(|err| map_io_put_error("open source_path", &err))?;
            let opened_meta = file
                .metadata()
                .map_err(|err| map_io_put_error("stat opened source_path", &err))?;
            if !opened_meta.is_file() {
                return Err(PutError::not_delivered(
                    "path_not_file",
                    "source_path must be a regular file",
                ));
            }
            if opened_meta.len() > TERMINAL_PUT_MAX_BYTES as u64 {
                return Err(PutError::not_delivered(
                    "file_too_large",
                    format!(
                        "file size {} bytes exceeds terminal.put limit of {TERMINAL_PUT_MAX_BYTES} bytes",
                        opened_meta.len()
                    ),
                ));
            }
            let mut bytes = Vec::with_capacity(
                usize::try_from(opened_meta.len())
                    .unwrap_or(0)
                    .min(TERMINAL_PUT_MAX_BYTES),
            );
            let cap = u64::try_from(TERMINAL_PUT_MAX_BYTES + 1).unwrap_or(u64::MAX);
            file.take(cap)
                .read_to_end(&mut bytes)
                .map_err(|err| map_io_put_error("read source_path", &err))?;
            if bytes.len() > TERMINAL_PUT_MAX_BYTES {
                return Err(PutError::not_delivered(
                    "file_too_large",
                    format!(
                        "file size exceeds terminal.put limit of {TERMINAL_PUT_MAX_BYTES} bytes"
                    ),
                ));
            }
            let sha256 = sha256_hex(&bytes);
            Ok(PutPayload {
                name,
                bytes,
                sha256,
                source_root: Some(canonical_parent),
            })
        }
    }
}

#[cfg(unix)]
fn verify_owned_non_symlink_dir(
    dir: &Path,
    expected_canonical_parent: &Path,
    expected_name: &str,
) -> Result<PathBuf, PutError> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(dir).map_err(|err| map_io_put_error("stat inbox dir", &err))?;
    if meta.file_type().is_symlink() {
        return Err(PutError::not_delivered(
            "symlink_not_allowed",
            format!("inbox directory '{}' must not be a symlink", dir.display()),
        ));
    }
    if !meta.file_type().is_dir() {
        return Err(PutError::not_delivered(
            "put_failed",
            format!("inbox path '{}' is not a directory", dir.display()),
        ));
    }
    let euid = rustix::process::geteuid().as_raw();
    if meta.uid() != euid {
        return Err(PutError::not_delivered(
            "permission_denied",
            format!(
                "inbox directory '{}' is not owned by current user",
                dir.display()
            ),
        ));
    }
    let canonical =
        fs::canonicalize(dir).map_err(|err| map_io_put_error("canonicalize inbox", &err))?;
    if canonical != expected_canonical_parent.join(expected_name) {
        return Err(PutError::not_delivered(
            "path_escape_refused",
            "inbox directory resolved outside expected terminal root",
        ));
    }
    Ok(canonical)
}

#[cfg(unix)]
fn ensure_private_dir(parent_canonical: &Path, name: &str) -> Result<PathBuf, PutError> {
    use std::os::unix::fs::DirBuilderExt;
    let dir = parent_canonical.join(name);
    match fs::symlink_metadata(&dir) {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            if let Err(create_err) = builder.create(&dir)
                && create_err.kind() != ErrorKind::AlreadyExists
            {
                return Err(map_io_put_error("create inbox dir", &create_err));
            }
        }
        Err(err) => return Err(map_io_put_error("stat inbox dir", &err)),
    }
    verify_owned_non_symlink_dir(&dir, parent_canonical, name)
}

pub(crate) fn publish_put_to_receipt_inbox(
    receipt_cwd: &str,
    receipt_op_id: &str,
    payload: &PutPayload,
) -> Result<PathBuf, PutError> {
    #[cfg(not(unix))]
    {
        let _ = (receipt_cwd, receipt_op_id, payload);
        Err(PutError::not_delivered(
            "put_unsupported_platform",
            "terminal.put staging is only supported on Unix platforms",
        ))
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        let cwd_path = Path::new(receipt_cwd);
        if receipt_cwd.trim().is_empty() || !cwd_path.is_absolute() {
            return Err(PutError::not_delivered(
                "invalid_params",
                "terminal creation receipt cwd must be an absolute path",
            ));
        }
        let cwd_meta = fs::symlink_metadata(cwd_path)
            .map_err(|err| map_io_put_error("stat receipt cwd", &err))?;
        if cwd_meta.file_type().is_symlink() {
            return Err(PutError::not_delivered(
                "symlink_not_allowed",
                "terminal receipt cwd must not be a symbolic link",
            ));
        }
        if !cwd_meta.file_type().is_dir() {
            return Err(PutError::not_delivered(
                "invalid_params",
                "terminal receipt cwd is not a directory",
            ));
        }
        let canonical_cwd =
            validate_core_spawn_cwd(receipt_cwd).map_err(validate_allowed_root_err)?;

        let inbox_root = ensure_private_dir(&canonical_cwd, ".herdr-mcp-inbox")?;
        let op_dir_name = sanitize_op_token(receipt_op_id, 96);
        let op_inbox = ensure_private_dir(&inbox_root, &op_dir_name)?;

        let final_path = op_inbox.join(&payload.name);
        match fs::symlink_metadata(&final_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(PutError::not_delivered(
                        "symlink_not_allowed",
                        "destination path in terminal inbox is a symbolic link",
                    ));
                }
                return Err(PutError::not_delivered(
                    "path_exists",
                    format!(
                        "destination '{}' already exists in terminal inbox; refusing overwrite",
                        payload.name
                    ),
                ));
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(map_io_put_error("stat destination", &err)),
        }

        let mut rand_bytes = [0u8; 8];
        getrandom::fill(&mut rand_bytes).map_err(|_| {
            PutError::not_delivered("put_failed", "cannot generate temp file nonce")
        })?;
        let nonce: String = rand_bytes.iter().map(|b| format!("{b:02x}")).collect();
        let tmp_path = op_inbox.join(format!(".tmp-put-{nonce}"));

        let mut tmp_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp_path)
            .map_err(|err| map_io_put_error("create temp file", &err))?;

        let write_result = tmp_file
            .write_all(&payload.bytes)
            .and_then(|()| tmp_file.sync_all());
        drop(tmp_file);
        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(map_io_put_error("write temp file", &err));
        }

        let link_res = fs::hard_link(&tmp_path, &final_path);
        let _ = fs::remove_file(&tmp_path);
        if let Err(err) = link_res {
            return Err(map_io_put_error("publish file to terminal inbox", &err));
        }

        let post_meta = fs::symlink_metadata(&final_path).map_err(|err| {
            PutError::unknown(
                "put_receipt_mismatch",
                format!("post-publish stat failed: {err}"),
            )
        })?;
        if post_meta.file_type().is_symlink()
            || !post_meta.file_type().is_file()
            || post_meta.len() != payload.bytes.len() as u64
        {
            return Err(PutError::unknown(
                "put_receipt_mismatch",
                "published file verification failed after link",
            ));
        }
        Ok(final_path)
    }
}

pub(crate) const TERMINAL_MANAGED_SHELL_KIND: &str = "terminal_managed_shell_v1";
const EXEC_DEFAULT_CONFIRM_TIMEOUT_MS: u64 = 1500;
const EXEC_MAX_CONFIRM_TIMEOUT_MS: u64 = 5000;
const EXEC_MAX_ARGV_ITEMS: usize = 64;
const EXEC_MAX_ARG_BYTES: usize = 16 * 1024;
const EXEC_MAX_TOTAL_ARGV_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone)]
pub(crate) struct ManagedShellSpec {
    pub(crate) shell_token: String,
    pub(crate) ctrl_dir: PathBuf,
    pub(crate) cwd: PathBuf,
    pub(crate) argv: Vec<String>,
}

impl ManagedShellSpec {
    pub(crate) fn cleanup(&self) {
        let _ = fs::remove_dir_all(&self.ctrl_dir);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ManagedShellRecord {
    pub(crate) schema_version: u32,
    pub(crate) receipt_op_id: String,
    pub(crate) shell_token: String,
    pub(crate) ctrl_dir: String,
    pub(crate) cwd: String,
}

#[derive(Debug, Clone)]
pub(crate) struct VerifiedManagedShell {
    pub(crate) record: ManagedShellRecord,
    pub(crate) ctrl_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub(crate) struct StagedExecJob {
    pub(crate) exec_token: String,
    pub(crate) script_path: PathBuf,
    pub(crate) started_path: PathBuf,
    pub(crate) stdout_path: PathBuf,
    pub(crate) stderr_path: PathBuf,
    pub(crate) exit_path: PathBuf,
    pub(crate) launch_line: String,
}

impl StagedExecJob {
    pub(crate) fn cleanup_before_send(&self) {
        let _ = fs::remove_file(&self.script_path);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExecConfirmation {
    Confirmed {
        exec_state: &'static str,
        exit_code: Option<i32>,
    },
    AcceptedOnly,
}

pub(crate) fn parse_managed_shell_flag(object: &Map<String, Value>) -> Result<bool, PutError> {
    match object.get("managed_shell") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(v)) => Ok(*v),
        Some(_) => Err(PutError::not_delivered(
            "invalid_params",
            "managed_shell must be a boolean",
        )),
    }
}

pub(crate) fn validate_exec_argv(object: &Map<String, Value>) -> Result<Vec<String>, PutError> {
    let Some(items) = object.get("argv").and_then(Value::as_array) else {
        return Err(PutError::not_delivered(
            "invalid_params",
            "herdr_mcp.terminal.exec requires a non-empty 'argv' string array",
        ));
    };
    if items.is_empty() || items.len() > EXEC_MAX_ARGV_ITEMS {
        return Err(PutError::not_delivered(
            "invalid_params",
            format!("herdr_mcp.terminal.exec 'argv' must have 1..={EXEC_MAX_ARGV_ITEMS} items"),
        ));
    }
    let mut argv = Vec::with_capacity(items.len());
    let mut total = 0usize;
    for (idx, item) in items.iter().enumerate() {
        let Some(arg) = item.as_str() else {
            return Err(PutError::not_delivered(
                "invalid_params",
                "every 'argv' entry must be a string",
            ));
        };
        if idx == 0 && arg.trim().is_empty() {
            return Err(PutError::not_delivered(
                "invalid_params",
                "'argv[0]' must be a non-empty executable",
            ));
        }
        if arg.contains('\0') {
            return Err(PutError::not_delivered(
                "invalid_params",
                "'argv' entries must not contain NUL bytes",
            ));
        }
        if arg.len() > EXEC_MAX_ARG_BYTES {
            return Err(PutError::not_delivered(
                "invalid_params",
                format!("'argv' entry exceeds {EXEC_MAX_ARG_BYTES} bytes"),
            ));
        }
        total = total.saturating_add(arg.len());
        if total > EXEC_MAX_TOTAL_ARGV_BYTES {
            return Err(PutError::not_delivered(
                "invalid_params",
                format!("total 'argv' size exceeds {EXEC_MAX_TOTAL_ARGV_BYTES} bytes"),
            ));
        }
        argv.push(arg.to_owned());
    }
    Ok(argv)
}

pub(crate) fn parse_exec_confirm_timeout(
    object: &Map<String, Value>,
) -> Result<Duration, PutError> {
    match object.get("confirm_timeout_ms") {
        None | Some(Value::Null) => Ok(Duration::from_millis(EXEC_DEFAULT_CONFIRM_TIMEOUT_MS)),
        Some(Value::Number(num)) => {
            let Some(ms) = num.as_u64() else {
                return Err(PutError::not_delivered(
                    "invalid_params",
                    "confirm_timeout_ms must be an integer between 10 and 5000",
                ));
            };
            if !(10..=EXEC_MAX_CONFIRM_TIMEOUT_MS).contains(&ms) {
                return Err(PutError::not_delivered(
                    "invalid_params",
                    "confirm_timeout_ms must be between 10 and 5000",
                ));
            }
            Ok(Duration::from_millis(ms))
        }
        Some(_) => Err(PutError::not_delivered(
            "invalid_params",
            "confirm_timeout_ms must be an integer between 10 and 5000",
        )),
    }
}

pub(crate) fn resolve_exec_cwd(
    object: &Map<String, Value>,
    fallback_cwd: Option<&str>,
) -> Result<PathBuf, PutError> {
    let raw = match object.get("cwd") {
        None | Some(Value::Null) => fallback_cwd.ok_or_else(|| {
            PutError::not_delivered("invalid_params", "terminal.exec requires an authorized cwd")
        })?,
        Some(Value::String(s)) if !s.trim().is_empty() => s.as_str(),
        Some(_) => {
            return Err(PutError::not_delivered(
                "invalid_params",
                "cwd must be a non-empty directory path",
            ));
        }
    };
    validate_core_spawn_cwd(raw).map_err(validate_allowed_root_err)
}

pub(crate) fn default_state_dir() -> Result<PathBuf, PutError> {
    if let Some(dir) = std::env::var_os("HERDR_MCP_STATE_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let paths = crate::paths::RuntimePaths::discover()
        .map_err(|err| PutError::not_delivered("state_store_unavailable", err))?;
    Ok(paths.dev_state_dir.join("candidate"))
}

fn posix_shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn random_hex(bytes_len: usize) -> Result<String, PutError> {
    let mut buf = vec![0u8; bytes_len];
    getrandom::fill(&mut buf)
        .map_err(|_| PutError::not_delivered("exec_failed", "cannot generate random token"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(unix)]
fn create_private_subdir(parent: &Path, name: &str) -> Result<PathBuf, PutError> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let path = parent.join(name);
    match fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let mut b = fs::DirBuilder::new();
            b.mode(0o700);
            b.create(&path)
                .map_err(|e| map_io_put_error("create exec dir", &e))?;
        }
        Err(err) => return Err(map_io_put_error("stat exec dir", &err)),
    }
    let meta = fs::symlink_metadata(&path).map_err(|e| map_io_put_error("stat exec dir", &e))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(PutError::not_delivered(
            "symlink_not_allowed",
            format!(
                "exec directory '{}' must be a real directory",
                path.display()
            ),
        ));
    }
    if meta.uid() != rustix::process::geteuid().as_raw() {
        return Err(PutError::not_delivered(
            "permission_denied",
            format!(
                "exec directory '{}' is not owned by current user",
                path.display()
            ),
        ));
    }
    fs::canonicalize(&path).map_err(|e| map_io_put_error("canonicalize exec dir", &e))
}

pub(crate) fn prepare_managed_shell(cwd: &Path) -> Result<ManagedShellSpec, PutError> {
    #[cfg(not(unix))]
    {
        let _ = cwd;
        Err(PutError::not_delivered(
            "exec_unsupported_platform",
            "managed shell is only supported on Unix platforms",
        ))
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        let state_dir = default_state_dir()?;
        fs::create_dir_all(&state_dir).map_err(|e| map_io_put_error("create state dir", &e))?;
        let state_canon = fs::canonicalize(&state_dir)
            .map_err(|e| map_io_put_error("canonicalize state dir", &e))?;
        let exec_root = create_private_subdir(&state_canon, "terminal-exec")?;
        let shell_id = format!("sh_{}", random_hex(12)?);
        let shell_token = random_hex(16)?;
        let ctrl_dir = create_private_subdir(&exec_root, &shell_id)?;
        let _jobs_dir = create_private_subdir(&ctrl_dir, "jobs")?;

        let shell_sh = ctrl_dir.join("shell.sh");
        let script = format!(
            "#!/bin/sh\nCTRL_DIR={}\nTOKEN={}\nSEQ=0\nCR=$(printf '\\r')\ncd {} || exit 1\nwhile true; do\n  SEQ=$((SEQ + 1))\n  printf 'ready:%s:%s:%s\\n' \"$TOKEN\" \"$SEQ\" \"$$\" > \"$CTRL_DIR/state.tmp\" && mv -f \"$CTRL_DIR/state.tmp\" \"$CTRL_DIR/state\"\n  printf '\\033]7501;idle\\007'\n  IFS=' ' read -r CMD TAG SCRIPT || exit 0\n  SCRIPT=${{SCRIPT%\"$CR\"}}\n  [ \"$CMD\" = \"HERDR_EXEC\" ] || continue\n  case \"$TAG\" in *[!a-zA-Z0-9_-]*|'') continue ;; esac\n  EXPECTED=\"$CTRL_DIR/jobs/$TAG.sh\"\n  [ \"$SCRIPT\" = \"$EXPECTED\" ] && [ -f \"$SCRIPT\" ] || continue\n  printf 'busy:%s:%s\\n' \"$TAG\" \"$$\" > \"$CTRL_DIR/state.tmp\" && mv -f \"$CTRL_DIR/state.tmp\" \"$CTRL_DIR/state\"\n  printf 'started:%s:%s\\n' \"$TAG\" \"$$\" > \"$CTRL_DIR/jobs/$TAG.started\"\n  printf '\\033]7501;working\\007'\n  /bin/sh \"$SCRIPT\" > \"$CTRL_DIR/jobs/$TAG.stdout\" 2> \"$CTRL_DIR/jobs/$TAG.stderr\"\n  EC=$?\n  printf '%s\\n' \"$EC\" > \"$CTRL_DIR/jobs/$TAG.exit.tmp\" && mv -f \"$CTRL_DIR/jobs/$TAG.exit.tmp\" \"$CTRL_DIR/jobs/$TAG.exit\"\ndone\n",
            posix_shell_quote(&ctrl_dir.to_string_lossy()),
            posix_shell_quote(&shell_token),
            posix_shell_quote(&cwd.to_string_lossy()),
        );
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&shell_sh)
            .map_err(|e| map_io_put_error("write managed shell script", &e))?;
        f.write_all(script.as_bytes())
            .and_then(|()| f.sync_all())
            .map_err(|e| map_io_put_error("sync managed shell script", &e))?;

        Ok(ManagedShellSpec {
            shell_token,
            ctrl_dir,
            cwd: cwd.to_path_buf(),
            argv: vec![
                "/bin/sh".to_owned(),
                shell_sh.to_string_lossy().into_owned(),
            ],
        })
    }
}

pub(crate) fn managed_shell_ledger_id(receipt_op_id: &str) -> String {
    format!("managed_shell:{receipt_op_id}")
}

pub(crate) fn persist_managed_shell(
    store: &mut StateStore,
    receipt_op_id: &str,
    spec: &ManagedShellSpec,
) -> Result<(), String> {
    let record = ManagedShellRecord {
        schema_version: 1,
        receipt_op_id: receipt_op_id.to_owned(),
        shell_token: spec.shell_token.clone(),
        ctrl_dir: spec.ctrl_dir.to_string_lossy().into_owned(),
        cwd: spec.cwd.to_string_lossy().into_owned(),
    };
    let encoded = serde_json::to_string(&record).map_err(|e| e.to_string())?;
    store.put_operation_ledger(OperationLedgerInput {
        op_id: &managed_shell_ledger_id(receipt_op_id),
        kind: TERMINAL_MANAGED_SHELL_KIND,
        idempotency_key: None,
        request_hash: None,
        phase: "active",
        state: "ready",
        result_json: &encoded,
        now_ms: crate::mcp::mutation_lease_now_ms(),
        expires_at: None,
    })
}

pub(crate) fn verify_managed_shell_ready(
    store: &StateStore,
    receipt_op_id: &str,
) -> Result<VerifiedManagedShell, PutError> {
    let row = store
        .operation_ledger(&managed_shell_ledger_id(receipt_op_id))
        .map_err(|e| PutError::not_delivered("state_store_unavailable", e))?
        .ok_or_else(|| {
            PutError::not_delivered(
                "shell_not_managed",
                "terminal was not started with managed_shell=true; refusing exec",
            )
        })?;
    if row.kind != TERMINAL_MANAGED_SHELL_KIND || row.phase.as_deref() != Some("active") {
        return Err(PutError::not_delivered(
            "shell_not_managed",
            "managed shell record is not active",
        ));
    }
    let record: ManagedShellRecord =
        serde_json::from_str(row.result_json.as_deref().unwrap_or("null")).map_err(|_| {
            PutError::not_delivered("shell_state_unknown", "managed shell record is invalid")
        })?;
    let ctrl_dir = PathBuf::from(&record.ctrl_dir);

    #[cfg(not(unix))]
    {
        let _ = ctrl_dir;
        Err(PutError::not_delivered(
            "exec_unsupported_platform",
            "managed shell is only supported on Unix platforms",
        ))
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let euid = rustix::process::geteuid().as_raw();
        let dir_meta = fs::symlink_metadata(&ctrl_dir).map_err(|_| {
            PutError::not_delivered("shell_state_unknown", "managed shell control dir is absent")
        })?;
        if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
            return Err(PutError::not_delivered(
                "symlink_not_allowed",
                "managed shell control dir must not be a symlink",
            ));
        }
        if dir_meta.uid() != euid {
            return Err(PutError::not_delivered(
                "permission_denied",
                "managed shell control dir is not owned by current user",
            ));
        }
        let state_path = ctrl_dir.join("state");
        let state_meta = fs::symlink_metadata(&state_path).map_err(|_| {
            PutError::not_delivered("shell_state_unknown", "managed shell state is not ready")
        })?;
        if state_meta.file_type().is_symlink() || !state_meta.file_type().is_file() {
            return Err(PutError::not_delivered(
                "shell_state_unknown",
                "managed shell state file is invalid",
            ));
        }
        if state_meta.uid() != euid {
            return Err(PutError::not_delivered(
                "permission_denied",
                "managed shell state file is not owned by current user",
            ));
        }
        let raw = fs::read_to_string(&state_path).map_err(|_| {
            PutError::not_delivered("shell_state_unknown", "cannot read managed shell state")
        })?;
        let trimmed = raw.trim();
        if trimmed.starts_with("busy:") {
            return Err(PutError::not_delivered(
                "shell_busy",
                "managed shell is currently executing another command",
            ));
        }
        let parts: Vec<&str> = trimmed.split(':').collect();
        let ["ready", token, _seq, pid_str] = parts.as_slice() else {
            return Err(PutError::not_delivered(
                "shell_state_unknown",
                "managed shell state is unknown or malformed",
            ));
        };
        if *token != record.shell_token {
            return Err(PutError::not_delivered(
                "shell_state_unknown",
                "managed shell handshake token mismatch",
            ));
        }
        let shell_pid = pid_str
            .parse::<u32>()
            .ok()
            .filter(|p| *p > 0)
            .ok_or_else(|| {
                PutError::not_delivered("shell_state_unknown", "managed shell pid is invalid")
            })?;
        let alive = unsafe { libc::kill(shell_pid as libc::pid_t, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        if !alive {
            return Err(PutError::not_delivered(
                "shell_state_unknown",
                "managed shell process is no longer alive",
            ));
        }
        Ok(VerifiedManagedShell { record, ctrl_dir })
    }
}

pub(crate) fn stage_exec_job(
    shell: &VerifiedManagedShell,
    argv: &[String],
    exec_cwd: &Path,
) -> Result<StagedExecJob, PutError> {
    #[cfg(not(unix))]
    {
        let _ = (shell, argv, exec_cwd);
        Err(PutError::not_delivered(
            "exec_unsupported_platform",
            "terminal.exec is only supported on Unix platforms",
        ))
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        let exec_token = format!("exec_{}", random_hex(8)?);
        let jobs_dir = create_private_subdir(&shell.ctrl_dir, "jobs")?;
        let script_path = jobs_dir.join(format!("{exec_token}.sh"));
        let started_path = jobs_dir.join(format!("{exec_token}.started"));
        let stdout_path = jobs_dir.join(format!("{exec_token}.stdout"));
        let stderr_path = jobs_dir.join(format!("{exec_token}.stderr"));
        let exit_path = jobs_dir.join(format!("{exec_token}.exit"));

        let quoted_cmd = argv
            .iter()
            .map(|a| posix_shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        let body = format!(
            "#!/bin/sh\ncd {} || exit 126\n{quoted_cmd}\n",
            posix_shell_quote(&exec_cwd.to_string_lossy()),
        );
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&script_path)
            .map_err(|e| map_io_put_error("stage exec script", &e))?;
        f.write_all(body.as_bytes())
            .and_then(|()| f.sync_all())
            .map_err(|e| map_io_put_error("sync exec script", &e))?;

        let launch_line = format!(
            "HERDR_EXEC {exec_token} {}\n",
            script_path.to_string_lossy()
        );
        Ok(StagedExecJob {
            exec_token,
            script_path,
            started_path,
            stdout_path,
            stderr_path,
            exit_path,
            launch_line,
        })
    }
}

pub(crate) fn await_exec_start_confirmation(
    job: &StagedExecJob,
    confirm_timeout: Duration,
    deadline: Instant,
) -> ExecConfirmation {
    let wait_until = (Instant::now() + confirm_timeout).min(deadline);
    let expected_prefix = format!("started:{}:", job.exec_token);
    loop {
        if let Ok(raw) = fs::read_to_string(&job.started_path)
            && raw.trim().starts_with(&expected_prefix)
        {
            let exit_until = (Instant::now() + Duration::from_millis(250)).min(wait_until);
            let exit_code = loop {
                if let Ok(exit_raw) = fs::read_to_string(&job.exit_path)
                    && let Ok(code) = exit_raw.trim().parse::<i32>()
                {
                    break Some(code);
                }
                if Instant::now() >= exit_until {
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            let exec_state = if exit_code.is_some() {
                "exited"
            } else {
                "running"
            };
            return ExecConfirmation::Confirmed {
                exec_state,
                exit_code,
            };
        }
        if Instant::now() >= wait_until {
            return ExecConfirmation::AcceptedOnly;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(crate) fn apply_exec_confirmation(
    response: &mut Value,
    job: &StagedExecJob,
    conf: ExecConfirmation,
) {
    let Some(obj) = response.as_object_mut() else {
        return;
    };
    obj.insert("exec_token".to_owned(), json!(job.exec_token));
    obj.insert(
        "stdout_path".to_owned(),
        json!(job.stdout_path.to_string_lossy()),
    );
    obj.insert(
        "stderr_path".to_owned(),
        json!(job.stderr_path.to_string_lossy()),
    );
    match conf {
        ExecConfirmation::Confirmed {
            exec_state,
            exit_code,
        } => {
            obj.insert("ok".to_owned(), json!(true));
            obj.insert("delivery_state".to_owned(), json!("delivered"));
            obj.insert("exec_state".to_owned(), json!(exec_state));
            obj.insert("exit_code".to_owned(), json!(exit_code));
        }
        ExecConfirmation::AcceptedOnly => {
            obj.insert("ok".to_owned(), json!(false));
            obj.insert("code".to_owned(), json!("delivery_accepted"));
            obj.insert("delivery_state".to_owned(), json!("accepted"));
            obj.insert("retryable".to_owned(), json!(false));
            obj.insert("exec_state".to_owned(), json!("unconfirmed"));
            obj.insert("exit_code".to_owned(), Value::Null);
        }
    }
}

pub(crate) const TERMINAL_AGENT_BINDING_KIND: &str = "terminal_agent_binding_v1";
pub(crate) const TERMINAL_AGENT_DISPATCH_KIND: &str = "terminal_agent_dispatch_v1";

#[derive(Debug, Clone)]
pub(crate) struct AgentBindingSpec {
    pub(crate) agent_kind: String,
    pub(crate) token: String,
    pub(crate) dir: PathBuf,
    pub(crate) state_file: PathBuf,
}

impl AgentBindingSpec {
    pub(crate) fn cleanup(&self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AgentBindingRecord {
    pub(crate) schema_version: u32,
    pub(crate) receipt_op_id: String,
    pub(crate) agent_kind: String,
    pub(crate) token: String,
    pub(crate) state_file: String,
}

pub(crate) fn parse_and_validate_agent_kind(
    object: &Map<String, Value>,
) -> Result<Option<String>, PutError> {
    match object.get("agent_kind") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.len() > 64
                || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
            {
                return Err(PutError::not_delivered(
                    "invalid_params",
                    "agent_kind must be a valid non-empty agent identifier",
                ));
            }
            if !crate::capability_probe::is_supported_agent_kind(trimmed) {
                return Err(PutError::not_delivered(
                    "unsupported_agent_kind",
                    format!("agent kind '{trimmed}' is not in the supported agent allowlist"),
                ));
            }
            let visibility = crate::agent_visibility::AgentVisibility::from_env();
            if !visibility.is_visible(None, Some(trimmed)) {
                return Err(PutError::not_delivered(
                    "agent_not_allowed",
                    format!("agent kind '{trimmed}' is not visible under HERDR_MCP_AGENT_ALLOW"),
                ));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(PutError::not_delivered(
            "invalid_params",
            "agent_kind must be a string",
        )),
    }
}

pub(crate) fn prepare_agent_binding(agent_kind: &str) -> Result<AgentBindingSpec, PutError> {
    #[cfg(not(unix))]
    {
        let _ = agent_kind;
        Err(PutError::not_delivered(
            "dispatch_unsupported_platform",
            "agent binding is only supported on Unix platforms",
        ))
    }

    #[cfg(unix)]
    {
        let state_dir = default_state_dir()?;
        fs::create_dir_all(&state_dir).map_err(|e| map_io_put_error("create state dir", &e))?;
        let state_canon = fs::canonicalize(&state_dir)
            .map_err(|e| map_io_put_error("canonicalize state dir", &e))?;
        let agent_root = create_private_subdir(&state_canon, "terminal-agent")?;
        let dir_id = format!("ag_{}", random_hex(12)?);
        let token = random_hex(16)?;
        let dir = create_private_subdir(&agent_root, &dir_id)?;
        let state_file = dir.join("agent_state");
        Ok(AgentBindingSpec {
            agent_kind: agent_kind.to_owned(),
            token,
            dir,
            state_file,
        })
    }
}

pub(crate) fn agent_binding_ledger_id(receipt_op_id: &str) -> String {
    format!("agent_binding:{receipt_op_id}")
}

pub(crate) fn persist_agent_binding(
    store: &mut StateStore,
    receipt_op_id: &str,
    spec: &AgentBindingSpec,
) -> Result<(), String> {
    let record = AgentBindingRecord {
        schema_version: 1,
        receipt_op_id: receipt_op_id.to_owned(),
        agent_kind: spec.agent_kind.clone(),
        token: spec.token.clone(),
        state_file: spec.state_file.to_string_lossy().into_owned(),
    };
    let encoded = serde_json::to_string(&record).map_err(|e| e.to_string())?;
    store.put_operation_ledger(OperationLedgerInput {
        op_id: &agent_binding_ledger_id(receipt_op_id),
        kind: TERMINAL_AGENT_BINDING_KIND,
        idempotency_key: None,
        request_hash: None,
        phase: "active",
        state: "bound",
        result_json: &encoded,
        now_ms: crate::mcp::mutation_lease_now_ms(),
        expires_at: None,
    })
}

pub(crate) fn load_and_verify_agent_binding(
    store: &StateStore,
    receipt_op_id: &str,
    requested_kind: Option<&str>,
) -> Result<AgentBindingRecord, PutError> {
    let row = store
        .operation_ledger(&agent_binding_ledger_id(receipt_op_id))
        .map_err(|e| PutError::not_delivered("state_store_unavailable", e))?
        .ok_or_else(|| {
            PutError::not_delivered(
                "agent_not_bound",
                "terminal has no bound supported agent; pass agent_kind on terminal.run",
            )
        })?;
    if row.kind != TERMINAL_AGENT_BINDING_KIND || row.phase.as_deref() != Some("active") {
        return Err(PutError::not_delivered(
            "agent_not_bound",
            "terminal agent binding is not active",
        ));
    }
    let record: AgentBindingRecord =
        serde_json::from_str(row.result_json.as_deref().unwrap_or("null")).map_err(|_| {
            PutError::not_delivered("agent_state_unknown", "agent binding record is invalid")
        })?;
    if !crate::capability_probe::is_supported_agent_kind(&record.agent_kind) {
        return Err(PutError::not_delivered(
            "unsupported_agent_kind",
            format!("bound agent kind '{}' is unsupported", record.agent_kind),
        ));
    }
    let visibility = crate::agent_visibility::AgentVisibility::from_env();
    if !visibility.is_visible(None, Some(&record.agent_kind)) {
        return Err(PutError::not_delivered(
            "agent_not_allowed",
            format!(
                "bound agent kind '{}' is excluded by HERDR_MCP_AGENT_ALLOW",
                record.agent_kind
            ),
        ));
    }
    if let Some(req) = requested_kind
        && req != record.agent_kind
    {
        return Err(PutError::not_delivered(
            "agent_kind_mismatch",
            format!(
                "requested agent_kind '{req}' does not match bound agent '{}'",
                record.agent_kind
            ),
        ));
    }
    Ok(record)
}

pub(crate) fn classify_agent_readiness(status: &str) -> Result<(), (&'static str, &'static str)> {
    match status.trim().to_ascii_lowercase().as_str() {
        "blocked"
        | "waiting_approval"
        | "waiting_for_approval"
        | "needs_approval"
        | "human_approval"
        | "approval_required" => Err((
            "human_boundary_blocked",
            "agent is in human-approval or blocked state; dispatch_agent write forbidden",
        )),
        "working" | "running" | "busy" => {
            Err(("target_busy", "agent is busy and not ready for dispatch"))
        }
        "idle" | "done" => Ok(()),
        _ => Err((
            "agent_state_unknown",
            "agent readiness state is unknown; refusing dispatch",
        )),
    }
}

pub(crate) fn verify_agent_state_file_ready(binding: &AgentBindingRecord) -> Result<(), PutError> {
    #[cfg(not(unix))]
    {
        let _ = binding;
        Err(PutError::not_delivered(
            "dispatch_unsupported_platform",
            "agent dispatch state verification is only supported on Unix platforms",
        ))
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let state_path = Path::new(&binding.state_file);
        let dir = state_path.parent().ok_or_else(|| {
            PutError::not_delivered("agent_state_unknown", "invalid agent state path")
        })?;
        let euid = rustix::process::geteuid().as_raw();
        let dir_meta = fs::symlink_metadata(dir).map_err(|_| {
            PutError::not_delivered("agent_state_unknown", "agent state directory is absent")
        })?;
        if dir_meta.file_type().is_symlink()
            || !dir_meta.file_type().is_dir()
            || dir_meta.uid() != euid
        {
            return Err(PutError::not_delivered(
                "agent_state_unknown",
                "agent state directory failed ownership/symlink verification",
            ));
        }
        let meta = fs::symlink_metadata(state_path).map_err(|_| {
            PutError::not_delivered("agent_state_unknown", "agent state file is absent")
        })?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.uid() != euid {
            return Err(PutError::not_delivered(
                "agent_state_unknown",
                "agent state file failed ownership/symlink verification",
            ));
        }
        let raw = fs::read_to_string(state_path).map_err(|_| {
            PutError::not_delivered("agent_state_unknown", "cannot read agent state file")
        })?;
        let parts: Vec<&str> = raw.trim().split(':').collect();
        let [status, token, pid_str] = parts.as_slice() else {
            return Err(PutError::not_delivered(
                "agent_state_unknown",
                "agent state file format is invalid",
            ));
        };
        if *token != binding.token {
            return Err(PutError::not_delivered(
                "agent_state_unknown",
                "agent state token mismatch",
            ));
        }
        let pid = pid_str
            .parse::<u32>()
            .ok()
            .filter(|p| *p > 0)
            .ok_or_else(|| PutError::not_delivered("agent_state_unknown", "invalid agent pid"))?;
        let alive = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        if !alive {
            return Err(PutError::not_delivered(
                "agent_state_unknown",
                "bound agent process is not alive",
            ));
        }
        classify_agent_readiness(status).map_err(|(code, msg)| PutError::not_delivered(code, msg))
    }
}

pub(crate) fn validate_dispatch_prompt(object: &Map<String, Value>) -> Result<String, PutError> {
    let Some(prompt) = object.get("prompt").and_then(Value::as_str) else {
        return Err(PutError::not_delivered(
            "invalid_params",
            "herdr_mcp.terminal.dispatch_agent requires a non-empty string 'prompt'",
        ));
    };
    if prompt.trim().is_empty() {
        return Err(PutError::not_delivered(
            "invalid_params",
            "herdr_mcp.terminal.dispatch_agent 'prompt' must not be empty",
        ));
    }
    if prompt.len() > crate::runtime_adapter::HC_TERMINAL_SEND_MAX_BYTES {
        return Err(PutError::not_delivered(
            "invalid_params",
            format!(
                "herdr_mcp.terminal.dispatch_agent 'prompt' exceeds {} bytes",
                crate::runtime_adapter::HC_TERMINAL_SEND_MAX_BYTES
            ),
        ));
    }
    if prompt.chars().any(char::is_control) {
        return Err(PutError::not_delivered(
            "invalid_params",
            "herdr_mcp.terminal.dispatch_agent 'prompt' must not contain control characters",
        ));
    }
    Ok(prompt.to_owned())
}

pub(crate) fn optional_parent_session_ref(
    object: &Map<String, Value>,
) -> Result<Option<String>, PutError> {
    match object.get("parent_session_ref") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed.len() > 256 || trimmed.chars().any(char::is_control) {
                return Err(PutError::not_delivered(
                    "invalid_params",
                    "parent_session_ref must be a bounded non-empty string without control chars",
                ));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(PutError::not_delivered(
            "invalid_params",
            "parent_session_ref must be a string",
        )),
    }
}

pub(crate) struct AgentDispatchRecordInput<'a> {
    pub(crate) receipt_op_id: &'a str,
    pub(crate) backend_kind: &'a str,
    pub(crate) backend_instance: &'a str,
    pub(crate) target: &'a str,
    pub(crate) agent_kind: &'a str,
    pub(crate) parent_session_ref: Option<&'a str>,
    pub(crate) delivery_state: &'a str,
    pub(crate) task_state: &'a str,
}

pub(crate) fn record_agent_dispatch(
    store: &mut StateStore,
    input: AgentDispatchRecordInput<'_>,
) -> Result<String, String> {
    let hex = random_hex(12).map_err(|e| e.message)?;
    let dispatch_id = format!("tdisp_{hex}");
    let payload = json!({
        "schema_version": 1,
        "dispatch_id": dispatch_id,
        "receipt_op_id": input.receipt_op_id,
        "backend_kind": input.backend_kind,
        "backend_instance": input.backend_instance,
        "target": input.target,
        "agent_kind": input.agent_kind,
        "parent_session_ref": input.parent_session_ref,
        "delivery_state": input.delivery_state,
        "task_state": input.task_state,
        "task_terminal_state": Value::Null,
        "task_completed": false,
    });
    store.put_operation_ledger(OperationLedgerInput {
        op_id: &format!("agent_dispatch:{dispatch_id}"),
        kind: TERMINAL_AGENT_DISPATCH_KIND,
        idempotency_key: None,
        request_hash: None,
        phase: "active",
        state: input.task_state,
        result_json: &payload.to_string(),
        now_ms: crate::mcp::mutation_lease_now_ms(),
        expires_at: None,
    })?;
    Ok(dispatch_id)
}
