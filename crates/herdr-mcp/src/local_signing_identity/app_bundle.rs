//! macOS `.app` bundle layout, manifest hashing, signing, and verification.
//!
//! Keeps `Herdr MCP.app` bound to the single local signing identity
//! (`dev.herdr.mcp` + pinned certificate leaf) so macOS TCC and LaunchServices
//! treat every signed generation as the same stable app identity.

use super::macos::{CODESIGN, run};
use super::{IdentityContinuity, SignedIdentity, compare_requirements, parse_requirement};
use crate::macos_privacy::STABLE_CODE_IDENTIFIER;
use plist::{Dictionary, Value as PlistValue};
use sha2::{Digest, Sha256};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) const APP_BUNDLE_NAME: &str = "Herdr MCP.app";
pub(crate) const APP_DISPLAY_NAME: &str = "Herdr MCP";
pub(crate) const APP_EXECUTABLE_NAME: &str = "herdr-mcp";
pub(crate) const APP_BUNDLE_IDENTIFIER: &str = STABLE_CODE_IDENTIFIER;
pub(crate) const APP_PACKAGE_TYPE: &str = "APPL";

const MAX_INFO_PLIST_BYTES: u64 = 64 * 1024;
const MAX_MACHO_HEADER_BYTES: usize = 4096;
const MACHO_MAGIC_64_LE: [u8; 4] = [0xCF, 0xFA, 0xED, 0xFE];
const FAT_MAGIC_BE: [u8; 4] = [0xCA, 0xFE, 0xBA, 0xBE];
const FAT_MAGIC_64_BE: [u8; 4] = [0xCA, 0xFE, 0xBA, 0xBF];
const CPU_TYPE_ARM64: u32 = 0x0100_000C;
const CPU_TYPE_X86_64: u32 = 0x0100_0007;
const QUARANTINE_XATTR: &std::ffi::CStr = c"com.apple.quarantine";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedAppBundle {
    pub bundle_path: PathBuf,
    pub executable_path: PathBuf,
    pub bundle_id: String,
    pub executable_sha256: String,
    pub manifest_sha256: String,
    pub cdhash: String,
    pub architectures: Vec<String>,
    pub identity: SignedIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObservedBundleSignature {
    pub identifier: String,
    pub executable: PathBuf,
    pub cdhash: String,
    pub designated_requirement: String,
    pub info_plist_bound: bool,
    pub sealed_resources: bool,
    pub adhoc: bool,
}

pub(crate) fn bundle_executable_path(bundle_dir: &Path) -> PathBuf {
    bundle_dir
        .join("Contents")
        .join("MacOS")
        .join(APP_EXECUTABLE_NAME)
}

pub(crate) fn bundle_info_plist_path(bundle_dir: &Path) -> PathBuf {
    bundle_dir.join("Contents").join("Info.plist")
}

pub(crate) fn bundle_code_resources_path(bundle_dir: &Path) -> PathBuf {
    bundle_dir
        .join("Contents")
        .join("_CodeSignature")
        .join("CodeResources")
}

pub(crate) fn encode_info_plist(version: &str) -> Result<Vec<u8>, String> {
    let version = version.trim();
    if version.is_empty() {
        return Err("app bundle Info.plist version must not be empty".to_owned());
    }
    let mut dict = Dictionary::new();
    dict.insert(
        "CFBundleIdentifier".to_owned(),
        PlistValue::String(APP_BUNDLE_IDENTIFIER.to_owned()),
    );
    dict.insert(
        "CFBundleExecutable".to_owned(),
        PlistValue::String(APP_EXECUTABLE_NAME.to_owned()),
    );
    dict.insert(
        "CFBundleName".to_owned(),
        PlistValue::String(APP_DISPLAY_NAME.to_owned()),
    );
    dict.insert(
        "CFBundlePackageType".to_owned(),
        PlistValue::String(APP_PACKAGE_TYPE.to_owned()),
    );
    dict.insert(
        "CFBundleShortVersionString".to_owned(),
        PlistValue::String(version.to_owned()),
    );
    dict.insert(
        "CFBundleVersion".to_owned(),
        PlistValue::String(version.to_owned()),
    );
    dict.insert("LSUIElement".to_owned(), PlistValue::Boolean(true));
    let mut bytes = Vec::new();
    PlistValue::Dictionary(dict)
        .to_writer_xml(&mut bytes)
        .map_err(|error| format!("cannot encode app bundle Info.plist: {error}"))?;
    Ok(bytes)
}

/// Build an unsigned `Herdr MCP.app` bundle directory from `source_binary`.
pub(crate) fn build_app_bundle(
    source_binary: &Path,
    bundle_dir: &Path,
    version: &str,
) -> Result<PathBuf, String> {
    let source_meta = fs::symlink_metadata(source_binary).map_err(|error| {
        format!(
            "cannot inspect bundle source binary {}: {error}",
            source_binary.display()
        )
    })?;
    if source_meta.file_type().is_symlink() || !source_meta.is_file() {
        return Err(format!(
            "bundle source binary must be a regular non-symlink file: {}",
            source_binary.display()
        ));
    }
    if has_quarantine_xattr(source_binary)? {
        return Err(format!(
            "bundle source binary carries com.apple.quarantine attribute: {}",
            source_binary.display()
        ));
    }
    if fs::symlink_metadata(bundle_dir).is_ok() {
        return Err(format!(
            "app bundle target already exists: {}",
            bundle_dir.display()
        ));
    }

    let contents_dir = bundle_dir.join("Contents");
    let macos_dir = contents_dir.join("MacOS");
    let result = (|| -> Result<PathBuf, String> {
        fs::create_dir_all(&macos_dir)
            .map_err(|error| format!("cannot create {}: {error}", macos_dir.display()))?;
        for dir in [bundle_dir, &contents_dir, &macos_dir] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755))
                .map_err(|error| format!("cannot set permissions on {}: {error}", dir.display()))?;
        }

        let exec_path = bundle_executable_path(bundle_dir);
        fs::copy(source_binary, &exec_path).map_err(|error| {
            format!(
                "cannot copy bundle executable to {}: {error}",
                exec_path.display()
            )
        })?;
        fs::set_permissions(&exec_path, fs::Permissions::from_mode(0o755)).map_err(|error| {
            format!(
                "cannot set executable permissions on {}: {error}",
                exec_path.display()
            )
        })?;

        let info_bytes = encode_info_plist(version)?;
        let info_path = bundle_info_plist_path(bundle_dir);
        fs::write(&info_path, info_bytes)
            .map_err(|error| format!("cannot write {}: {error}", info_path.display()))?;
        fs::set_permissions(&info_path, fs::Permissions::from_mode(0o644)).map_err(|error| {
            format!("cannot set permissions on {}: {error}", info_path.display())
        })?;

        validate_app_bundle_layout(bundle_dir)
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(bundle_dir);
    }
    result
}

