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
    _not_send: std::marker::PhantomData<*const ()>,
}

#[cfg(test)]
impl Drop for AdoptedLock {
    fn drop(&mut self) {
        let _ = ADOPTED_GUARD.try_with(|cell| cell.set(self.previous));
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
    Some(AdoptedLock {
        previous,
        _not_send: std::marker::PhantomData,
    })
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

#[cfg(test)]
std::thread_local! {
    static RUNTIME_ADOPTED_LOCK: std::cell::RefCell<Option<AdoptedLock>> =
        const { std::cell::RefCell::new(None) };
}

/// Configures a Tokio runtime builder so every worker and blocking thread
/// started by that runtime inherits the calling test's live `LockToken` (if
/// any) and releases it on thread stop.
///
/// When the caller does not hold or adopt [`lock`], returns `builder`
/// unchanged without installing hooks.
#[cfg(test)]
pub(crate) fn configure_runtime_lock_inheritance(
    builder: &mut tokio::runtime::Builder,
) -> &mut tokio::runtime::Builder {
    let Some(lock_token) = lock_token_if_owned() else {
        return builder;
    };
    builder
        .on_thread_start(move || {
            // Drop any previous AdoptedLock before adopting the new one so
            // ADOPTED_GUARD restores in strict LIFO order.
            RUNTIME_ADOPTED_LOCK.with(|slot| {
                *slot.borrow_mut() = None;
            });
            let adopted = adopt_lock_token(Some(lock_token));
            RUNTIME_ADOPTED_LOCK.with(|slot| {
                *slot.borrow_mut() = adopted;
            });
        })
        .on_thread_stop(|| {
            let _ = RUNTIME_ADOPTED_LOCK.try_with(|slot| {
                *slot.borrow_mut() = None;
            });
        })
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

/// The shortest base directory a test may build a Unix socket path from.
///
/// `env::temp_dir()` is `/var/folders/<xx>/<30 chars>/T` on macOS, which spends
/// 49 of the 100 bytes [`TempUnixSocketGuard::file`] accepts, so a descriptive
/// fixture name overflows `SUN_LEN` and the budget assert fires on one developer
/// machine only. `/private/tmp` is the real directory behind `/tmp` (so it is
/// not a symlink, which extension IPC refuses), is 12 bytes, and exists on every
/// Unix host this crate tests on; elsewhere keep `env::temp_dir()`. Non-socket
/// temp directories keep using `env::temp_dir()`: only paths that are bound or
/// guarded as a socket need the short base. The function stays available on
/// non-Unix hosts because the fixtures that own a socket path also compile there.
pub(crate) fn short_socket_base() -> std::path::PathBuf {
    let shared = Path::new("/private/tmp");
    if shared.is_dir() {
        return shared.to_path_buf();
    }
    std::env::temp_dir()
}

/// #1007: cleanup guard for Unix socket files that tests bind under
/// `short_socket_base()` or `/tmp` to stay below `SUN_LEN`.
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
    //
    // Known limit: the `#[` sequence is NOT supported. tmux reads `#[` as a
    // style directive and keeps our escaped `##[` verbatim instead of collapsing
    // it back to `#[`, so such a path reaches the script altered. The only
    // consequence is a path no server matches: the generation check then fails
    // and the watchdog exits without killing anything (no injection surface).
    let posix_quoted = format!("'{}'", raw.replace('\'', "'\\''"));
    posix_quoted.replace('#', "##")
}

/// Builds the detached watchdog script armed with `tmux run-shell -b`.
///
/// `server_gen` is the armed server generation (`<pid>_<start_time>`), and the
/// script only kills the server when the live generation on `socket` still
/// equals it, so a watchdog that outlives its own server can never kill a
/// server that was restarted on the same socket path.
#[cfg(unix)]
pub(crate) fn build_tmux_watchdog_command(
    tmux_bin: &Path,
    socket: &Path,
    server_pid: u32,
    server_gen: &str,
    owner_pid: u32,
) -> String {
    let tmux_q = escape_for_tmux_run_shell_single_quoted(&tmux_bin.to_string_lossy());
    let sock_q = escape_for_tmux_run_shell_single_quoted(&socket.to_string_lossy());
    format!(
        "exec >/dev/null 2>&1; unset TMUX TMUX_PANE; while kill -0 {owner_pid} 2>/dev/null; do kill -0 {server_pid} 2>/dev/null || exit 0; sleep 1; done; cur=$({tmux_q} -N -S {sock_q} display-message -p '##{{pid}}_##{{start_time}}' 2>/dev/null); if [ \"$cur\" = \"{server_gen}\" ]; then {tmux_q} -N -S {sock_q} kill-server >/dev/null 2>&1 || true; fi; exit 0"
    )
}

/// Arms a detached watchdog inside the tmux server running at `socket` so that
/// if the current test process disappears abruptly (SIGKILL / timeout / Ctrl-C)
/// without running `Drop`, the tmux server and its panes terminate on their own.
///
/// The watchdog is a `tmux run-shell -b` job: the script is spawned by the
/// *server*, so it outlives the process that armed it and never inherits that
/// process's process group or controlling terminal. Two constraints follow.
///
/// - It must stay POSIX `sh`. Current tmux hands run-shell to `/bin/sh`, but
///   older tmux (this crate's floor is 3.3) runs every job through
///   `default-shell`, which is a user's fish/csh on some machines. There the
///   watchdog cannot run at all; arming reports that as an error rather than
///   pretending the server is protected.
/// - Do not kill or misconfigure an armed watchdog: it is a server job, so an
///   abnormally terminated job (SIGTERM, script syntax error) leaves the pane in
///   `pane_in_mode`, which would corrupt the assertions of the tests it guards.
///
/// The tests that exercise this end to end live with the other live-tmux
/// fixtures (`terminal_router::tests::live_tmux_tests`), because they need a real
/// tmux server.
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

#[cfg(unix)]
static ARMED_HERDR_CORE_WATCHDOGS: OnceLock<
    Mutex<std::collections::HashMap<std::path::PathBuf, (String, u32)>>,
> = OnceLock::new();

#[cfg(unix)]
const HERDR_CORE_WATCHDOG_CMD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(unix)]
fn escape_posix_single_quoted(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

#[cfg(unix)]
fn validate_isolated_herdr_core_target(
    state_dir: &Path,
    session: &str,
    socket: &Path,
    owner_pid: u32,
) -> Result<std::path::PathBuf, String> {
    use std::os::unix::fs::FileTypeExt;

    if owner_pid <= 1 {
        return Err(format!(
            "refusing watchdog for invalid owner pid {owner_pid}"
        ));
    }
    if session.is_empty()
        || session == "default"
        || session == "."
        || session == ".."
        || !session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "refusing watchdog for unsafe or default HC_SESSION '{session}'"
        ));
    }
    if !state_dir.is_absolute() || !socket.is_absolute() {
        return Err(format!(
            "refusing watchdog for non-absolute state_dir '{}' or socket '{}'",
            state_dir.display(),
            socket.display()
        ));
    }
    let canon_state_dir = std::fs::canonicalize(state_dir).map_err(|error| {
        format!(
            "cannot canonicalize isolated herdr-core state_dir '{}': {error}",
            state_dir.display()
        )
    })?;
    if !canon_state_dir.is_dir() {
        return Err(format!(
            "isolated herdr-core state_dir '{}' is not a directory",
            canon_state_dir.display()
        ));
    }

    let mut allowed_roots = Vec::new();
    for root in [
        std::env::temp_dir(),
        std::path::PathBuf::from("/tmp"),
        std::path::PathBuf::from("/private/tmp"),
    ] {
        if let Ok(canon) = std::fs::canonicalize(root) {
            allowed_roots.push(canon);
        }
    }
    let under_temp_root = allowed_roots
        .iter()
        .any(|root| canon_state_dir.starts_with(root) && canon_state_dir != *root);
    if !under_temp_root {
        return Err(format!(
            "refusing watchdog for state_dir outside temp roots: '{}'",
            canon_state_dir.display()
        ));
    }

    let socket_parent = socket.parent().ok_or_else(|| {
        format!(
            "isolated herdr-core socket '{}' has no parent directory",
            socket.display()
        )
    })?;
    let socket_name = socket.file_name().ok_or_else(|| {
        format!(
            "isolated herdr-core socket '{}' has no file name",
            socket.display()
        )
    })?;
    let canon_socket_parent = std::fs::canonicalize(socket_parent).map_err(|error| {
        format!(
            "cannot canonicalize isolated herdr-core socket parent '{}': {error}",
            socket_parent.display()
        )
    })?;
    let canon_socket = canon_socket_parent.join(socket_name);
    if !canon_socket.starts_with(&canon_state_dir) {
        return Err(format!(
            "refusing watchdog: socket '{}' is outside state_dir '{}'",
            canon_socket.display(),
            canon_state_dir.display()
        ));
    }
    let meta = std::fs::symlink_metadata(&canon_socket).map_err(|error| {
        format!(
            "cannot stat isolated herdr-core socket '{}': {error}",
            canon_socket.display()
        )
    })?;
    if !meta.file_type().is_socket() {
        return Err(format!(
            "isolated herdr-core path '{}' is not a Unix socket",
            canon_socket.display()
        ));
    }
    Ok(canon_socket)
}

