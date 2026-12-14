use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

static LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// The thread that currently owns [`LOCK`], recorded by the guard that took it
/// and cleared by that guard's `Drop`. Ownership is the serialization
/// credential; a busy mutex is not (see [`lock_is_owned_by_current_thread`]).
static LOCK_OWNER: OnceLock<Mutex<Option<LockOwner>>> = OnceLock::new();

/// Distinguishes two sequential holders on the same thread.
static NEXT_GUARD_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Eq, PartialEq)]
struct LockOwner {
    thread: std::thread::ThreadId,
    guard: u64,
}

/// The crate-wide test serialization guard.
///
/// Holding it is the only way to be the recorded owner of [`LOCK`], so code
/// under test can require explicit ownership instead of guessing from a busy
/// mutex (Codex 7333351788 blocking 2). Dropping it clears the ownership
/// record before releasing the mutex, so a later holder is never mistaken for
/// this one and a panicking test cannot leave a stale owner behind.
pub(crate) struct TestEnvGuard {
    guard: Option<MutexGuard<'static, ()>>,
    owner: LockOwner,
}

impl Drop for TestEnvGuard {
    fn drop(&mut self) {
        let record = LOCK_OWNER.get_or_init(|| Mutex::new(None));
        {
            let mut owner = record
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Only ever clear our own record: a newer holder has a newer token.
            if *owner == Some(self.owner) {
                *owner = None;
            }
        }
        // Release the mutex last, so no window exists in which the mutex looks
        // held by a thread whose record is already cleared.
        drop(self.guard.take());
    }
}

/// Serialize tests that mutate process-global environment variables.
///
/// Rust's test harness runs modules concurrently inside one process. Every test
/// that calls `std::env::set_var` or `remove_var` must hold this crate-wide
/// guard for the complete mutation/restore window. The same guard is what makes
/// a whole-cache clear legitimate: see `lock_is_owned_by_current_thread`.
/// A blocking worker of that same test adopts the guard token; see
/// `lock_is_owned_by_current_test`.
pub(crate) fn lock() -> TestEnvGuard {
    let guard = LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // A poisoned mutex only means an earlier holder panicked; that holder's
    // unwinding `Drop` cleared the ownership record, so recording here is a
    // genuine hand-off rather than an inherited claim.
    let owner = LockOwner {
        thread: std::thread::current().id(),
        guard: NEXT_GUARD_ID.fetch_add(1, Ordering::Relaxed),
    };
    let record = LOCK_OWNER.get_or_init(|| Mutex::new(None));
    *record
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(owner);
    TestEnvGuard {
        guard: Some(guard),
        owner,
    }
}

fn recorded_owner() -> Option<LockOwner> {
    let record = LOCK_OWNER.get()?;
    *record
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Whether the CALLING thread owns [`lock`].
///
/// `try_lock().is_err()` was not evidence of ownership: it is also true while
/// another thread holds the mutex and while the mutex is poisoned with nobody
/// holding it, so an unguarded whole-cache clear could pass and then drop the
/// entries of the test that really was serializing (Codex 7333351788 blocking
/// 2). Only the recorded owner proves it. A raw second thread is never the
/// owner. Work that the owning test moves onto a Tokio blocking worker must
/// carry `LockToken` instead; see `lock_is_owned_by_current_test`.
pub(crate) fn lock_is_owned_by_current_thread() -> bool {
    recorded_owner().is_some_and(|owner| owner.thread == std::thread::current().id())
}

/// Guard id of the test that currently holds [`lock`], readable only on that
/// test's thread or on a worker that already adopted the same id.
///
/// Call this on the owning thread (or an already-adopted worker) and pass the
/// token into the closure that runs off-thread. A busy mutex still does not
/// mint a token for a stranger.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LockToken {
    guard: u64,
}

