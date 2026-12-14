//! Local, read-only discovery of *default-path* terminal candidates (MP4a).
//!
//! Diagnostic only: candidates never enter `herdr_mcp.terminal.{list,search}`, are
//! never usable for `read`/`run`/`send`, and the projection carries no instance,
//! generation, reference, absolute path or capability. Paths come from the
//! runtime's own environment, never a caller's `$TMUX`/`REX_SERVER`.

use serde_json::{Value, json};
#[cfg(unix)]
use std::collections::BTreeMap;
#[cfg(unix)]
use std::path::{Path, PathBuf};

/// One absolute deadline for the whole Rex probe, teardown included.
#[cfg(target_os = "macos")]
const PROBE_BUDGET: std::time::Duration = std::time::Duration::from_millis(1000);

/// Unregistered default-path candidates. Without a readable config the answer is
/// empty: calling a registered endpoint an unregistered candidate is worse.
#[cfg(unix)]
pub(crate) fn project(admitted: Option<&crate::runtime_adapter::AdmittedBackendConfig>) -> Value {
    let Ok(config) = crate::terminal_router::load_config(admitted) else {
        return json!([]);
    };
    let registered = &config.terminals;
    let mut candidates: Vec<Value> = Vec::new();
    if let Some(path) = tmux_candidate_path()
        && let Some(fingerprint) = trusted_candidate(&path)
        && !is_registered(&registered.tmux, &path, fingerprint)
    {
        // Metadata only: no tmux command is sent, so the protocol stays
        // unverified instead of being inferred from a visible socket.
        candidates.push(entry("tmux", json!({"state": "unverified"})));
    }
    #[cfg(target_os = "macos")]
    if let Some(candidate) = rex_candidate(registered) {
        candidates.push(candidate);
    }
    Value::Array(candidates)
}

#[cfg(not(unix))]
pub(crate) fn project(_: Option<&crate::runtime_adapter::AdmittedBackendConfig>) -> Value {
    json!([])
}

/// One non-routable candidate entry.
#[cfg(unix)]
fn entry(kind: &str, protocol: Value) -> Value {
    json!({"kind": kind, "detected": true, "registered": false, "protocol": protocol})
}

/// `${TMUX_TMPDIR:-/tmp}/tmux-<euid>/default`. An empty or relative root is
/// treated as unset/refused (`${VAR:-default}` semantics; a relative root would
/// resolve against this process's cwd).
#[cfg(unix)]
fn tmux_candidate_path() -> Option<PathBuf> {
    let root = match std::env::var_os("TMUX_TMPDIR") {
        Some(value) if !value.is_empty() => {
            let path = PathBuf::from(value);
            if !path.is_absolute() {
                return None;
            }
            path
        }
        _ => PathBuf::from("/tmp"),
    };
    Some(
        root.join(format!("tmux-{}", unsafe { libc::geteuid() }))
            .join("default"),
    )
}

/// `~/Library/Application Support/rex/server.sock` of the runtime user. Rex
/// only documents a default path on macOS; other platforms stay off.
#[cfg(target_os = "macos")]
fn rex_candidate_path() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    if !home.is_absolute() {
        return None;
    }
    Some(home.join("Library/Application Support/rex/server.sock"))
}

/// Admission for an unregistered default-path socket. Every component of the
/// *original* path is walked from the root with `lstat`: only real directories
/// owned by this user or root, group/other-writable only when root-owned and
/// sticky. The one allowed symlink is the verified macOS `/tmp` → `/private/tmp`
/// alias, whose real target is checked like any other directory. Returns the
/// admitted fingerprint so the probe cannot silently accept a replaced inode.
#[cfg(unix)]
fn trusted_candidate(path: &Path) -> Option<crate::rex_terminal::SocketFingerprint> {
    let mut current = PathBuf::from("/");
    for component in path.parent()?.components() {
        match component {
            std::path::Component::RootDir => continue,
            std::path::Component::Normal(part) => current.push(part),
            // `.`/`..`/prefix components would make the walk ambiguous.
            _ => return None,
        }
        if current == Path::new(TRUSTED_TMP_ALIAS) && is_trusted_tmp_alias(&current) {
            current = PathBuf::from(TRUSTED_TMP_TARGET);
        }
        if !trusted_dir(&current) {
            return None;
        }
    }
    crate::rex_terminal::admit_socket(path, "candidate").ok()
}