#[cfg(unix)]
fn probe_herdr_core_id(
    hc_bin: &Path,
    state_dir: &Path,
    session: &str,
    socket: &Path,
) -> Result<String, String> {
    let mut cmd = std::process::Command::new(hc_bin);
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", state_dir)
        .env("XDG_CONFIG_HOME", state_dir)
        .env("XDG_STATE_HOME", state_dir)
        .env("HC_SESSION", session)
        .env("HC_SOCKET", socket)
        .args(["server", "status", "--json"]);
    let output = crate::child_process::run_bounded_output(
        &mut cmd,
        HERDR_CORE_WATCHDOG_CMD_TIMEOUT,
        64 * 1024,
    )
    .map_err(|error| format!("spawn herdr-core status probe failed: {error}"))?
    .ok_or_else(|| {
        format!(
            "herdr-core status probe timed out after {}s",
            HERDR_CORE_WATCHDOG_CMD_TIMEOUT.as_secs()
        )
    })?;
    if !output.status.success() {
        return Err(format!(
            "herdr-core status probe failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|error| {
        format!(
            "herdr-core status probe returned invalid JSON: {error}; raw={}",
            String::from_utf8_lossy(&output.stdout).trim()
        )
    })?;
    let core_id = parsed["core"]["id"].as_str().ok_or_else(|| {
        format!(
            "herdr-core status probe missing core.id: {}",
            String::from_utf8_lossy(&output.stdout).trim()
        )
    })?;
    if core_id.is_empty()
        || !core_id.chars().all(|ch| {
            ch.is_ascii_graphic()
                && !matches!(ch, '"' | '\'' | '\\' | '$' | '`' | '*' | '?' | '[' | ']')
        })
    {
        return Err(format!("unexpected herdr-core core.id '{core_id}'"));
    }
    Ok(core_id.to_owned())
}

/// Builds the detached POSIX `sh` watchdog script that stops an isolated
/// `herdr-core` instance if `owner_pid` dies without cleaning up `state_dir`.
///
/// The script re-verifies `core.id` via `server status --json` before calling
/// `server stop --json`, so a stale watchdog can never stop a newly recreated
/// core with a different identity on the same socket path.
///
/// Safety and boundedness properties:
/// - `owner_alive()` runs `kill -0` under `LC_ALL=C` and treats only `ESRCH`
///   (`No such process`) as owner disappearance; `EPERM` or other signal errors
///   in restricted sandboxes keep waiting until `state_dir` is removed rather
///   than prematurely stopping the fixture Core.
/// - `run_hc_bounded()` bounds `hc server status --json` and
///   `hc server stop --json` with a portable POSIX `sh` timer
///   (`HERDR_CORE_WATCHDOG_CMD_TIMEOUT`, `SIGTERM` then 1s grace then `SIGKILL`)
///   so a hung `hc` cannot leak a permanent `sh` + `hc` pair.
#[cfg(unix)]
pub(crate) fn build_herdr_core_watchdog_script(
    hc_bin: &Path,
    state_dir: &Path,
    session: &str,
    socket: &Path,
    core_id: &str,
    owner_pid: u32,
) -> String {
    build_herdr_core_watchdog_script_with_outcome(
        hc_bin, state_dir, session, socket, core_id, owner_pid, None,
    )
}

/// Variant of [`build_herdr_core_watchdog_script`] that atomically writes the
/// terminal branch outcome (`state_dir_gone`, `socket_missing`, `status_failed`,
/// `stopped`, `core_id_mismatch`, `status_missing_id`) to `outcome_marker` when
/// provided, so tests can verify the exact exit branch taken.
#[cfg(unix)]
pub(crate) fn build_herdr_core_watchdog_script_with_outcome(
    hc_bin: &Path,
    state_dir: &Path,
    session: &str,
    socket: &Path,
    core_id: &str,
    owner_pid: u32,
    outcome_marker: Option<&Path>,
) -> String {
    build_herdr_core_watchdog_script_inner(&HerdrCoreWatchdogSpec {
        hc_bin,
        state_dir,
        session,
        socket,
        core_id,
        owner_pid,
        cmd_timeout_secs: HERDR_CORE_WATCHDOG_CMD_TIMEOUT.as_secs().max(1),
        outcome_marker,
    })
}

#[cfg(unix)]
struct HerdrCoreWatchdogSpec<'a> {
    hc_bin: &'a Path,
    state_dir: &'a Path,
    session: &'a str,
    socket: &'a Path,
    core_id: &'a str,
    owner_pid: u32,
    cmd_timeout_secs: u64,
    outcome_marker: Option<&'a Path>,
}