#[cfg(test)]
std::thread_local! {
    static ADOPTED_GUARD: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn lock_token_if_owned() -> Option<LockToken> {
    let owner = recorded_owner()?;
    let on_owner_thread = owner.thread == std::thread::current().id();
    let adopted = ADOPTED_GUARD.with(|cell| cell.get()) == Some(owner.guard);
    if on_owner_thread || adopted {
        Some(LockToken { guard: owner.guard })
    } else {
        None
    }
}

/// Makes this thread count as the test that holds [`lock`], for the returned
/// guard's lifetime, when `token` still names that live holder.
///
/// A missing token, a token from a dropped holder, or a token from an earlier
/// holder adopts nothing. Dropping the result restores whatever this thread
/// had adopted before, including "nothing".
#[cfg(test)]
pub(crate) struct AdoptedLock {
    previous: Option<u64>,
}

#[cfg(test)]
impl Drop for AdoptedLock {
    fn drop(&mut self) {
        ADOPTED_GUARD.with(|cell| cell.set(self.previous));
    }
}

#[cfg(test)]
pub(crate) fn adopt_lock_token(token: Option<LockToken>) -> Option<AdoptedLock> {
    let token = token?;
    let owner = recorded_owner()?;
    if owner.guard != token.guard {
        return None;
    }
    let previous = ADOPTED_GUARD.with(|cell| cell.replace(Some(token.guard)));
    Some(AdoptedLock { previous })
}

/// Whether this thread is the test that holds [`lock`], or a worker that
/// adopted that test's live `LockToken`.
///
/// False when nobody holds the lock, when a different test holds it, and when
/// this thread never received the token. A busy mutex alone is still not
/// ownership.
#[cfg(test)]
pub(crate) fn lock_is_owned_by_current_test() -> bool {
    lock_token_if_owned().is_some()
}

/// Hold [`lock`] for a call that resolves state from process env, unless this
/// test already holds it. Env-mutating tests only ever change env under the
/// lock, so a reader holding it sees one consistent environment for its whole
/// call instead of another test's temporary HOME or state dir.
#[cfg(all(test, unix))]
pub(crate) fn lock_unless_owned() -> Option<TestEnvGuard> {
    (!lock_is_owned_by_current_test()).then(lock)
}

/// #936: the backend a default test runtime admitted at startup.
///
/// Test routers carry this unless the test explicitly adopts another backend,
/// so an unrelated test's env window cannot silently change a router's pin.
pub(crate) fn tui_backend_selection() -> crate::runtime_adapter::RuntimeBackendSelection {
    crate::runtime_adapter::RuntimeBackendSelection {
        backend: crate::runtime_adapter::RuntimeBackend::Tui,
        source: "test",
        herdr_core_socket: None,
    }
}

/// #936: the selection a fresh runtime process would admit from the ambient
/// env/config, for tests that adopt a non-default backend. Call it while
/// holding [`lock`], because only the env-mutating tests change the selection.
/// A failed read stays a failure; it must not invent a TUI pin.
pub(crate) fn admitted_backend_selection() -> crate::runtime_adapter::RuntimeBackendSelection {
    crate::runtime_adapter::resolve_process_backend_selection()
        .expect("test runtime backend selection")
}

/// #768: the admission inputs a default router fixture pins.
///
/// The fixture writes its own `tui` config under its temp root and pins that
/// path, so a concurrent test's `HERDR_MCP_CONFIG_DIR` or backend mutation
/// cannot redirect this router's drift check.
pub(crate) fn pinned_tui_admission(root: &Path) -> crate::runtime_adapter::AdmittedBackendConfig {
    let config_file = root.join("config.json");
    std::fs::create_dir_all(root).expect("fixture config dir");
    std::fs::write(&config_file, br#"{"runtime":{"backend":"tui"}}"#).expect("fixture config");
    crate::runtime_adapter::AdmittedBackendConfig::from_parts(
        config_file,
        crate::instance::InstanceId::default_instance(),
        crate::runtime_adapter::EnvOverrides::default(),
    )
}

/// #768: the admission inputs for a test that deliberately adopts the backend
/// its own env window selects. Call it while holding [`lock`].
pub(crate) fn ambient_admission() -> crate::runtime_adapter::AdmittedBackendConfig {
    let paths = crate::paths::RuntimePaths::discover().expect("test runtime paths");
    crate::runtime_adapter::AdmittedBackendConfig::capture(&paths)
        .expect("test admitted backend config")
}

/// Points process admission at a TUI config under `dir` until dropped.
///
/// Direct `tools/call` tests pin [`tui_backend_selection`] and must resolve
/// the same backend. Restoring on drop keeps a later test from observing this
/// config, including when an assertion fails. Hold [`lock`] across the guard.
pub(crate) struct TuiConfigGuard {
    previous_config_dir: Option<OsString>,
    previous_backend: Option<OsString>,
}

impl TuiConfigGuard {
    pub(crate) fn install(dir: &Path) -> Self {
        let previous_config_dir = std::env::var_os("HERDR_MCP_CONFIG_DIR");
        let previous_backend = std::env::var_os("HERDR_MCP_RUNTIME_BACKEND");
        let config_dir = dir.join("config");
        std::fs::create_dir_all(&config_dir).expect("tui config dir");
        std::fs::write(
            config_dir.join("config.json"),
            br#"{"runtime":{"backend":"tui"}}"#,
        )
        .expect("tui config");
        unsafe {
            std::env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
            std::env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
        }
        Self {
            previous_config_dir,
            previous_backend,
        }
    }
}

impl Drop for TuiConfigGuard {
    fn drop(&mut self) {
        unsafe {
            match self.previous_config_dir.take() {
                Some(value) => std::env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => std::env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
            match self.previous_backend.take() {
                Some(value) => std::env::set_var("HERDR_MCP_RUNTIME_BACKEND", value),
                None => std::env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
            }
        }
    }
}

static READONLY_DECLARATION: OnceLock<Mutex<Option<ReadonlyDeclaration>>> = OnceLock::new();

#[derive(Clone, Copy)]
struct ReadonlyDeclaration {
    readonly: bool,
    owner: u64,
}

/// Declares `HERDR_MCP_READONLY` for the calling test only.
///
/// The variable is process-wide state, so a test that sets it also turns every
/// test running beside it into `readonly_mode` (CI:
/// `hm::tests::hm_cross_device_edge_write_main_path_run_send_keys_delivered`
/// failed with `code: "readonly_mode"`). Declare the gate here instead:
/// `mutation::readonly_mode` honours a declaration only on the declaring test's
/// own threads. Hold [`lock`] across the guard so the declaration also reaches
/// workers that adopted the owner's token.
pub(crate) struct ReadonlyGuard {
    previous: Option<Option<ReadonlyDeclaration>>,
    previous_thread: Option<bool>,
}

impl Drop for ReadonlyGuard {
    fn drop(&mut self) {
        THREAD_READONLY.with(|slot| slot.set(self.previous_thread));
        if let Some(previous) = self.previous {
            *declaration_slot() = previous;
        }
    }
}

std::thread_local! {
    /// A declaration that stays readable on the declaring thread even when a
    /// multi-threaded test runtime polls the work on another worker.
    static THREAD_READONLY: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn readonly(readonly: bool) -> ReadonlyGuard {
    // A declaration is always readable on the declaring thread. Owning the
    // crate-wide env guard additionally reaches workers that adopted the owner's
    // token; a multi-threaded test runtime may poll the declaring code on a
    // worker that never became the owner, so ownership stays optional.
    let previous = lock_token_if_owned().map(|token| {
        declaration_slot().replace(ReadonlyDeclaration {
            readonly,
            owner: token.guard,
        })
    });
    let previous_thread = THREAD_READONLY.with(|slot| slot.replace(Some(readonly)));
    ReadonlyGuard {
        previous,
        previous_thread,
    }
}

/// The declaration the calling test made, if any.
///
/// A concurrent test's declaration is invisible: a declaration is readable on
/// the declaring thread, on the recorded owner of [`lock`], and on a worker that
/// adopted that owner's token — never on a stranger's thread.
pub(crate) fn readonly_declaration() -> Option<bool> {
    if let Some(readonly) = THREAD_READONLY.with(|slot| slot.get()) {
        return Some(readonly);
    }
    let declared = (*declaration_slot())?;
    let token = lock_token_if_owned()?;
    (token.guard == declared.owner).then_some(declared.readonly)
}

fn declaration_slot() -> MutexGuard<'static, Option<ReadonlyDeclaration>> {
    READONLY_DECLARATION
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Carries a declaration onto a thread the declaring test started, so a
/// fixture that moves its work off-thread still observes its own gate.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) struct AdoptedReadonly {
    previous: Option<bool>,
}

impl Drop for AdoptedReadonly {
    fn drop(&mut self) {
        THREAD_READONLY.with(|slot| slot.set(self.previous));
    }
}

#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn adopt_readonly(readonly: Option<bool>) -> Option<AdoptedReadonly> {
    let readonly = readonly?;
    let previous = THREAD_READONLY.with(|slot| slot.replace(Some(readonly)));
    Some(AdoptedReadonly { previous })
}

static WRITE_ROOTS_DECLARATION: OnceLock<Mutex<Option<WriteRootsDeclaration>>> = OnceLock::new();

#[derive(Clone)]
struct WriteRootsDeclaration {
    roots: Vec<std::path::PathBuf>,
    owner: u64,
}

/// Declares `HERDR_MCP_WRITE_ROOTS` for the calling test only, avoiding process-env races.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) struct WriteRootsGuard {
    previous: Option<Option<WriteRootsDeclaration>>,
    previous_thread: Option<Vec<std::path::PathBuf>>,
}

impl Drop for WriteRootsGuard {
    fn drop(&mut self) {
        THREAD_WRITE_ROOTS.with(|slot| {
            *slot.borrow_mut() = self.previous_thread.take();
        });
        if let Some(previous) = self.previous.take() {
            *write_roots_slot() = previous;
        }
    }
}

std::thread_local! {
    static THREAD_WRITE_ROOTS: std::cell::RefCell<Option<Vec<std::path::PathBuf>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn write_roots(roots: Vec<std::path::PathBuf>) -> WriteRootsGuard {
    let previous = lock_token_if_owned().map(|token| {
        write_roots_slot().replace(WriteRootsDeclaration {
            roots: roots.clone(),
            owner: token.guard,
        })
    });
    let previous_thread = THREAD_WRITE_ROOTS.with(|slot| slot.borrow_mut().replace(roots));
    WriteRootsGuard {
        previous,
        previous_thread,
    }
}

pub(crate) fn write_roots_declaration() -> Option<Vec<std::path::PathBuf>> {
    if let Some(roots) = THREAD_WRITE_ROOTS.with(|slot| slot.borrow().clone()) {
        return Some(roots);
    }
    let declared = write_roots_slot().clone()?;
    let token = lock_token_if_owned()?;
    (token.guard == declared.owner).then_some(declared.roots)
}

fn write_roots_slot() -> MutexGuard<'static, Option<WriteRootsDeclaration>> {
    WRITE_ROOTS_DECLARATION
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// #1007: cleanup guard for Unix socket files that tests bind under
/// `env::temp_dir()` or `/tmp` to stay below `SUN_LEN`.
///
/// `Drop` removes the socket file, ignoring `NotFound` so tests that already
/// unlink the socket themselves keep passing. `dir` removes a directory the
/// test created only to hold a short socket path.
pub(crate) struct TempUnixSocketGuard {
    path: std::path::PathBuf,
    remove_dir: bool,
}

impl TempUnixSocketGuard {
    /// Guard a socket file: `Drop` runs `fs::remove_file`, ignoring `NotFound`.
    pub(crate) fn file(path: impl Into<std::path::PathBuf>) -> Self {
        let path = path.into();
        // Static SUN_LEN guard: a socket path that fits nowhere fails only
        // on the platform whose temp root is long (macOS), so assert the
        // budget here instead of discovering it on one developer machine.
        #[cfg(unix)]
        assert!(
            path.as_os_str().len() <= 100,
            "test unix socket path exceeds the SUN_LEN budget: {}",
            path.display()
        );
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        Self {
            path,
            remove_dir: false,
        }
    }

    /// Guard a directory created solely for socket files: `Drop` runs
    /// `fs::remove_dir_all`, ignoring `NotFound`.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn dir(path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            path: path.into(),
            remove_dir: true,
        }
    }
}