/// The only symlink component a candidate path may contain.
#[cfg_attr(not(unix), allow(dead_code))]
const TRUSTED_TMP_ALIAS: &str = "/tmp";
#[cfg_attr(not(unix), allow(dead_code))]
const TRUSTED_TMP_TARGET: &str = "/private/tmp";

/// One directory component: a real directory owned by this user or root, written
/// by group/other only when root-owned and sticky.
#[cfg(unix)]
fn trusted_dir(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).is_ok_and(|metadata| {
        let uid = metadata.uid();
        metadata.is_dir()
            && (uid == 0 || uid == unsafe { libc::geteuid() })
            && (metadata.mode() & 0o022 == 0 || (uid == 0 && metadata.mode() & 0o1000 != 0))
    })
}

/// The link itself must be root-owned and point at `/private/tmp`.
#[cfg(target_os = "macos")]
fn is_trusted_tmp_alias(link: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(link).is_ok_and(|metadata| metadata.uid() == 0)
        && std::fs::read_link(link).is_ok_and(|target| {
            target == Path::new("private/tmp") || target == Path::new(TRUSTED_TMP_TARGET)
        })
}

#[cfg(all(unix, not(target_os = "macos")))]
fn is_trusted_tmp_alias(_: &Path) -> bool {
    false
}

/// Dedupe by spelling or by socket object: a registered endpoint may be spelled
/// differently or hard-linked, so the admitted `(dev, ino)` decides.
#[cfg(unix)]
fn is_registered(
    known: &BTreeMap<String, String>,
    path: &Path,
    admitted: crate::rex_terminal::SocketFingerprint,
) -> bool {
    use std::os::unix::fs::MetadataExt;
    known.values().any(|socket| {
        let registered = Path::new(socket);
        registered == path
            || std::fs::symlink_metadata(registered).is_ok_and(|metadata| {
                metadata.dev() == admitted.dev && metadata.ino() == admitted.ino
            })
    })
}

/// Exactly `hello`/`welcome` + `server.status` on its own thread and runtime (the
/// dispatcher is synchronous); every path drops the connection.
#[cfg(target_os = "macos")]
fn rex_candidate(registered: &crate::config::TerminalsConfig) -> Option<Value> {
    let path = rex_candidate_path()?;
    let fingerprint = trusted_candidate(&path)?;
    if is_registered(&registered.rex, &path, fingerprint) {
        return None;
    }
    let deadline = std::time::Instant::now() + PROBE_BUDGET;
    let outcome = std::thread::spawn(move || {
        crate::rex_terminal::probe_control_status(&path, deadline, fingerprint)
    })
    .join()
    .unwrap_or(Err("probe_thread_panicked"));
    let protocol = match outcome {
        Ok(revision) => json!({"state": "compatible", "revision": revision}),
        Err(kind) => {
            let (state, reason) = protocol_state(kind);
            json!({"state": state, "reason": reason})
        }
    };
    Some(entry("rex", protocol))
}