#[cfg(unix)]
fn build_herdr_core_watchdog_script_inner(spec: &HerdrCoreWatchdogSpec<'_>) -> String {
    let hc_q = escape_posix_single_quoted(&spec.hc_bin.to_string_lossy());
    let state_q = escape_posix_single_quoted(&spec.state_dir.to_string_lossy());
    let session_q = escape_posix_single_quoted(spec.session);
    let sock_q = escape_posix_single_quoted(&spec.socket.to_string_lossy());
    let core_id = spec.core_id;
    let owner_pid = spec.owner_pid;
    let cmd_timeout_secs = spec.cmd_timeout_secs.max(1);
    let mark_fn = match spec.outcome_marker {
        Some(marker) => {
            let mut marker_tmp = marker.as_os_str().to_os_string();
            marker_tmp.push(".tmp");
            let marker_q = escape_posix_single_quoted(&marker.to_string_lossy());
            let marker_tmp_q = escape_posix_single_quoted(&marker_tmp.to_string_lossy());
            format!(
                "mark() {{ printf '%s\\n' \"$1\" > {marker_tmp_q} && mv {marker_tmp_q} {marker_q}; }}"
            )
        }
        None => "mark() { :; }".to_owned(),
    };
    format!(
        "trap '' HUP; exec </dev/null >/dev/null 2>&1; export LC_ALL=C; unset HC_SOCKET XDG_RUNTIME_DIR HC_TERMINAL_ID; \
{mark_fn}; \
owner_alive() {{ \
  kill -0 {owner_pid} 2>/dev/null && return 0; \
  kill_err=$(LC_ALL=C kill -0 {owner_pid} 2>&1) && return 0; \
  case \"$kill_err\" in *'No such process'*|*'no such process'*) return 1 ;; *) return 0 ;; esac; \
}}; \
run_hc_bounded() {{ \
  HOME={state_q} XDG_CONFIG_HOME={state_q} XDG_STATE_HOME={state_q} HC_SESSION={session_q} HC_SOCKET={sock_q} {hc_q} \"$@\" & \
  cmd_pid=$!; \
  ( \
    sp=\"\"; \
    trap '[ -n \"$sp\" ] && kill \"$sp\" 2>/dev/null; exit 0' TERM INT; \
    sleep {cmd_timeout_secs} </dev/null >/dev/null 2>&1 & \
    sp=$!; \
    wait \"$sp\" 2>/dev/null; \
    kill -TERM \"$cmd_pid\" 2>/dev/null; \
    sleep 1 </dev/null >/dev/null 2>&1 & \
    sp=$!; \
    wait \"$sp\" 2>/dev/null; \
    kill -KILL \"$cmd_pid\" 2>/dev/null; \
  ) </dev/null >/dev/null 2>&1 & \
  timer_pid=$!; \
  wait \"$cmd_pid\" 2>/dev/null; \
  rc=$?; \
  kill -TERM \"$timer_pid\" 2>/dev/null || true; \
  wait \"$timer_pid\" 2>/dev/null || true; \
  return \"$rc\"; \
}}; \
while owner_alive; do [ -d {state_q} ] || {{ mark state_dir_gone; exit 0; }}; sleep 1; done; \
[ -S {sock_q} ] || {{ mark socket_missing; exit 0; }}; \
status=$(run_hc_bounded server status --json) || {{ mark status_failed; exit 0; }}; \
case \"$status\" in \
  *'\"id\":\"{core_id}\"'*|*'\"id\": \"{core_id}\"'*) run_hc_bounded server stop --json >/dev/null 2>&1 || true; mark stopped ;; \
  *'\"id\":\"'*|*'\"id\": \"'*) mark core_id_mismatch ;; \
  *) mark status_missing_id ;; \
esac; \
exit 0"
    )
}