/// Fast, zero-subprocess structural validation of `Herdr MCP.app`.
pub(crate) fn validate_app_bundle_layout(bundle_dir: &Path) -> Result<PathBuf, String> {
    let contents_dir = bundle_dir.join("Contents");
    let macos_dir = contents_dir.join("MacOS");
    for dir in [bundle_dir, &contents_dir, &macos_dir] {
        let meta = fs::symlink_metadata(dir)
            .map_err(|error| format!("app bundle directory missing {}: {error}", dir.display()))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "app bundle path must be a real directory: {}",
                dir.display()
            ));
        }
    }

    let info_path = bundle_info_plist_path(bundle_dir);
    let info_meta = fs::symlink_metadata(&info_path).map_err(|error| {
        format!(
            "app bundle Info.plist missing {}: {error}",
            info_path.display()
        )
    })?;
    if info_meta.file_type().is_symlink() || !info_meta.is_file() {
        return Err("app bundle Info.plist must be a regular non-symlink file".to_owned());
    }
    if info_meta.len() > MAX_INFO_PLIST_BYTES {
        return Err("app bundle Info.plist exceeds maximum allowed size".to_owned());
    }
    let info_bytes = fs::read(&info_path)
        .map_err(|error| format!("cannot read {}: {error}", info_path.display()))?;
    let info_plist = PlistValue::from_reader(std::io::Cursor::new(&info_bytes))
        .map_err(|error| format!("cannot parse app bundle Info.plist: {error}"))?;
    let dict = info_plist
        .as_dictionary()
        .ok_or_else(|| "app bundle Info.plist root must be a dictionary".to_owned())?;
    let require_str = |key: &str, expected: &str| -> Result<(), String> {
        let actual = dict
            .get(key)
            .and_then(PlistValue::as_string)
            .ok_or_else(|| format!("app bundle Info.plist missing string key {key}"))?;
        if actual != expected {
            return Err(format!(
                "app bundle Info.plist {key} mismatch: expected {expected}, got {actual}"
            ));
        }
        Ok(())
    };
    require_str("CFBundleIdentifier", APP_BUNDLE_IDENTIFIER)?;
    require_str("CFBundleExecutable", APP_EXECUTABLE_NAME)?;
    require_str("CFBundleName", APP_DISPLAY_NAME)?;
    require_str("CFBundlePackageType", APP_PACKAGE_TYPE)?;
    if dict.get("LSUIElement").and_then(PlistValue::as_boolean) != Some(true) {
        return Err("app bundle Info.plist LSUIElement must be true".to_owned());
    }

    let exec_path = bundle_executable_path(bundle_dir);
    let exec_meta = fs::symlink_metadata(&exec_path).map_err(|error| {
        format!(
            "app bundle executable missing {}: {error}",
            exec_path.display()
        )
    })?;
    if exec_meta.file_type().is_symlink() || !exec_meta.is_file() {
        return Err("app bundle executable must be a regular non-symlink file".to_owned());
    }
    if exec_meta.permissions().mode() & 0o111 == 0 {
        return Err("app bundle executable is not marked executable".to_owned());
    }

    let mut files = Vec::new();
    collect_bundle_files(bundle_dir, Path::new(""), &mut files)?;
    Ok(exec_path)
}