impl Drop for TempUnixSocketGuard {
    fn drop(&mut self) {
        let result = if self.remove_dir {
            std::fs::remove_dir_all(&self.path)
        } else {
            std::fs::remove_file(&self.path)
        };
        if let Err(error) = result {
            // `NotFound` is fine (the test may have cleaned up itself); every
            // other removal failure stays non-fatal so teardown never masks
            // the real assertion that failed first.
            let _ = error;
        }
    }
}

#[cfg(unix)]
static ARMED_TMUX_WATCHDOGS: OnceLock<
    Mutex<std::collections::HashMap<std::path::PathBuf, (String, u32)>>,
> = OnceLock::new();

#[cfg(unix)]
const TMUX_WATCHDOG_CMD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(unix)]
fn escape_for_tmux_run_shell_single_quoted(raw: &str) -> String {
    // POSIX single-quote escaping, plus `#` -> `##` because `tmux run-shell`
    // performs format expansion on the command string before passing it to `/bin/sh`.
    let posix_quoted = format!("'{}'", raw.replace('\'', "'\\''"));
    posix_quoted.replace('#', "##")
}

#[cfg(unix)]
fn build_tmux_watchdog_command(
    tmux_bin: &Path,
    socket: &Path,
    server_pid: u32,
    server_gen: &str,
    owner_pid: u32,
) -> String {
    let tmux_q = escape_for_tmux_run_shell_single_quoted(&tmux_bin.to_string_lossy());
    let sock_q = escape_for_tmux_run_shell_single_quoted(&socket.to_string_lossy());
    format!(
        "exec >/dev/null 2>&1; unset TMUX TMUX_PANE; while kill -0 {owner_pid} 2>/dev/null; do kill -0 {server_pid} 2>/dev/null || exit 0; sleep 0.2 2>/dev/null || sleep 1; done; cur=$({tmux_q} -N -S {sock_q} display-message -p '##{{pid}}_##{{start_time}}' 2>/dev/null); if [ \"$cur\" = \"{server_gen}\" ]; then {tmux_q} -N -S {sock_q} kill-server >/dev/null 2>&1 || true; fi; exit 0"
    )
}

/// Arms a detached watchdog inside the tmux server running at `socket` so that
/// if the current test process disappears abruptly (SIGKILL / timeout / Ctrl-C)
/// without running `Drop`, the tmux server and its panes terminate on their own.
#[cfg(unix)]
pub(crate) fn ensure_tmux_server_watchdog(tmux_bin: &Path, socket: &Path) -> Result<(), String> {
    ensure_tmux_server_watchdog_for_pid(tmux_bin, socket, std::process::id())
}