/// Spawns a detached background watchdog script in its own session (`setsid`)
/// and double-forks via `/bin/sh` so test-process group kills and `Drop`
/// aborts leave the watchdog alive to clean up the isolated `herdr-core`.
#[cfg(unix)]
pub(crate) fn spawn_detached_herdr_core_watchdog_script(script: &str) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    let mut cmd = std::process::Command::new("/bin/sh");
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .arg("-c")
        .arg(format!("( {script} ) </dev/null >/dev/null 2>&1 &"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let status = cmd
        .status()
        .map_err(|error| format!("spawn detached herdr-core watchdog failed: {error}"))?;
    if !status.success() {
        return Err(format!(
            "detached herdr-core watchdog launcher exited with status {status}"
        ));
    }
    Ok(())
}

/// Arms a detached watchdog for an isolated `herdr-core` test fixture so that
/// if the test binary is killed (SIGKILL / timeout / Ctrl-C) without running
/// `Drop`, the core daemon, its `herdr-core hold` holders, and child PTYs stop.
#[cfg(unix)]
pub(crate) fn ensure_herdr_core_watchdog(
    hc_bin: &Path,
    state_dir: &Path,
    session: &str,
    socket: &Path,
) -> Result<(), String> {
    ensure_herdr_core_watchdog_for_pid(hc_bin, state_dir, session, socket, std::process::id())
}

/// Arms a detached watchdog for an isolated `herdr-core` fixture watching
/// `owner_pid`. Exposed separately for tests that simulate a killed caller.
#[cfg(unix)]
pub(crate) fn ensure_herdr_core_watchdog_for_pid(
    hc_bin: &Path,
    state_dir: &Path,
    session: &str,
    socket: &Path,
    owner_pid: u32,
) -> Result<(), String> {
    let canon_socket = validate_isolated_herdr_core_target(state_dir, session, socket, owner_pid)?;
    let core_id = probe_herdr_core_id(hc_bin, state_dir, session, &canon_socket)?;

    let armed =
        ARMED_HERDR_CORE_WATCHDOGS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    {
        let map = armed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if map.get(&canon_socket) == Some(&(core_id.clone(), owner_pid)) {
            return Ok(());
        }
    }

    let script = build_herdr_core_watchdog_script(
        hc_bin,
        state_dir,
        session,
        &canon_socket,
        &core_id,
        owner_pid,
    );
    spawn_detached_herdr_core_watchdog_script(&script)?;

    let mut map = armed
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    map.insert(canon_socket, (core_id, owner_pid));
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

    #[test]
    fn user_runtime_lock_inheritance_adopts_on_workers_and_never_spoofs_without_lock() {
        let _guard = super::lock();
        let expected = super::lock_token_if_owned();
        assert!(expected.is_some());

        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.worker_threads(2).enable_all();
        super::configure_runtime_lock_inheritance(&mut builder);
        let rt = builder.build().unwrap();
        rt.block_on(async {
            assert_eq!(
                tokio::spawn(async { super::lock_token_if_owned() })
                    .await
                    .unwrap(),
                expected
            );
            assert_eq!(
                tokio::task::spawn_blocking(super::lock_token_if_owned)
                    .await
                    .unwrap(),
                expected
            );
        });
        drop(rt);

        let (stranger_async, stranger_blocking) = std::thread::spawn(|| {
            let mut stranger_builder = tokio::runtime::Builder::new_multi_thread();
            stranger_builder.worker_threads(2).enable_all();
            super::configure_runtime_lock_inheritance(&mut stranger_builder);
            let stranger_rt = stranger_builder.build().unwrap();
            stranger_rt.block_on(async {
                let async_tok = tokio::spawn(async { super::lock_token_if_owned() })
                    .await
                    .unwrap();
                let blocking_tok = tokio::task::spawn_blocking(super::lock_token_if_owned)
                    .await
                    .unwrap();
                (async_tok, blocking_tok)
            })
        })
        .join()
        .unwrap();
        assert_eq!(stranger_async, None);
        assert_eq!(stranger_blocking, None);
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

    /// user developer | Given invalid owner pids, unsafe or `default` session
    /// names, a state dir outside temp roots, or a socket outside `state_dir` |
    /// When `ensure_herdr_core_watchdog_for_pid` validates the target | Then it
    /// refuses without running `hc` or touching the user's live `herdr-core`.
    #[cfg(unix)]
    #[test]
    fn user_herdr_core_watchdog_rejects_unsafe_paths_and_default_session() {
        let missing_hc = Path::new("/nonexistent/hc");
        let base_dir = std::env::temp_dir().join(format!("hm-wdog-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base_dir);
        std::fs::create_dir_all(&base_dir).unwrap();
        let sock_inside = base_dir.join("hc.sock");
        let outside_dir = Path::new("/usr");

        let bad_pid = super::ensure_herdr_core_watchdog_for_pid(
            missing_hc,
            &base_dir,
            "isolated1",
            &sock_inside,
            1,
        )
        .unwrap_err();
        assert!(bad_pid.contains("invalid owner pid"), "{bad_pid}");

        for bad_session in ["", "default", ".", "..", "../escape", "bad/slash"] {
            let err = super::ensure_herdr_core_watchdog_for_pid(
                missing_hc,
                &base_dir,
                bad_session,
                &sock_inside,
                std::process::id(),
            )
            .unwrap_err();
            assert!(
                err.contains("unsafe or default HC_SESSION"),
                "session={bad_session:?}: {err}"
            );
        }

        let bad_state = super::ensure_herdr_core_watchdog_for_pid(
            missing_hc,
            outside_dir,
            "isolated1",
            &sock_inside,
            std::process::id(),
        )
        .unwrap_err();
        assert!(
            bad_state.contains("outside temp roots"),
            "outside state_dir must fail: {bad_state}"
        );

        let outside_sock = std::env::temp_dir().join("unrelated-other.sock");
        let bad_sock = super::ensure_herdr_core_watchdog_for_pid(
            missing_hc,
            &base_dir,
            "isolated1",
            &outside_sock,
            std::process::id(),
        )
        .unwrap_err();
        assert!(
            bad_sock.contains("outside state_dir"),
            "outside socket must fail: {bad_sock}"
        );

        let _ = std::fs::remove_dir_all(&base_dir);
    }

    /// user developer | Given fixture paths containing single quotes and a
    /// verified `core.id` | When `build_herdr_core_watchdog_script` and
    /// `build_herdr_core_watchdog_script_with_outcome` render the detached
    /// POSIX `sh` script | Then paths are POSIX-quoted, ambient env vars are
    /// cleared, `kill -0` checks only ESRCH, `hc` calls are timeout-bounded,
    /// and outcome markers distinguish `core_id_mismatch`.
    #[cfg(unix)]
    #[test]
    fn user_herdr_core_watchdog_script_quotes_paths_and_pins_core_id() {
        let script = super::build_herdr_core_watchdog_script(
            Path::new("/tmp/o'reilly/hc"),
            Path::new("/private/tmp/hm-hc-99-tag"),
            "b2tag",
            Path::new("/private/tmp/hm-hc-99-tag/herdr-core/b2tag/b2tag.sock"),
            "core-id-abc",
            4242,
        );
        assert!(script.contains("trap '' HUP"), "{script}");
        assert!(script.contains("export LC_ALL=C"), "{script}");
        assert!(
            script.contains("unset HC_SOCKET XDG_RUNTIME_DIR HC_TERMINAL_ID"),
            "{script}"
        );
        assert!(script.contains("owner_alive()"), "{script}");
        assert!(script.contains("kill -0 4242"), "{script}");
        assert!(script.contains("No such process"), "{script}");
        assert!(script.contains("run_hc_bounded()"), "{script}");
        assert!(script.contains("kill -TERM"), "{script}");
        assert!(script.contains("kill -KILL"), "{script}");
        assert!(script.contains("while owner_alive; do"), "{script}");
        assert!(script.contains("'/tmp/o'\\''reilly/hc'"), "{script}");
        assert!(script.contains("core-id-abc"), "{script}");
        assert!(script.contains("server status --json"), "{script}");
        assert!(script.contains("server stop --json"), "{script}");

        let marked = super::build_herdr_core_watchdog_script_with_outcome(
            Path::new("/tmp/hc"),
            Path::new("/private/tmp/hm-hc-99-tag"),
            "b2tag",
            Path::new("/private/tmp/hm-hc-99-tag/herdr-core/b2tag/b2tag.sock"),
            "core-id-abc",
            4242,
            Some(Path::new("/private/tmp/hm-hc-99-tag/o'reilly.outcome")),
        );
        for token in [
            "state_dir_gone",
            "socket_missing",
            "status_failed",
            "stopped",
            "core_id_mismatch",
            "status_missing_id",
            "'/private/tmp/hm-hc-99-tag/o'\\''reilly.outcome'",
            "'/private/tmp/hm-hc-99-tag/o'\\''reilly.outcome.tmp'",
        ] {
            assert!(marked.contains(token), "missing {token} in {marked}");
        }
    }

    /// user developer | Given a fake `hc` that hangs indefinitely or a pid whose
    /// `kill -0` returns `EPERM`/success | When the detached watchdog script runs |
    /// Then hung `hc` calls abort at the bounded deadline (`status_failed`) and
    /// `EPERM` keeps polling until `state_dir` is removed (`state_dir_gone`).
    #[cfg(unix)]
    #[test]
    fn user_herdr_core_watchdog_script_bounds_hung_hc_and_treats_eperm_as_alive() {
        use std::os::unix::fs::PermissionsExt;

        let base_dir = std::env::temp_dir().join(format!("hm-wdog-bound-{}", std::process::id()));
        let _base_guard = TempUnixSocketGuard::dir(&base_dir);
        let _ = std::fs::remove_dir_all(&base_dir);
        let state_a = base_dir.join("state-a");
        std::fs::create_dir_all(&state_a).unwrap();
        let fake_hc = base_dir.join("fake-hc.sh");
        std::fs::write(&fake_hc, "#!/bin/sh\nexec sleep 30\n").unwrap();
        let mut perms = std::fs::metadata(&fake_hc).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_hc, perms).unwrap();

        let sock_a = state_a.join("a.sock");
        let _sock_a_guard = TempUnixSocketGuard::file(&sock_a);
        let _listener_a = std::os::unix::net::UnixListener::bind(&sock_a).unwrap();

        let mut owner = std::process::Command::new("/bin/sh")
            .args(["-c", "read -r _"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn owner process");

        let marker_a = base_dir.join("outcome-a");
        let script_a =
            super::build_herdr_core_watchdog_script_inner(&super::HerdrCoreWatchdogSpec {
                hc_bin: &fake_hc,
                state_dir: &state_a,
                session: "wdogbound",
                socket: &sock_a,
                core_id: "core-id-bound",
                owner_pid: owner.id(),
                cmd_timeout_secs: 1,
                outcome_marker: Some(&marker_a),
            });
        super::spawn_detached_herdr_core_watchdog_script(&script_a)
            .expect("spawn bounded watchdog script");

        let _ = owner.kill();
        let _ = owner.wait();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while !marker_a.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            marker_a.exists(),
            "watchdog script must abort hung fake hc within bounded deadline"
        );
        assert_eq!(
            std::fs::read_to_string(&marker_a).unwrap().trim(),
            "status_failed"
        );

        let state_b = base_dir.join("state-b");
        std::fs::create_dir_all(&state_b).unwrap();
        let sock_b = state_b.join("b.sock");
        let _sock_b_guard = TempUnixSocketGuard::file(&sock_b);
        let _listener_b = std::os::unix::net::UnixListener::bind(&sock_b).unwrap();
        let marker_b = base_dir.join("outcome-b");
        let script_b =
            super::build_herdr_core_watchdog_script_inner(&super::HerdrCoreWatchdogSpec {
                hc_bin: &fake_hc,
                state_dir: &state_b,
                session: "wdogeperm",
                socket: &sock_b,
                core_id: "core-id-eperm",
                owner_pid: 1,
                cmd_timeout_secs: 1,
                outcome_marker: Some(&marker_b),
            });
        super::spawn_detached_herdr_core_watchdog_script(&script_b)
            .expect("spawn pid-1 watchdog script");
        std::fs::remove_dir_all(&state_b).unwrap();

        let deadline_b = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !marker_b.exists() && std::time::Instant::now() < deadline_b {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            marker_b.exists(),
            "watchdog watching pid 1 must exit with state_dir_gone once state_dir is removed"
        );
        assert_eq!(
            std::fs::read_to_string(&marker_b).unwrap().trim(),
            "state_dir_gone"
        );
    }

    fn short_temp_path(name: &str) -> PathBuf {
        // `/tmp` keeps sockets below SUN_LEN, exactly like the real fixtures.
        let dir = super::short_socket_base();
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

        // A same-file path helper built on the shared short socket base is the
        // shape every long fixture moved to: it must stay auditable.
        let short_base_source = |guard: &str| {
            format!(
                "mod tests {{\n    fn fixture_socket(name: &str) -> PathBuf {{\n        crate::test_env::short_socket_base().join(format!(\"herdr-sb-{{name}}.sock\"))\n    }}\n\n    #[test]\n    fn fixture() {{\n        let s = fixture_socket(\"x\");\n        {guard}UnixListener::bind(&s).unwrap();\n    }}\n}}\n"
            )
        };
        let flagged_short_base = audit_source("short-base.rs", &short_base_source(""));
        assert_eq!(flagged_short_base.len(), 1, "{flagged_short_base:?}");
        let clean_short_base = audit_source(
            "short-base-guarded.rs",
            &short_base_source(
                "let _g = crate::test_env::TempUnixSocketGuard::file(&s);\n        ",
            ),
        );
        assert!(clean_short_base.is_empty(), "{clean_short_base:?}");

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
    /// config JSON string, which only names one), a `short_socket_base()`- or
    /// `temp_dir()`-derived `…sock` path. Multi-line `format!` calls are covered
    /// by the `format!`/`join` arms.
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
        let shared_base = |base: &str| {
            body.contains(base)
                && body.contains(".sock")
                && (body.contains("format!(") || body.contains(".join("))
        };
        literal || shared_base("short_socket_base()") || shared_base("temp_dir()")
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
}