/// Deterministic SHA-256 over the entire regular-file tree of `Herdr MCP.app`.
pub(crate) fn bundle_manifest_sha256(bundle_dir: &Path) -> Result<String, String> {
    validate_app_bundle_layout(bundle_dir)?;
    let mut files = Vec::new();
    collect_bundle_files(bundle_dir, Path::new(""), &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256::new();
    for (rel_path, executable, full_path) in files {
        let bytes = fs::read(&full_path)
            .map_err(|error| format!("cannot hash bundle file {}: {error}", full_path.display()))?;
        hasher.update(b"F\0");
        hasher.update(rel_path.as_bytes());
        hasher.update(b"\0");
        hasher.update(if executable { b"1" } else { b"0" });
        hasher.update(b"\0");
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(b"\0");
        hasher.update(&bytes);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub(crate) fn executable_sha256(path: &Path) -> Result<String, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect executable {}: {error}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "executable must be a regular non-symlink file: {}",
            path.display()
        ));
    }
    let mut file = File::open(path)
        .map_err(|error| format!("cannot open executable {}: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 16 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .map_err(|error| format!("cannot read executable {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub(crate) fn host_macho_arch() -> &'static str {
    #[cfg(target_arch = "aarch64")]
    {
        "arm64"
    }
    #[cfg(target_arch = "x86_64")]
    {
        "x86_64"
    }
}

pub(crate) fn inspect_macho_architectures(path: &Path) -> Result<Vec<String>, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect Mach-O {}: {error}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "Mach-O executable must be a regular non-symlink file: {}",
            path.display()
        ));
    }
    let mut file = File::open(path)
        .map_err(|error| format!("cannot open Mach-O {}: {error}", path.display()))?;
    let mut buf = Vec::new();
    file.by_ref()
        .take(MAX_MACHO_HEADER_BYTES as u64)
        .read_to_end(&mut buf)
        .map_err(|error| format!("cannot read Mach-O header {}: {error}", path.display()))?;
    if buf.len() < 8 {
        return Err("bundle executable is not a supported 64-bit Mach-O binary".to_owned());
    }

    let magic: [u8; 4] = buf[0..4].try_into().unwrap();
    let mut archs = Vec::new();
    if magic == MACHO_MAGIC_64_LE {
        let cputype = u32::from_le_bytes(buf[4..8].try_into().unwrap());
        push_arch(&mut archs, map_cputype(cputype)?);
    } else if magic == FAT_MAGIC_BE || magic == FAT_MAGIC_64_BE {
        let stride = if magic == FAT_MAGIC_BE { 20 } else { 32 };
        let count = u32::from_be_bytes(buf[4..8].try_into().unwrap()) as usize;
        if !(1..=16).contains(&count) {
            return Err("bundle executable has invalid universal Mach-O slice count".to_owned());
        }
        let needed = 8 + count * stride;
        if buf.len() < needed {
            return Err("bundle executable has truncated universal Mach-O header".to_owned());
        }
        for i in 0..count {
            let offset = 8 + i * stride;
            let cputype = u32::from_be_bytes(buf[offset..offset + 4].try_into().unwrap());
            push_arch(&mut archs, map_cputype(cputype)?);
        }
    } else {
        return Err("bundle executable is not a supported 64-bit Mach-O binary".to_owned());
    }
    Ok(archs)
}

fn map_cputype(cputype: u32) -> Result<&'static str, String> {
    match cputype {
        CPU_TYPE_ARM64 => Ok("arm64"),
        CPU_TYPE_X86_64 => Ok("x86_64"),
        other => Err(format!(
            "unsupported Mach-O CPU architecture 0x{other:08x} in bundle executable"
        )),
    }
}

fn push_arch(archs: &mut Vec<String>, arch: &str) {
    if !archs.iter().any(|existing| existing == arch) {
        archs.push(arch.to_owned());
    }
}

fn collect_bundle_files(
    dir: &Path,
    rel_prefix: &Path,
    out: &mut Vec<(String, bool, PathBuf)>,
) -> Result<(), String> {
    for entry in fs::read_dir(dir)
        .map_err(|error| format!("cannot read bundle directory {}: {error}", dir.display()))?
    {
        let entry = entry.map_err(|error| {
            format!("cannot inspect bundle entry in {}: {error}", dir.display())
        })?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| format!("cannot stat bundle entry {}: {error}", path.display()))?;
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            return Err(format!(
                "app bundle must not contain symlinks: {}",
                path.display()
            ));
        }
        let rel = if rel_prefix.as_os_str().is_empty() {
            PathBuf::from(entry.file_name())
        } else {
            rel_prefix.join(entry.file_name())
        };
        if file_type.is_dir() {
            collect_bundle_files(&path, &rel, out)?;
        } else if file_type.is_file() {
            let rel_str = rel
                .to_str()
                .ok_or_else(|| format!("non-UTF-8 bundle entry path: {}", rel.display()))?
                .to_owned();
            let executable = meta.permissions().mode() & 0o111 != 0;
            out.push((rel_str, executable, path));
        } else {
            return Err(format!(
                "app bundle contains unsupported entry type: {}",
                path.display()
            ));
        }
    }
    Ok(())
}

pub(crate) fn has_quarantine_xattr(path: &Path) -> Result<bool, String> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| format!("invalid NUL byte in path: {}", path.display()))?;
    let rc = unsafe {
        libc::getxattr(
            c_path.as_ptr(),
            QUARANTINE_XATTR.as_ptr(),
            std::ptr::null_mut(),
            0,
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    if rc >= 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ENOATTR) {
        Ok(false)
    } else {
        Err(format!(
            "cannot inspect quarantine xattr on {}: {err}",
            path.display()
        ))
    }
}