/// Fixed failure vocabulary (no raw error text): `unsupported` is reserved for an
/// explicit revision/protocol mismatch, everything unverifiable is `unavailable`.
#[cfg(target_os = "macos")]
fn protocol_state(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "revision_incompatible" => ("unsupported", "revision_out_of_range"),
        "endpoint_mismatch" => ("unavailable", "listener_mismatch"),
        "protocol_incomplete" => ("unavailable", "unverifiable"),
        "protocol_error" => ("unavailable", "protocol_mismatch"),
        "request_timeout" | "connection_lost" => ("unavailable", "no_response"),
        _ => ("unavailable", "socket_unavailable"),
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::test_env;
    use std::ffi::OsString;

    /// Isolated `HOME`/`TMUX_TMPDIR`/`XDG_CONFIG_HOME` with no caller-supplied
    /// `$TMUX`/`$REX_SERVER`, restored on drop. Call while holding
    /// [`test_env::lock`] and keep holding it until the fixture is gone.
    struct IsolatedEnv {
        previous: Vec<(&'static str, Option<OsString>)>,
    }

    impl IsolatedEnv {
        fn install(root: &Path) -> Self {
            let home = root.join("home");
            std::fs::create_dir_all(&home).expect("isolated home");
            let previous = [
                "HOME",
                "TMUX_TMPDIR",
                "XDG_CONFIG_HOME",
                "REX_SERVER",
                "TMUX",
            ]
            .into_iter()
            .map(|key| (key, std::env::var_os(key)))
            .collect::<Vec<_>>();
            unsafe {
                std::env::set_var("HOME", &home);
                std::env::set_var("TMUX_TMPDIR", root.join("tmux"));
                std::env::set_var("XDG_CONFIG_HOME", home.join(".config"));
                std::env::remove_var("REX_SERVER");
                std::env::remove_var("TMUX");
            }
            Self { previous }
        }
    }

    impl Drop for IsolatedEnv {
        fn drop(&mut self) {
            unsafe {
                for (key, value) in self.previous.drain(..) {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    /// user gets a bounded unavailable verdict | Given a Rex socket that
    /// accepts the connection but never replies | When the diagnostic runs |
    /// Then it reports unavailable inside the deadline, closes the connection
    /// and never opens a second one.
    #[test]
    fn user_gets_unavailable_for_silent_rex_candidate() {
        // The resolved Rex socket lands under `root/home`, and macOS spends 49
        // of the 100 `SUN_LEN` bytes on `env::temp_dir()` alone.
        let root = crate::test_env::short_socket_base()
            .join(format!("mp4a-silent-{}", std::process::id()));
        let _root_guard = test_env::TempUnixSocketGuard::dir(&root);
        let _lock = test_env::lock();
        let _env = IsolatedEnv::install(&root);

        let rex_socket = rex_candidate_path().expect("rex candidate path");
        std::fs::create_dir_all(rex_socket.parent().expect("rex parent")).expect("rex dir");
        let listener =
            std::os::unix::net::UnixListener::bind(&rex_socket).expect("bind silent rex socket");
        listener
            .set_nonblocking(true)
            .expect("non-blocking listener");

        // Bounded acceptance: a regression that never dials fails instead of
        // hanging, and the listener stays open across the probe so a retry would
        // queue a second connection.
        let peer = std::thread::spawn(move || {
            let accept_by = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break Some(stream),
                    Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() > accept_by {
                            break None;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break None,
                }
            };
            let Some(stream) = stream else {
                return (false, false);
            };
            let mut byte = [0u8; 64];
            let close_by = std::time::Instant::now() + std::time::Duration::from_secs(2);
            let closed = loop {
                match std::io::Read::read(&mut &stream, &mut byte) {
                    // The probe's upgrade request is drained first, then EOF.
                    Ok(0) => break true,
                    Ok(_) => continue,
                    Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() > close_by {
                            break false;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break false,
                }
            };
            let single = matches!(
                listener.accept(),
                Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock
            );
            (closed, single)
        });

        let started = std::time::Instant::now();
        let candidates = project(None);
        let elapsed = started.elapsed();
        let (closed, single) = peer.join().expect("peer thread");

        assert_eq!(
            candidates,
            json!([{
                "kind": "rex",
                "detected": true,
                "registered": false,
                "protocol": {"state": "unavailable", "reason": "no_response"},
            }]),
            "a silent peer must narrow to a fixed unavailable reason"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(1600),
            "the probe must respect its deadline: {elapsed:?}"
        );
        assert!(
            closed,
            "the probe must close its connection (peer sees EOF)"
        );
        assert!(
            single,
            "exactly one connection: no retry and no fallback may be attempted"
        );
    }
}
