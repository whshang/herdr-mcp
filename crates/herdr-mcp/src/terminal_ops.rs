use crate::fs_security::{denied_home_credential_path, denied_secret_path};
use crate::runtime_adapter::validate_core_spawn_cwd;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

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