/// Arms a detached watchdog inside the tmux server running at `socket` watching
/// `owner_pid`. Exposed separately for tests that simulate an abruptly killed
/// owning process.
#[cfg(unix)]
pub(crate) fn ensure_tmux_server_watchdog_for_pid(
    tmux_bin: &Path,
    socket: &Path,
    owner_pid: u32,
) -> Result<(), String> {
    let mut probe_cmd = std::process::Command::new(tmux_bin);
    probe_cmd.env_remove("TMUX").env_remove("TMUX_PANE");
    probe_cmd
        .arg("-N")
        .arg("-S")
        .arg(socket)
        .arg("display-message")
        .arg("-p")
        .arg("#{pid}_#{start_time}");
    let probe_out =
        crate::child_process::run_bounded_output(&mut probe_cmd, TMUX_WATCHDOG_CMD_TIMEOUT, 4096)
            .map_err(|e| format!("spawn tmux generation probe failed: {e}"))?
            .ok_or_else(|| {
                format!(
                    "tmux generation probe timed out after {}s",
                    TMUX_WATCHDOG_CMD_TIMEOUT.as_secs()
                )
            })?;
    if !probe_out.status.success() {
        return Err(format!(
            "tmux generation probe failed: {}",
            String::from_utf8_lossy(&probe_out.stderr).trim()
        ));
    }
    let server_gen = String::from_utf8_lossy(&probe_out.stdout).trim().to_owned();
    let (pid_str, start_str) = server_gen
        .split_once('_')
        .ok_or_else(|| format!("unexpected tmux server generation '{server_gen}'"))?;
    let server_pid: u32 = pid_str
        .parse()
        .map_err(|e| format!("invalid tmux server pid '{pid_str}': {e}"))?;
    if start_str.is_empty() || !start_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid tmux server start_time in '{server_gen}'"));
    }

    let armed = ARMED_TMUX_WATCHDOGS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    {
        let map = armed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if map.get(socket) == Some(&(server_gen.clone(), owner_pid)) {
            return Ok(());
        }
    }

    let script = build_tmux_watchdog_command(tmux_bin, socket, server_pid, &server_gen, owner_pid);
    let mut arm_cmd = std::process::Command::new(tmux_bin);
    arm_cmd.env_remove("TMUX").env_remove("TMUX_PANE");
    arm_cmd
        .arg("-N")
        .arg("-S")
        .arg(socket)
        .arg("run-shell")
        .arg("-b")
        .arg(&script);
    let arm_out = crate::child_process::run_bounded_output(
        &mut arm_cmd,
        TMUX_WATCHDOG_CMD_TIMEOUT,
        16 * 1024,
    )
    .map_err(|e| format!("spawn tmux run-shell watchdog failed: {e}"))?
    .ok_or_else(|| {
        format!(
            "tmux run-shell watchdog timed out after {}s",
            TMUX_WATCHDOG_CMD_TIMEOUT.as_secs()
        )
    })?;
    if !arm_out.status.success() {
        return Err(format!(
            "tmux run-shell watchdog failed: {}",
            String::from_utf8_lossy(&arm_out.stderr).trim()
        ));
    }

    let mut map = armed
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    map.insert(socket.to_path_buf(), (server_gen, owner_pid));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::TempUnixSocketGuard;
    use std::path::{Path, PathBuf};

    /// user operator | Given one test thread holds the crate-wide env guard |
    /// When a second thread asks whether IT owns the serialization | Then it
    /// does not, even though the mutex is busy — only the recorded owner
    /// proves ownership (Codex 7333351788 blocking 2).
    #[test]
    fn user_second_thread_never_owns_a_busy_env_lock() {
        let guard = super::lock();
        assert!(
            super::lock_is_owned_by_current_thread(),
            "the thread holding the guard owns the serialization"
        );
        assert!(
            !std::thread::spawn(super::lock_is_owned_by_current_thread)
                .join()
                .unwrap(),
            "a busy mutex held by another thread is not ownership"
        );
        drop(guard);
        assert!(
            !super::lock_is_owned_by_current_thread(),
            "a dropped guard is not ownership"
        );
        let next = super::lock();
        assert!(
            super::lock_is_owned_by_current_thread(),
            "the next holder owns the serialization"
        );
        drop(next);
    }

    /// user operator | Given one test holds the env guard | When a blocking
    /// worker adopts that guard's token | Then the worker counts as the same
    /// test, a thread without the token does not, and a stale token dies with
    /// the guard even if a later test holds the mutex.
    #[test]
    fn user_blocking_worker_adopts_only_the_holding_tests_lock() {
        let guard = super::lock();
        assert!(super::lock_is_owned_by_current_test());
        let token = super::lock_token_if_owned();
        assert!(
            std::thread::spawn(move || {
                let _adopted = super::adopt_lock_token(token);
                super::lock_is_owned_by_current_test() && !super::lock_is_owned_by_current_thread()
            })
            .join()
            .unwrap(),
            "the holding test's worker must count, without becoming the owner thread"
        );
        assert!(
            !std::thread::spawn(super::lock_is_owned_by_current_test)
                .join()
                .unwrap(),
            "a thread that never received the token must not inherit a busy mutex"
        );
        drop(guard);
        assert!(
            !std::thread::spawn(move || {
                super::adopt_lock_token(token).is_some() || super::lock_is_owned_by_current_test()
            })
            .join()
            .unwrap(),
            "a dropped guard must not leave a usable token"
        );
        let next = super::lock();
        assert_ne!(token, super::lock_token_if_owned());
        assert!(
            !std::thread::spawn(move || {
                let _adopted = super::adopt_lock_token(token);
                super::lock_is_owned_by_current_test()
            })
            .join()
            .unwrap(),
            "a previous holder's token must not authorize the next test"
        );
        drop(next);
    }

    /// user operator | Given the crate-wide env mutex was poisoned by a
    /// panicking holder and nobody holds it | When ownership is asked for |
    /// Then it reads as unowned instead of "held" (Codex 7333351788 blocking
    /// 2).
    #[test]
    fn user_poisoned_env_lock_is_not_ownership() {
        let poisoned = std::panic::catch_unwind(|| {
            let _guard = super::lock();
            panic!("simulated holder panic");
        });
        assert!(poisoned.is_err(), "the simulated panic must propagate");
        assert!(
            !super::lock_is_owned_by_current_thread(),
            "a poisoned mutex with no holder must not read as owned"
        );
        // Recovery stays available and is owned, so the poison cannot leak
        // into an unowned clear either.
        let guard = super::lock();
        assert!(super::lock_is_owned_by_current_thread());
        drop(guard);
    }

    /// user another test's env window | Given a sibling test holds the env
    /// guard and sets `HERDR_MCP_READONLY=1` | When this test reads the mutation
    /// gate | Then the gate stays open, and only a declaration this test made
    /// itself can close it.
    ///
    /// This is the CI flake: one test's env window turned a concurrent write
    /// test into `code: "readonly_mode"`.
    #[test]
    fn user_readonly_gate_ignores_another_tests_process_env_window() {
        let (window_open, window_ready) = std::sync::mpsc::channel();
        let (check_done, checked) = std::sync::mpsc::channel();
        let sibling = std::thread::spawn(move || {
            let guard = super::lock();
            let previous = std::env::var_os("HERDR_MCP_READONLY");
            unsafe { std::env::set_var("HERDR_MCP_READONLY", "1") };
            window_open.send(()).unwrap();
            checked.recv().unwrap();
            unsafe {
                match previous {
                    Some(value) => std::env::set_var("HERDR_MCP_READONLY", value),
                    None => std::env::remove_var("HERDR_MCP_READONLY"),
                }
            }
            drop(guard);
        });
        window_ready.recv().unwrap();
        let observed = crate::mutation::readonly_mode();
        check_done.send(()).unwrap();
        sibling.join().unwrap();
        assert!(
            !observed,
            "another test's env window must not close this test's gate"
        );

        let guard = super::lock();
        let declared = super::readonly(true);
        assert!(
            crate::mutation::readonly_mode(),
            "a test's own declaration must close its gate"
        );
        assert!(
            !std::thread::spawn(crate::mutation::readonly_mode)
                .join()
                .unwrap(),
            "a stranger thread must not observe this test's declaration"
        );
        drop(declared);
        assert!(!crate::mutation::readonly_mode());
        drop(guard);
    }

    fn short_temp_path(name: &str) -> PathBuf {
        // `/tmp` keeps sockets below SUN_LEN, exactly like the real fixtures.
        let dir = std::env::temp_dir();
        let _ = std::fs::create_dir_all(&dir);
        dir.join(format!(
            "herdr-guard-{}-{}-{name}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ))
    }

    /// user keeps /tmp clean through a failing test | Given a bound socket file
    /// guarded by `TempUnixSocketGuard` | When the owning test panics | Then the
    /// socket is removed during unwind instead of being left behind (#1007).
    #[test]
    fn user_keeps_tmp_clean_when_a_test_panics() {
        let socket = short_temp_path("panic");
        std::fs::write(&socket, b"").unwrap();
        let guard = TempUnixSocketGuard::file(&socket);

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = guard;
            assert!(socket.exists(), "the socket must exist before the panic");
            panic!("simulated test failure");
        }));
        assert!(outcome.is_err(), "the simulated panic must propagate");
        assert!(
            !socket.exists(),
            "Drop must remove the socket while unwinding a failed test"
        );
    }

    /// user keeps foreign sockets | Given a guarded socket next to an unrelated
    /// socket | When the guard is dropped | Then only the guarded file is
    /// removed, so a test can never delete another process's socket (#1007).
    #[test]
    fn user_keeps_foreign_sockets_untouched() {
        let owned = short_temp_path("owned");
        let foreign = short_temp_path("foreign");
        std::fs::write(&owned, b"").unwrap();
        std::fs::write(&foreign, b"").unwrap();
        {
            let _guard = TempUnixSocketGuard::file(&owned);
        }
        assert!(!owned.exists(), "the guarded socket is removed");
        assert!(foreign.exists(), "an unrelated socket must survive");
        let _ = std::fs::remove_file(&foreign);
    }

    /// user cannot add an unguarded /tmp socket fixture | Given every function
    /// in the crate that binds a Unix socket under `/tmp` or `temp_dir()` |
    /// When the fixture audit runs | Then each one owns a `TempUnixSocketGuard`
    /// (#1007).
    #[test]
    fn user_cannot_add_unguarded_tmp_socket_fixtures() {
        let unguarded = audit_tmp_socket_fixtures();
        assert!(
            unguarded.is_empty(),
            "these fixtures bind a /tmp socket without a TempUnixSocketGuard: {unguarded:?}"
        );
    }

    /// user cannot regress the audit itself | Given synthetic fixtures covering
    /// the shapes the audit must catch | When the audit runs on each one | Then
    /// direct binds, `temp_dir()`-built paths, helper-based binds, nested-module
    /// indentation and the path-only opt-out all behave as documented (#1007).
    #[test]
    fn user_keeps_the_socket_fixture_audit_honest() {
        // Literal /tmp path, direct bind, no guard -> flagged.
        let flagged = audit_source(
            "literal.rs",
            "mod tests {\n    #[test]\n    fn fixture() {\n        let s = PathBuf::from(format!(\"/tmp/herdr-x-{}.sock\", 1));\n        UnixListener::bind(&s).unwrap();\n    }\n}\n",
        );
        assert_eq!(flagged.len(), 1, "{flagged:?}");

        // temp_dir()-built path, direct bind, guarded -> clean.
        let clean = audit_source(
            "tempdir.rs",
            "mod tests {\n    #[test]\n    fn fixture() {\n        let s = std::env::temp_dir().join(format!(\"herdr-y-{}.sock\", 1));\n        let _g = crate::test_env::TempUnixSocketGuard::file(&s);\n        UnixListener::bind(&s).unwrap();\n    }\n}\n",
        );
        assert!(clean.is_empty(), "{clean:?}");

        // temp_dir()-built path, direct bind, unguarded -> flagged.
        let flagged_tempdir = audit_source(
            "tempdir-unguarded.rs",
            "mod tests {\n    #[test]\n    fn fixture() {\n        let s = std::env::temp_dir().join(format!(\"herdr-z-{}.sock\", 1));\n        UnixListener::bind(&s).unwrap();\n    }\n}\n",
        );
        assert_eq!(flagged_tempdir.len(), 1, "{flagged_tempdir:?}");

        // Bind through a same-file helper, unguarded caller -> flagged.
        let flagged_helper = audit_source(
            "helper.rs",
            "mod tests {\n    fn spawn_fixture(path: &std::path::Path) {\n        std::os::unix::net::UnixListener::bind(path).unwrap();\n    }\n\n    #[test]\n    fn fixture() {\n        let s = PathBuf::from(format!(\"/tmp/herdr-h-{}.sock\", 1));\n        spawn_fixture(&s);\n    }\n}\n",
        );
        assert_eq!(flagged_helper.len(), 1, "{flagged_helper:?}");

        // The same helper-based fixture with a guard -> clean.
        let clean_helper = audit_source(
            "helper-guarded.rs",
            "mod tests {\n    fn spawn_fixture(path: &std::path::Path) {\n        std::os::unix::net::UnixListener::bind(path).unwrap();\n    }\n\n    #[test]\n    fn fixture() {\n        let s = PathBuf::from(format!(\"/tmp/herdr-hg-{}.sock\", 1));\n        let _g = crate::test_env::TempUnixSocketGuard::file(&s);\n        spawn_fixture(&s);\n    }\n}\n",
        );
        assert!(clean_helper.is_empty(), "{clean_helper:?}");

        // A same-file path helper + direct bind: the caller's body carries
        // neither `temp_dir()` nor `.sock`, so the helper itself must be
        // recognised (unguarded -> flagged, guarded -> clean).
        let helper_path_source = |guard: &str| {
            format!(
                "mod tests {{\n    fn peer_socket_path(tag: &str) -> PathBuf {{\n        std::env::temp_dir().join(format!(\"herdr-peer-{{tag}}-{{}}.sock\", 1))\n    }}\n\n    #[test]\n    fn fixture() {{\n        let s = peer_socket_path(\"x\");\n        {guard}UnixListener::bind(&s).unwrap();\n    }}\n}}\n"
            )
        };
        let flagged_path_helper = audit_source("path-helper.rs", &helper_path_source(""));
        assert_eq!(flagged_path_helper.len(), 1, "{flagged_path_helper:?}");
        let clean_path_helper = audit_source(
            "path-helper-guarded.rs",
            &helper_path_source(
                "let _g = crate::test_env::TempUnixSocketGuard::file(&s);\n        ",
            ),
        );
        assert!(clean_path_helper.is_empty(), "{clean_path_helper:?}");

        // Two sockets bound in one fixture with only one guard used to pass:
        // the audit only asked whether the body mentioned a guard at all.
        let half_guarded = audit_source(
            "half-guarded.rs",
            "mod tests {\n    #[test]\n    fn fixture() {\n        let a = std::env::temp_dir().join(format!(\"herdr-a-{}.sock\", 1));\n        let _ga = crate::test_env::TempUnixSocketGuard::file(&a);\n        let b = std::env::temp_dir().join(format!(\"herdr-b-{}.sock\", 2));\n        UnixListener::bind(&a).unwrap();\n        UnixListener::bind(&b).unwrap();\n    }\n}\n",
        );
        assert_eq!(half_guarded.len(), 1, "{half_guarded:?}");

        // Both sockets guarded -> clean.
        let both_guarded = audit_source(
            "both-guarded.rs",
            "mod tests {\n    #[test]\n    fn fixture() {\n        let a = std::env::temp_dir().join(format!(\"herdr-c-{}.sock\", 1));\n        let _ga = crate::test_env::TempUnixSocketGuard::file(&a);\n        let b = std::env::temp_dir().join(format!(\"herdr-d-{}.sock\", 2));\n        let _gb = crate::test_env::TempUnixSocketGuard::file(&b);\n        UnixListener::bind(&a).unwrap();\n        UnixListener::bind(&b).unwrap();\n    }\n}\n",
        );
        assert!(both_guarded.is_empty(), "{both_guarded:?}");

        // A helper that owns the guard makes its caller clean even though the
        // caller only passes the path.
        let guarded_binder_helper = audit_source(
            "guarded-binder.rs",
            "mod tests {\n    fn spawn_fixture(path: &std::path::Path) -> crate::test_env::TempUnixSocketGuard {\n        let g = crate::test_env::TempUnixSocketGuard::file(path);\n        std::os::unix::net::UnixListener::bind(path).unwrap();\n        g\n    }\n\n    #[test]\n    fn fixture() {\n        let s = PathBuf::from(format!(\"/tmp/herdr-gb-{}.sock\", 1));\n        let _g = spawn_fixture(&s);\n    }\n}\n",
        );
        assert!(
            guarded_binder_helper.is_empty(),
            "{guarded_binder_helper:?}"
        );

        // The opt-out must not silence a function that really binds.
        let marker_with_bind = audit_source(
            "marker-and-bind.rs",
            "mod tests {\n    #[test]\n    fn fixture() {\n        // temp-socket-path-only: documented, but this body still binds.\n        let s = std::env::temp_dir().join(format!(\"herdr-mb-{}.sock\", 1));\n        UnixListener::bind(&s).unwrap();\n    }\n}\n",
        );
        assert_eq!(marker_with_bind.len(), 1, "{marker_with_bind:?}");

        // A path that is only used in an assertion/message may opt out.
        let opted_out = audit_source(
            "path-only.rs",
            "mod tests {\n    #[test]\n    fn fixture() {\n        // temp-socket-path-only: the path only appears in the assertion.\n        let s = PathBuf::from(format!(\"/tmp/herdr-p-{}.sock\", 1));\n        assert!(s.display().to_string().contains(\".sock\"));\n    }\n}\n",
        );
        assert!(opted_out.is_empty(), "{opted_out:?}");
    }

    fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_rust_files(&path, out);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    fn audit_tmp_socket_fixtures() -> Vec<String> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rust_files(&root, &mut files);
        let mut unguarded = Vec::new();
        for file in files {
            // The audit module itself names these shapes while describing them.
            if file.file_name().and_then(|name| name.to_str()) == Some("test_env.rs") {
                continue;
            }
            let Ok(source) = std::fs::read_to_string(&file) else {
                continue;
            };
            for name in audit_source(&file.display().to_string(), &source) {
                unguarded.push(name);
            }
        }
        unguarded
    }

    /// Pure audit over one source file: a function that binds a Unix listener
    /// (directly or through a helper defined in the same file) at a socket path
    /// under `/tmp` or `temp_dir()` must own a `TempUnixSocketGuard`. Functions
    /// that only *name* such a path opt out with `// temp-socket-path-only`,
    /// because guarding a path this test does not create would be exactly the
    /// delete-someone-else's-socket bug the guard must not encourage.
    fn audit_source(label: &str, source: &str) -> Vec<String> {
        let functions = functions(source);
        let body_of = |wanted: &str| {
            functions
                .iter()
                .find(|(name, _)| name == wanted)
                .map(|(_, body)| body.as_str())
        };
        // `body` starts at the signature line, so a function containing its own
        // name (`fn spawn_fixture`) must not count as calling itself.
        let calls = |body: &str, helper: &str| {
            body.lines()
                .skip(1)
                .any(|line| line.contains(&format!("{helper}(")))
        };
        let binders: Vec<&str> = functions
            .iter()
            .filter(|(_, body)| binds_unix_listener(body))
            .map(|(name, _)| name.as_str())
            .collect();
        let path_helpers: Vec<&str> = functions
            .iter()
            .filter(|(_, body)| constructs_tmp_socket_path(body))
            .map(|(name, _)| name.as_str())
            .collect();
        // A helper that already owns the cleanup (`TempUnixSocketGuard` in its
        // own body, usually returned to the caller) makes its callers safe.
        let guarded_helper =
            |name: &str| body_of(name).is_some_and(|body| body.contains("TempUnixSocketGuard"));
        let mut unguarded = Vec::new();
        for (name, body) in &functions {
            let binds_here =
                binds_unix_listener(body) || binders.iter().any(|binder| calls(body, binder));
            // The opt-out only covers a function that really does not create
            // anything: a marker next to a live bind must not silence it.
            if !binds_here && body.contains("temp-socket-path-only") {
                continue;
            }
            let constructs_here = constructs_tmp_socket_path(body)
                || path_helpers.iter().any(|helper| calls(body, helper));
            if !binds_here || !constructs_here {
                continue;
            }
            // Stronger than "the body mentions a guard somewhere": a fixture
            // that binds two sockets and guards only one used to pass. Every
            // socket this body binds through a direct `UnixListener::bind(&x)`
            // or through a binder helper that does not clean up itself must
            // appear in its own `TempUnixSocketGuard::file/dir(&x)` call.
            let bound = bound_socket_targets(body, &binders);
            let guarded = guarded_socket_targets(body);
            let unguarded_targets: Vec<&String> = bound
                .iter()
                .filter(|target| !guarded.contains(*target))
                .collect();
            if !bound.is_empty() && unguarded_targets.is_empty() {
                continue;
            }
            if body.contains("TempUnixSocketGuard") && bound.is_empty() {
                continue;
            }
            // A caller whose socket is created and cleaned by a guarded helper
            // (the helper returns the guard to the caller) needs no guard of its
            // own.
            let binding_helper_is_guarded = binders
                .iter()
                .filter(|binder| calls(body, binder))
                .all(|binder| guarded_helper(binder));
            if !binds_unix_listener(body) && binding_helper_is_guarded {
                continue;
            }
            unguarded.push(format!("{label}::{name}"));
        }
        unguarded
    }

    fn binds_unix_listener(body: &str) -> bool {
        body.contains("UnixListener::bind")
    }

    /// Socket variables this body binds: the `&target` argument of every direct
    /// `UnixListener::bind(...)` plus the same argument of every binder helper
    /// called here, unless that helper owns the guard itself.
    fn bound_socket_targets(body: &str, binders: &[&str]) -> Vec<String> {
        let mut targets = Vec::new();
        for line in body.lines() {
            if let Some(target) = line
                .split("UnixListener::bind(")
                .nth(1)
                .and_then(leading_socket_target)
            {
                targets.push(target);
            }
            for binder in binders {
                let needle = format!("{binder}(");
                let mut rest = line;
                while let Some(position) = rest.find(&needle) {
                    let after = &rest[position + needle.len()..];
                    if let Some(target) = leading_socket_target(after) {
                        targets.push(target);
                    }
                    rest = after;
                }
            }
        }
        targets.sort();
        targets.dedup();
        targets
    }

    /// Socket variables this body hands to `TempUnixSocketGuard::file/dir`.
    fn guarded_socket_targets(body: &str) -> Vec<String> {
        let mut targets = Vec::new();
        for line in body.lines() {
            for marker in ["TempUnixSocketGuard::file(", "TempUnixSocketGuard::dir("] {
                if let Some(target) = line.split(marker).nth(1).and_then(leading_socket_target) {
                    targets.push(target);
                }
            }
        }
        targets
    }

    /// The first `&identifier` (or bare `identifier`) inside a call's argument
    /// list. Returns `None` for shapes the audit cannot attribute, so an
    /// unparsable argument never becomes a false accusation.
    fn leading_socket_target(after_open_paren: &str) -> Option<String> {
        let argument = after_open_paren.trim_start();
        let argument = argument.strip_prefix("&").unwrap_or(argument).trim_start();
        let argument = argument
            .strip_prefix("mut ")
            .unwrap_or(argument)
            .trim_start();
        let name: String = argument
            .chars()
            .take_while(|ch| ch.is_alphanumeric() || *ch == '_')
            .collect();
        if name.is_empty() { None } else { Some(name) }
    }

    /// A socket path this fixture creates: a `/tmp/…sock` construction (not a
    /// config JSON string, which only names one) or a `temp_dir()`-derived
    /// `…sock` path. Multi-line `format!` calls are covered by the second arm.
    fn constructs_tmp_socket_path(body: &str) -> bool {
        let literal = body.lines().any(|line| {
            line.contains(".sock")
                && !line.contains("br#\"")
                && !line.contains("Some(\"")
                && (line.contains("/tmp/") && line.contains("format!(")
                    || line.trim_start().starts_with("\"/tmp/")
                    || (line.contains("/tmp/")
                        && (line.contains("PathBuf::from") || line.contains(".join("))))
        });
        literal
            || (body.contains("temp_dir()")
                && body.contains(".sock")
                && (body.contains("format!(") || body.contains(".join(")))
    }

    /// Split a source file into function bodies by indentation, which is
    /// exactly what rustfmt guarantees for this crate. Brace-depth scanning was
    /// fragile here: braces inside string literals (`"{"`) and char literals
    /// drift the depth and silently mis-attribute a body, which would make the
    /// audit claim coverage it does not have.
    fn functions(source: &str) -> Vec<(String, String)> {
        const PREFIXES: [&str; 5] = [
            "fn ",
            "pub fn ",
            "pub(crate) fn ",
            "pub(super) fn ",
            "async fn ",
        ];
        let lines: Vec<&str> = source.lines().collect();
        let mut functions = Vec::new();
        let mut index = 0usize;
        while index < lines.len() {
            let line = lines[index];
            let trimmed = line.trim_start();
            let Some(rest) = PREFIXES
                .iter()
                .find_map(|prefix| trimmed.strip_prefix(prefix))
            else {
                index += 1;
                continue;
            };
            let name = rest
                .split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
                .next()
                .unwrap_or_default()
                .to_owned();
            let indent = line.len() - trimmed.len();
            let mut end = index + 1;
            while end < lines.len() {
                let candidate = lines[end];
                let candidate_trimmed = candidate.trim_start();
                let candidate_indent = candidate.len() - candidate_trimmed.len();
                if candidate_trimmed.starts_with('}') && candidate_indent <= indent {
                    break;
                }
                end += 1;
            }
            let last = end.min(lines.len().saturating_sub(1));
            functions.push((name, lines[index..=last].join("\n")));
            index = last + 1;
        }
        functions
    }

    /// user developer | Given a test tmux server armed with the shared watchdog
    /// and owned by another process | When that owning process dies without
    /// running `Drop` or `kill-server` | Then the detached watchdog kills the
    /// tmux server and its `exec cat` pane within a bounded deadline, without
    /// adding extra panes or entering view-mode.
    #[cfg(unix)]
    #[test]
    fn user_test_tmux_server_dies_when_owning_process_disappears() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let Ok(tmux_bin) = crate::tmux_terminal::resolve_tmux_binary() else {
            eprintln!("SKIPPED: tmux executable not available in this environment");
            return;
        };
        let mut ver_cmd = Command::new(&tmux_bin);
        ver_cmd.arg("-V");
        let Ok(Some(ver_out)) =
            crate::child_process::run_bounded_output(&mut ver_cmd, Duration::from_secs(5), 4096)
        else {
            eprintln!("SKIPPED: failed or timed out probing tmux -V");
            return;
        };
        if !ver_out.status.success() {
            eprintln!("SKIPPED: tmux -V returned non-zero");
            return;
        }
        let ver_text = String::from_utf8_lossy(&ver_out.stdout);
        let raw_ver = ver_text
            .trim()
            .strip_prefix("tmux ")
            .unwrap_or(ver_text.trim());
        match crate::tmux_terminal::parse_tmux_version(raw_ver) {
            Some(ver) if ver >= crate::tmux_terminal::TMUX_MIN_VERSION => {}
            _ => {
                eprintln!(
                    "SKIPPED: tmux version '{raw_ver}' is below minimum {}.{}",
                    crate::tmux_terminal::TMUX_MIN_VERSION.0,
                    crate::tmux_terminal::TMUX_MIN_VERSION.1
                );
                return;
            }
        }

        let base = if Path::new("/private/tmp").is_dir() {
            PathBuf::from("/private/tmp")
        } else {
            std::env::temp_dir()
        };
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = base.join(format!("hm-wd-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _dir_guard = TempUnixSocketGuard::dir(&dir);
        let socket = dir.join("s.sock");
        let _sock_guard = TempUnixSocketGuard::file(&socket);

        struct PanicCleanupKillServer {
            tmux_bin: PathBuf,
            socket: PathBuf,
        }
        impl Drop for PanicCleanupKillServer {
            fn drop(&mut self) {
                let mut cmd = Command::new(&self.tmux_bin);
                cmd.env_remove("TMUX").env_remove("TMUX_PANE");
                let _ = cmd
                    .arg("-N")
                    .arg("-S")
                    .arg(&self.socket)
                    .arg("kill-server")
                    .output();
            }
        }
        let _panic_cleanup = PanicCleanupKillServer {
            tmux_bin: tmux_bin.clone(),
            socket: socket.clone(),
        };

        let mut owner = Command::new("/bin/sh")
            .args(["-c", "read -r _"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn owner process");
        let owner_pid = owner.id();

        let mut start_cmd = Command::new(&tmux_bin);
        start_cmd.env_remove("TMUX").env_remove("TMUX_PANE");
        start_cmd
            .arg("-f")
            .arg("/dev/null")
            .arg("-S")
            .arg(&socket)
            .args([
                "new-session",
                "-d",
                "-s",
                "orphan",
                "--",
                "/bin/sh",
                "-c",
                "exec cat",
            ]);
        let start_out = crate::child_process::run_bounded_output(
            &mut start_cmd,
            Duration::from_secs(5),
            16 * 1024,
        )
        .expect("spawn tmux new-session")
        .expect("tmux new-session timed out");
        assert!(
            start_out.status.success(),
            "tmux new-session failed: {}",
            String::from_utf8_lossy(&start_out.stderr)
        );

        super::ensure_tmux_server_watchdog_for_pid(&tmux_bin, &socket, owner_pid)
            .expect("arm tmux server watchdog");

        let mut panes_cmd = Command::new(&tmux_bin);
        panes_cmd.env_remove("TMUX").env_remove("TMUX_PANE");
        panes_cmd.arg("-N").arg("-S").arg(&socket).args([
            "list-panes",
            "-a",
            "-F",
            "#{pane_id}|#{pane_pid}|#{pane_in_mode}",
        ]);
        let panes_out =
            crate::child_process::run_bounded_output(&mut panes_cmd, Duration::from_secs(5), 4096)
                .expect("spawn list-panes")
                .expect("list-panes timed out");
        assert!(
            panes_out.status.success(),
            "list-panes failed: {}",
            String::from_utf8_lossy(&panes_out.stderr)
        );
        let panes_text = String::from_utf8_lossy(&panes_out.stdout);
        let pane_lines: Vec<&str> = panes_text.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(
            pane_lines.len(),
            1,
            "watchdog must not create extra panes: {panes_text}"
        );
        let parts: Vec<&str> = pane_lines[0].split('|').collect();
        assert_eq!(parts.len(), 3, "unexpected pane row: {pane_lines:?}");
        assert_eq!(parts[0], "%0", "pane id must stay %0: {pane_lines:?}");
        let pane_pid: u32 = parts[1].parse().expect("valid pane_pid");
        assert_eq!(
            parts[2], "0",
            "watchdog must not put %0 into view-mode: {pane_lines:?}"
        );

        let mut pid_cmd = Command::new(&tmux_bin);
        pid_cmd.env_remove("TMUX").env_remove("TMUX_PANE");
        pid_cmd
            .arg("-N")
            .arg("-S")
            .arg(&socket)
            .args(["display-message", "-p", "#{pid}"]);
        let pid_out =
            crate::child_process::run_bounded_output(&mut pid_cmd, Duration::from_secs(5), 4096)
                .expect("spawn display-message")
                .expect("display-message timed out");
        assert!(pid_out.status.success());
        let server_pid: u32 = String::from_utf8_lossy(&pid_out.stdout)
            .trim()
            .parse()
            .expect("valid server_pid");

        // Kill and reap the owning process without touching `kill-server`.
        let _ = owner.kill();
        let _ = owner.wait();

        let pid_alive = |pid: u32| -> bool {
            Command::new("/bin/kill")
                .args(["-0", &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|st| st.success())
        };

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut socket_dead = false;
        while Instant::now() < deadline {
            let connect_dead = matches!(
                std::os::unix::net::UnixStream::connect(&socket),
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    )
            );
            if connect_dead && !pid_alive(server_pid) && !pid_alive(pane_pid) {
                socket_dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        assert!(
            socket_dead,
            "watchdog must terminate tmux server (pid={server_pid}) and pane (pid={pane_pid}) after owner pid={owner_pid} died"
        );
    }
}