pub(crate) fn parse_codesign_display(output: &str) -> Result<ObservedBundleSignature, String> {
    let mut identifier = None;
    let mut executable = None;
    let mut cdhash = None;
    let mut designated_requirement = None;
    let mut info_plist_bound = false;
    let mut sealed_resources = false;
    let mut adhoc = false;

    for raw in output.lines() {
        let line = raw.trim();
        if let Some(value) = line.strip_prefix("Identifier=") {
            if !value.is_empty() {
                identifier = Some(value.to_owned());
            }
        } else if let Some(value) = line.strip_prefix("Executable=") {
            if !value.is_empty() {
                executable = Some(PathBuf::from(value));
            }
        } else if let Some(value) = line.strip_prefix("CDHash=") {
            if !value.is_empty() {
                cdhash = Some(value.to_owned());
            }
        } else if line == "Signature=adhoc" {
            adhoc = true;
        } else if line.starts_with("Info.plist entries=") {
            info_plist_bound = true;
        } else if line == "Info.plist=not bound" {
            info_plist_bound = false;
        } else if line.starts_with("Sealed Resources version=") {
            sealed_resources = true;
        } else if line == "Sealed Resources=none" {
            sealed_resources = false;
        } else if let Some(value) = line.strip_prefix("designated => ") {
            designated_requirement = Some(value.to_owned());
        } else if let Some(value) = line.strip_prefix("# designated => ") {
            adhoc = true;
            if designated_requirement.is_none() {
                designated_requirement = Some(value.to_owned());
            }
        }
    }

    Ok(ObservedBundleSignature {
        identifier: identifier
            .ok_or_else(|| "codesign output is missing bundle Identifier".to_owned())?,
        executable: executable
            .ok_or_else(|| "codesign output is missing Executable path".to_owned())?,
        cdhash: cdhash.ok_or_else(|| "codesign output is missing CDHash".to_owned())?,
        designated_requirement: designated_requirement
            .ok_or_else(|| "codesign output is missing designated requirement".to_owned())?,
        info_plist_bound,
        sealed_resources,
        adhoc,
    })
}

fn verify_bundle_signature_with_codesign(
    bundle_dir: &Path,
    expected_identity: &SignedIdentity,
) -> Result<ObservedBundleSignature, String> {
    run(Command::new(CODESIGN)
        .args(["--verify", "--deep", "--strict", "--all-architectures"])
        .arg(format!("-R={}", expected_identity.designated_requirement))
        .arg(bundle_dir))?;
    let displayed = run(Command::new(CODESIGN)
        .args(["-d", "-vvv", "-r-"])
        .arg(bundle_dir))?;
    parse_codesign_display(&displayed)
}

pub(crate) fn verify_app_bundle(
    bundle_dir: &Path,
    expected_identity: &SignedIdentity,
    expected_manifest_sha256: Option<&str>,
    expected_executable_sha256: Option<&str>,
) -> Result<VerifiedAppBundle, String> {
    verify_app_bundle_with(
        bundle_dir,
        expected_identity,
        expected_manifest_sha256,
        expected_executable_sha256,
        verify_bundle_signature_with_codesign,
    )
}

pub(crate) fn verify_app_bundle_with<F>(
    bundle_dir: &Path,
    expected_identity: &SignedIdentity,
    expected_manifest_sha256: Option<&str>,
    expected_executable_sha256: Option<&str>,
    verify_signature: F,
) -> Result<VerifiedAppBundle, String>
where
    F: FnOnce(&Path, &SignedIdentity) -> Result<ObservedBundleSignature, String>,
{
    let Some((APP_BUNDLE_IDENTIFIER, _)) = expected_identity
        .validated_requirement()
        .and_then(parse_requirement)
    else {
        return Err(
            "expected local signing identity is invalid, expired, or has wrong identifier"
                .to_owned(),
        );
    };

    let exec_path = validate_app_bundle_layout(bundle_dir)?;
    let code_resources = bundle_code_resources_path(bundle_dir);
    let code_resources_meta = fs::symlink_metadata(&code_resources).map_err(|error| {
        format!(
            "app bundle code signature resources missing {}: {error}",
            code_resources.display()
        )
    })?;
    if code_resources_meta.file_type().is_symlink() || !code_resources_meta.is_file() {
        return Err("app bundle CodeResources must be a regular non-symlink file".to_owned());
    }

    let info_path = bundle_info_plist_path(bundle_dir);
    for guarded in [bundle_dir, info_path.as_path(), exec_path.as_path()] {
        if has_quarantine_xattr(guarded)? {
            return Err(format!(
                "app bundle carries com.apple.quarantine attribute: {}",
                guarded.display()
            ));
        }
    }

    let architectures = inspect_macho_architectures(&exec_path)?;
    let host_arch = host_macho_arch();
    if !architectures.iter().any(|arch| arch == host_arch) {
        return Err(format!(
            "app bundle executable does not include host architecture {host_arch}: {architectures:?}"
        ));
    }

    let canonical_bundle = fs::canonicalize(bundle_dir).map_err(|error| {
        format!(
            "cannot canonicalize app bundle {}: {error}",
            bundle_dir.display()
        )
    })?;
    let canonical_exec = fs::canonicalize(&exec_path).map_err(|error| {
        format!(
            "cannot canonicalize app executable {}: {error}",
            exec_path.display()
        )
    })?;

    let observed = verify_signature(&canonical_bundle, expected_identity)?;
    if observed.adhoc {
        return Err(
            "app bundle signature is ad-hoc; pinned local signing identity is required".to_owned(),
        );
    }
    if observed.identifier != APP_BUNDLE_IDENTIFIER {
        return Err(format!(
            "app bundle signature identifier mismatch: expected {APP_BUNDLE_IDENTIFIER}, got {}",
            observed.identifier
        ));
    }
    if !observed.info_plist_bound || !observed.sealed_resources {
        return Err("app bundle signature did not bind Info.plist and sealed resources".to_owned());
    }
    if observed.cdhash.trim().is_empty() {
        return Err("app bundle signature did not report a CDHash".to_owned());
    }
    let observed_exec = fs::canonicalize(&observed.executable).map_err(|error| {
        format!(
            "cannot canonicalize signed executable {}: {error}",
            observed.executable.display()
        )
    })?;
    if observed_exec != canonical_exec {
        return Err("app bundle signature points to a different executable path".to_owned());
    }
    if compare_requirements(
        Some(&observed.designated_requirement),
        Some(&expected_identity.designated_requirement),
    ) != IdentityContinuity::Same
    {
        return Err(
            "app bundle designated requirement does not match the pinned local signing identity"
                .to_owned(),
        );
    }

    let exec_sha256 = executable_sha256(&exec_path)?;
    if let Some(expected) = expected_executable_sha256
        && !exec_sha256.eq_ignore_ascii_case(expected)
    {
        return Err(format!(
            "app bundle executable SHA-256 mismatch: expected {expected}, got {exec_sha256}"
        ));
    }
    let manifest_sha256 = bundle_manifest_sha256(&canonical_bundle)?;
    if let Some(expected) = expected_manifest_sha256
        && !manifest_sha256.eq_ignore_ascii_case(expected)
    {
        return Err(format!(
            "app bundle manifest SHA-256 mismatch: expected {expected}, got {manifest_sha256}"
        ));
    }

    Ok(VerifiedAppBundle {
        bundle_path: canonical_bundle,
        executable_path: canonical_exec,
        bundle_id: observed.identifier,
        executable_sha256: exec_sha256,
        manifest_sha256,
        cdhash: observed.cdhash,
        architectures,
        identity: expected_identity.clone(),
    })
}

/// Recursively copy a validated `.app` bundle directory without following
/// symlinks or copying non-regular entries. Never mutates `src`.
pub(crate) fn copy_app_bundle_dir(src: &Path, dst: &Path) -> Result<(), String> {
    validate_app_bundle_layout(src)?;
    if fs::symlink_metadata(dst).is_ok() {
        return Err(format!(
            "app bundle copy destination already exists: {}",
            dst.display()
        ));
    }
    let result = copy_bundle_dir_recursive(src, dst).and_then(|()| {
        validate_app_bundle_layout(dst)?;
        Ok(())
    });
    if result.is_err() {
        let _ = fs::remove_dir_all(dst);
    }
    result
}

fn copy_bundle_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst)
        .map_err(|error| format!("cannot create bundle directory {}: {error}", dst.display()))?;
    fs::set_permissions(dst, fs::Permissions::from_mode(0o755)).map_err(|error| {
        format!(
            "cannot set permissions on bundle directory {}: {error}",
            dst.display()
        )
    })?;
    for entry in fs::read_dir(src)
        .map_err(|error| format!("cannot read bundle directory {}: {error}", src.display()))?
    {
        let entry = entry.map_err(|error| {
            format!("cannot inspect bundle entry in {}: {error}", src.display())
        })?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path)
            .map_err(|error| format!("cannot stat bundle entry {}: {error}", src_path.display()))?;
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            return Err(format!(
                "app bundle must not contain symlinks: {}",
                src_path.display()
            ));
        }
        if file_type.is_dir() {
            copy_bundle_dir_recursive(&src_path, &dst_path)?;
        } else if file_type.is_file() {
            let bytes = fs::read(&src_path).map_err(|error| {
                format!("cannot read bundle file {}: {error}", src_path.display())
            })?;
            fs::write(&dst_path, &bytes).map_err(|error| {
                format!("cannot write bundle file {}: {error}", dst_path.display())
            })?;
            let mode = if meta.permissions().mode() & 0o111 != 0 {
                0o755
            } else {
                0o644
            };
            fs::set_permissions(&dst_path, fs::Permissions::from_mode(mode)).map_err(|error| {
                format!(
                    "cannot set permissions on bundle file {}: {error}",
                    dst_path.display()
                )
            })?;
        } else {
            return Err(format!(
                "app bundle contains unsupported entry type: {}",
                src_path.display()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_signing_identity::identity_continuity;
    use crate::local_signing_identity::macos::{
        LocalSigner, MISSING, TempMaterial, codesign_sign_args, create_identity,
    };
    use std::ffi::OsStr;

    const SECURITY: &str = "/usr/bin/security";

    struct Keychain(PathBuf);

    impl Drop for Keychain {
        fn drop(&mut self) {
            let _ = run(Command::new(SECURITY).arg("delete-keychain").arg(&self.0));
        }
    }

    fn fake_identity(hex_byte: &str) -> SignedIdentity {
        let fp = hex_byte.repeat(20);
        SignedIdentity {
            certificate_fingerprint: fp.clone(),
            designated_requirement: format!(
                "identifier \"{APP_BUNDLE_IDENTIFIER}\" and certificate leaf = H\"{fp}\""
            ),
            expires_at: u64::MAX,
        }
    }

    fn fake_sign_bundle(bundle_dir: &Path, identity: &SignedIdentity) -> String {
        let sig_dir = bundle_dir.join("Contents").join("_CodeSignature");
        fs::create_dir_all(&sig_dir).unwrap();
        let exec_sha = executable_sha256(&bundle_executable_path(bundle_dir)).unwrap();
        let cdhash = exec_sha[..40].to_owned();
        let code_resources = format!(
            "fake-code-resources:{}:{cdhash}",
            identity.certificate_fingerprint
        );
        fs::write(bundle_code_resources_path(bundle_dir), code_resources).unwrap();
        cdhash
    }

    fn fake_verifier_for(
        signer_identity: SignedIdentity,
    ) -> impl FnOnce(&Path, &SignedIdentity) -> Result<ObservedBundleSignature, String> {
        move |bundle_dir, expected| {
            if compare_requirements(
                Some(&signer_identity.designated_requirement),
                Some(&expected.designated_requirement),
            ) != IdentityContinuity::Same
            {
                return Err("codesign: requirement verification failed (foreign signer)".to_owned());
            }
            let exec = bundle_executable_path(bundle_dir);
            let exec_sha = executable_sha256(&exec)?;
            let cdhash = exec_sha[..40].to_owned();
            Ok(ObservedBundleSignature {
                identifier: APP_BUNDLE_IDENTIFIER.to_owned(),
                executable: exec,
                cdhash,
                designated_requirement: signer_identity.designated_requirement,
                info_plist_bound: true,
                sealed_resources: true,
                adhoc: false,
            })
        }
    }

    #[test]
    fn user_builds_signs_and_verifies_app_bundle_across_a_b_a_generations() {
        let work = TempMaterial::new().unwrap();
        let keychain = Keychain(work.0.join("test.keychain-db"));
        run(Command::new(SECURITY)
            .args(["create-keychain", "-p", ""])
            .arg(&keychain.0))
        .unwrap();
        run(Command::new(SECURITY)
            .args(["unlock-keychain", "-p", ""])
            .arg(&keychain.0))
        .unwrap();
        let state = work.0.join("local-signing-identity.json");
        let real_identity = create_identity(&keychain.0, &state).unwrap();

        // Regression test for TCCLive inline requirement syntax: must start with `-r=`,
        // never bare `--requirements "designated => ..."` which codesign treats as a file path.
        let sign_args =
            codesign_sign_args(&keychain.0, &real_identity, Path::new("/tmp/Herdr MCP.app"));
        let expected_inline_req =
            format!("-r=designated => {}", real_identity.designated_requirement);
        assert!(
            sign_args
                .iter()
                .any(|arg| arg == OsStr::new(&expected_inline_req)),
            "codesign args must pass inline -r=designated => ... requirement: {sign_args:?}"
        );
        assert!(
            !sign_args
                .iter()
                .any(|arg| arg == OsStr::new("--requirements")),
            "codesign args must not pass bare --requirements without '=': {sign_args:?}"
        );

        // Untrusted throwaway keychain certificate must fail closed without mutating the bundle.
        let probe_bundle = work.0.join("probe").join(APP_BUNDLE_NAME);
        fs::create_dir_all(probe_bundle.parent().unwrap()).unwrap();
        build_app_bundle(Path::new("/usr/bin/true"), &probe_bundle, "1.5.0-genA").unwrap();
        let before_manifest = bundle_manifest_sha256(&probe_bundle).unwrap();
        let real_signer = LocalSigner {
            keychain: &keychain.0,
            identity: &real_identity,
        };
        assert_eq!(
            real_signer
                .sign_app_bundle(&probe_bundle)
                .as_ref()
                .err()
                .map(String::as_str),
            Some(MISSING)
        );
        assert_eq!(
            bundle_manifest_sha256(&probe_bundle).unwrap(),
            before_manifest
        );

        // Verify Info.plist fields generated by build_app_bundle.
        let plist_val = PlistValue::from_file(bundle_info_plist_path(&probe_bundle)).unwrap();
        let dict = plist_val.as_dictionary().unwrap();
        assert_eq!(
            dict.get("CFBundleIdentifier")
                .and_then(PlistValue::as_string),
            Some("dev.herdr.mcp")
        );
        assert_eq!(
            dict.get("CFBundleExecutable")
                .and_then(PlistValue::as_string),
            Some("herdr-mcp")
        );
        assert_eq!(
            dict.get("LSUIElement").and_then(PlistValue::as_boolean),
            Some(true)
        );

        // Hermetic A -> B -> A continuity check with pinned identity and distinct binaries.
        let pinned = fake_identity("AA");
        let gen_a = work.0.join("genA").join(APP_BUNDLE_NAME);
        let gen_b = work.0.join("genB").join(APP_BUNDLE_NAME);
        let gen_a_again = work.0.join("genA2").join(APP_BUNDLE_NAME);
        for dir in [&gen_a, &gen_b, &gen_a_again] {
            fs::create_dir_all(dir.parent().unwrap()).unwrap();
        }
        build_app_bundle(Path::new("/usr/bin/true"), &gen_a, "1.5.0-genA").unwrap();
        build_app_bundle(Path::new("/usr/bin/false"), &gen_b, "1.5.0-genB").unwrap();
        build_app_bundle(Path::new("/usr/bin/true"), &gen_a_again, "1.5.0-genA").unwrap();

        fake_sign_bundle(&gen_a, &pinned);
        fake_sign_bundle(&gen_b, &pinned);
        fake_sign_bundle(&gen_a_again, &pinned);

        let verified_a = verify_app_bundle_with(
            &gen_a,
            &pinned,
            None,
            None,
            fake_verifier_for(pinned.clone()),
        )
        .unwrap();
        let verified_b = verify_app_bundle_with(
            &gen_b,
            &pinned,
            None,
            None,
            fake_verifier_for(pinned.clone()),
        )
        .unwrap();
        let verified_a2 = verify_app_bundle_with(
            &gen_a_again,
            &pinned,
            Some(&verified_a.manifest_sha256),
            Some(&verified_a.executable_sha256),
            fake_verifier_for(pinned.clone()),
        )
        .unwrap();

        assert_eq!(verified_a.bundle_id, "dev.herdr.mcp");
        assert!(
            verified_a
                .architectures
                .contains(&host_macho_arch().to_owned())
        );
        assert_ne!(verified_a.cdhash, verified_b.cdhash);
        assert_eq!(verified_a.cdhash, verified_a2.cdhash);
        assert_ne!(verified_a.manifest_sha256, verified_b.manifest_sha256);
        assert_eq!(verified_a.manifest_sha256, verified_a2.manifest_sha256);
        assert_eq!(
            identity_continuity(Some(&verified_a.identity), Some(&verified_b.identity)),
            IdentityContinuity::Same
        );
        assert_eq!(
            identity_continuity(Some(&verified_b.identity), Some(&verified_a2.identity)),
            IdentityContinuity::Same
        );
    }

    #[test]
    fn user_rejects_unsigned_foreign_wrong_id_dr_arch_missing_and_tampered_app_bundles() {
        let work = TempMaterial::new().unwrap();
        let pinned = fake_identity("AA");

        // 1. Unsigned bundle rejected by real codesign verify_app_bundle.
        let unsigned = work.0.join("unsigned").join(APP_BUNDLE_NAME);
        fs::create_dir_all(unsigned.parent().unwrap()).unwrap();
        build_app_bundle(Path::new("/usr/bin/true"), &unsigned, "1.5.0").unwrap();
        assert!(verify_app_bundle(&unsigned, &pinned, None, None).is_err());

        // 2. Ad-hoc signed bundle rejected by real codesign verify_app_bundle.
        let adhoc = work.0.join("adhoc").join(APP_BUNDLE_NAME);
        fs::create_dir_all(adhoc.parent().unwrap()).unwrap();
        build_app_bundle(Path::new("/usr/bin/true"), &adhoc, "1.5.0").unwrap();
        run(Command::new(CODESIGN)
            .args([
                "--force",
                "--sign",
                "-",
                "--identifier",
                APP_BUNDLE_IDENTIFIER,
            ])
            .arg(&adhoc))
        .unwrap();
        assert!(verify_app_bundle(&adhoc, &pinned, None, None).is_err());

        // 3. Foreign signer rejected.
        let foreign_bundle = work.0.join("foreign").join(APP_BUNDLE_NAME);
        fs::create_dir_all(foreign_bundle.parent().unwrap()).unwrap();
        build_app_bundle(Path::new("/usr/bin/true"), &foreign_bundle, "1.5.0").unwrap();
        let foreign = fake_identity("BB");
        fake_sign_bundle(&foreign_bundle, &foreign);
        assert!(
            verify_app_bundle_with(
                &foreign_bundle,
                &pinned,
                None,
                None,
                fake_verifier_for(foreign),
            )
            .is_err()
        );

        // 4. Wrong bundle ID (both Info.plist tamper and observed signature mismatch).
        let wrong_id = work.0.join("wrong_id").join(APP_BUNDLE_NAME);
        fs::create_dir_all(wrong_id.parent().unwrap()).unwrap();
        build_app_bundle(Path::new("/usr/bin/true"), &wrong_id, "1.5.0").unwrap();
        fake_sign_bundle(&wrong_id, &pinned);
        assert!(
            verify_app_bundle_with(&wrong_id, &pinned, None, None, |bundle, _| Ok(
                ObservedBundleSignature {
                    identifier: "com.evil.impostor".to_owned(),
                    executable: bundle_executable_path(bundle),
                    cdhash: "0".repeat(40),
                    designated_requirement: pinned.designated_requirement.clone(),
                    info_plist_bound: true,
                    sealed_resources: true,
                    adhoc: false,
                }
            ))
            .is_err()
        );
        let original_info = fs::read_to_string(bundle_info_plist_path(&wrong_id)).unwrap();
        fs::write(
            bundle_info_plist_path(&wrong_id),
            original_info.replace("dev.herdr.mcp", "com.evil.impostor"),
        )
        .unwrap();
        assert!(
            verify_app_bundle_with(
                &wrong_id,
                &pinned,
                None,
                None,
                fake_verifier_for(pinned.clone())
            )
            .is_err()
        );

        // 5. Wrong DR rejected.
        let wrong_dr = work.0.join("wrong_dr").join(APP_BUNDLE_NAME);
        fs::create_dir_all(wrong_dr.parent().unwrap()).unwrap();
        build_app_bundle(Path::new("/usr/bin/true"), &wrong_dr, "1.5.0").unwrap();
        fake_sign_bundle(&wrong_dr, &pinned);
        assert!(
            verify_app_bundle_with(&wrong_dr, &pinned, None, None, |bundle, _| Ok(
                ObservedBundleSignature {
                    identifier: APP_BUNDLE_IDENTIFIER.to_owned(),
                    executable: bundle_executable_path(bundle),
                    cdhash: "0".repeat(40),
                    designated_requirement: format!("identifier \"{APP_BUNDLE_IDENTIFIER}\""),
                    info_plist_bound: true,
                    sealed_resources: true,
                    adhoc: false,
                }
            ))
            .is_err()
        );

        // 6. Wrong Mach-O architecture (non-host single-arch Mach-O) and non-Mach-O rejected.
        let wrong_arch = work.0.join("wrong_arch").join(APP_BUNDLE_NAME);
        fs::create_dir_all(wrong_arch.parent().unwrap()).unwrap();
        build_app_bundle(Path::new("/usr/bin/true"), &wrong_arch, "1.5.0").unwrap();
        fake_sign_bundle(&wrong_arch, &pinned);
        let foreign_cputype = if host_macho_arch() == "arm64" {
            CPU_TYPE_X86_64
        } else {
            CPU_TYPE_ARM64
        };
        let mut macho_header = Vec::from(MACHO_MAGIC_64_LE);
        macho_header.extend_from_slice(&foreign_cputype.to_le_bytes());
        macho_header.extend_from_slice(&[0_u8; 24]);
        fs::write(bundle_executable_path(&wrong_arch), &macho_header).unwrap();
        assert!(
            verify_app_bundle_with(
                &wrong_arch,
                &pinned,
                None,
                None,
                fake_verifier_for(pinned.clone()),
            )
            .is_err()
        );
        fs::write(bundle_executable_path(&wrong_arch), b"#!/bin/sh\nexit 0\n").unwrap();
        assert!(
            verify_app_bundle_with(
                &wrong_arch,
                &pinned,
                None,
                None,
                fake_verifier_for(pinned.clone()),
            )
            .is_err()
        );

        // 7. Missing required bundle files rejected.
        let missing = work.0.join("missing").join(APP_BUNDLE_NAME);
        fs::create_dir_all(missing.parent().unwrap()).unwrap();
        build_app_bundle(Path::new("/usr/bin/true"), &missing, "1.5.0").unwrap();
        fake_sign_bundle(&missing, &pinned);
        fs::remove_file(bundle_code_resources_path(&missing)).unwrap();
        assert!(
            verify_app_bundle_with(
                &missing,
                &pinned,
                None,
                None,
                fake_verifier_for(pinned.clone())
            )
            .is_err()
        );
        fake_sign_bundle(&missing, &pinned);
        fs::remove_file(bundle_info_plist_path(&missing)).unwrap();
        assert!(
            verify_app_bundle_with(
                &missing,
                &pinned,
                None,
                None,
                fake_verifier_for(pinned.clone())
            )
            .is_err()
        );

        // 8. Tampering (manifest hash mismatch, symlink injection, quarantine xattr) rejected.
        let tampered = work.0.join("tampered").join(APP_BUNDLE_NAME);
        fs::create_dir_all(tampered.parent().unwrap()).unwrap();
        build_app_bundle(Path::new("/usr/bin/true"), &tampered, "1.5.0").unwrap();
        fake_sign_bundle(&tampered, &pinned);
        let expected = verify_app_bundle_with(
            &tampered,
            &pinned,
            None,
            None,
            fake_verifier_for(pinned.clone()),
        )
        .unwrap();
        fs::write(tampered.join("Contents").join("extra.txt"), b"tamper").unwrap();
        assert!(
            verify_app_bundle_with(
                &tampered,
                &pinned,
                Some(&expected.manifest_sha256),
                None,
                fake_verifier_for(pinned.clone()),
            )
            .is_err()
        );
        fs::remove_file(tampered.join("Contents").join("extra.txt")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", tampered.join("Contents").join("evil-link"))
            .unwrap();
        assert!(
            verify_app_bundle_with(
                &tampered,
                &pinned,
                None,
                None,
                fake_verifier_for(pinned.clone())
            )
            .is_err()
        );
        fs::remove_file(tampered.join("Contents").join("evil-link")).unwrap();

        let c_bundle = CString::new(tampered.as_os_str().as_bytes()).unwrap();
        let val = b"0081;00000000;Safari;";
        let rc = unsafe {
            libc::setxattr(
                c_bundle.as_ptr(),
                QUARANTINE_XATTR.as_ptr(),
                val.as_ptr().cast(),
                val.len(),
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        assert_eq!(rc, 0, "setting test quarantine xattr must succeed");
        assert!(
            verify_app_bundle_with(
                &tampered,
                &pinned,
                None,
                None,
                fake_verifier_for(pinned.clone())
            )
            .is_err()
        );
    }
}
