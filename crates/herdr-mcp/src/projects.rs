use crate::child_process;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(not(test))]
const GIT_STATUS_TIMEOUT: Duration = Duration::from_millis(750);
/// Test builds keep the production ceiling in shape only: parallel-suite CPU
/// starvation measurably pushes one `git status` spawn-to-exit past 750 ms,
/// and a timed-out probe reads as a clean tree. The wider bound never slows a
/// passing run — it is a ceiling, not a delay.
#[cfg(test)]
const GIT_STATUS_TIMEOUT: Duration = Duration::from_secs(5);
const GIT_OUTPUT_LIMIT: usize = 1024 * 1024;
const GIT_STATUS_CACHE_TTL: Duration = Duration::from_millis(250);
pub(crate) const ROUTING_CACHE_CAP: usize = 32;
pub(crate) const ROUTING_CACHE_TTL: Duration = Duration::from_millis(2_000);
pub(crate) const BROKER_ROUTING_CACHE_TTL: Duration = GIT_STATUS_CACHE_TTL;
/// Upper bound a waiter spends on another thread's probe before treating the
/// probe as dead and becoming the next prober itself. Keeps a panicked or
/// wedged probe from stranding callers on the same root. Tests use the same
/// production bound by default: scheduler starvation under a parallel test
/// binary can park a healthy probe far past any tight test-only bound, and a
/// timed-out waiter silently becomes a second prober, breaking singleflight.
/// Eviction-path tests opt into a tight per-root bound through
/// [`set_git_status_wait_timeout`] instead of starving every other test.
const GIT_STATUS_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(test)]
static GIT_STATUS_TEST_EPOCH: OnceLock<Instant> = OnceLock::new();

#[cfg(test)]
static GIT_STATUS_CLOCK_OFFSET_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The cache's clock. In tests it is a pure virtual clock shifted only by
/// [`advance_git_status_clock`], so TTL expiry is deterministic and scheduler
/// pauses on a busy runner cannot expire a live cache entry mid-test.
fn cache_now() -> Instant {
    #[cfg(test)]
    {
        let base = *GIT_STATUS_TEST_EPOCH.get_or_init(Instant::now);
        base + Duration::from_millis(
            GIT_STATUS_CLOCK_OFFSET_MS.load(std::sync::atomic::Ordering::Relaxed),
        )
    }
    #[cfg(not(test))]
    {
        Instant::now()
    }
}

#[cfg(test)]
pub(crate) fn advance_git_status_clock(by: Duration) {
    assert!(
        crate::test_env::lock_is_owned_by_current_thread(),
        "git-status test clock advance outside a held test_env::lock() guard"
    );
    GIT_STATUS_CLOCK_OFFSET_MS
        .fetch_add(by.as_millis() as u64, std::sync::atomic::Ordering::Relaxed);
}

/// Reject test invalidations whose target covers the shared temp root (such as
/// `/`, `/tmp`, `/private/tmp`, or `std::env::temp_dir()`). Because
/// `invalidate_git_status_cache_matching` drops every entry whose key or
/// canonical repo identity starts with the invalidated path, passing a shared
/// temp ancestor evicts unrelated parallel tests' fixtures even when those
/// tests hold `test_env::lock()`.
#[cfg(test)]
fn assert_narrow_test_invalidation(caller: &str, path: &Path, identity: Option<&Path>) {
    let temp_dir = std::env::temp_dir();
    let canonical_temp = std::fs::canonicalize(&temp_dir).unwrap_or_else(|_| temp_dir.clone());
    // Preserve the TCC non-probing invariant: never canonicalize a protected
    // path just to run this test guard.
    let canonical_path = if crate::macos_permissions::runtime_must_not_probe(path) {
        None
    } else {
        std::fs::canonicalize(path).ok()
    };
    #[cfg_attr(not(unix), allow(unused_mut, clippy::useless_vec))]
    let mut shared_roots = vec![temp_dir, canonical_temp];
    #[cfg(unix)]
    {
        let unix_tmp = PathBuf::from("/tmp");
        if let Ok(canonical_unix_tmp) = std::fs::canonicalize(&unix_tmp) {
            shared_roots.push(canonical_unix_tmp);
        }
        shared_roots.push(unix_tmp);
    }
    let hits_shared_temp = shared_roots.iter().any(|shared| {
        shared.starts_with(path)
            || canonical_path
                .as_ref()
                .is_some_and(|resolved| shared.starts_with(resolved))
            || identity.is_some_and(|id| shared.starts_with(id))
    });
    assert!(
        !hits_shared_temp,
        "{caller} must not invalidate a shared temp ancestor (`{}` / identity `{:?}`); \
         use a per-test directory under std::env::temp_dir()",
        path.display(),
        identity,
    );
}

struct GitStatusCacheEntry {
    expires_at: Instant,
    value: Option<GitStatus>,
    /// Canonical path of the probed repository. Entries keyed under different
    /// aliases (symlinked checkouts, `/var` vs `/private/var`) share one
    /// identity so a write through any alias invalidates all of them.
    repo_identity: Option<PathBuf>,
}

/// A probe currently running for one root. `invalidated` is set when a write
/// under that root — or under any alias sharing its repo identity — lands
/// while the probe is in flight, so the stale result is never published.
struct GitStatusInFlight {
    owner: thread::ThreadId,
    done: Mutex<bool>,
    ready: Condvar,
    invalidated: std::sync::atomic::AtomicBool,
    repo_identity: Option<PathBuf>,
    /// `GitStatusCacheState::invalidation_epoch` at registration. Waiters
    /// with no provable identity (protected or unresolvable roots) may only
    /// publish while the epoch is unchanged — any invalidation during the
    /// probe could be a write through an alias the runtime cannot see, so a
    /// conservative epoch check replaces the unanswerable identity match.
    started_epoch: u64,
}

/// Prober-side cleanup: dropping removes the in-flight marker and wakes all
/// waiters, including on probe panic, so a dead probe never strands callers.
struct GitStatusProbeGuard {
    key: PathBuf,
    waiter: Arc<GitStatusInFlight>,
}

impl Drop for GitStatusProbeGuard {
    fn drop(&mut self) {
        let Some(cache) = GIT_STATUS_CACHE.get() else {
            return;
        };
        let mut state = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A wedged probe may already have been replaced by a new one; only
        // remove the marker this guard owns.
        if state
            .in_flight
            .get(&self.key)
            .is_some_and(|current| Arc::ptr_eq(current, &self.waiter))
        {
            state.in_flight.remove(&self.key);
        }
        drop(state);
        *self
            .waiter
            .done
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        self.waiter.ready.notify_all();
    }
}

#[derive(Default)]
struct GitStatusCacheState {
    entries: HashMap<PathBuf, GitStatusCacheEntry>,
    in_flight: HashMap<PathBuf, Arc<GitStatusInFlight>>,
    /// Bumped on every cache invalidation. Identity-less in-flight probes
    /// compare `started_epoch` against this before publishing (see
    /// `GitStatusInFlight`).
    invalidation_epoch: u64,
}

static GIT_STATUS_CACHE: OnceLock<Mutex<GitStatusCacheState>> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static DERIVE_ROUTING_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ROUTING_CACHE_DERIVES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static DERIVE_ROUTING_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static DERIVE_ROUTING_DEPTH_LIMIT: std::cell::Cell<usize> = const { std::cell::Cell::new(2) };
    static ROUTING_CLOCK_OFFSET_MS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
type RoutingDeriveHook = Box<dyn FnOnce() + Send>;

#[cfg(test)]
static ROUTING_DERIVE_TEST_HOOK: OnceLock<Mutex<Option<RoutingDeriveHook>>> = OnceLock::new();

#[cfg(test)]
struct DeriveRoutingDepthGuard;

#[cfg(test)]
impl DeriveRoutingDepthGuard {
    fn enter() -> Self {
        let next = DERIVE_ROUTING_DEPTH.with(|depth| {
            let next = depth.get() + 1;
            depth.set(next);
            next
        });
        let guard = Self;
        let limit = DERIVE_ROUTING_DEPTH_LIMIT.with(std::cell::Cell::get);
        assert!(
            next <= limit,
            "re-entrant projects::derive_routing call on the same thread (depth {next} > limit {limit})"
        );
        guard
    }
}

#[cfg(test)]
impl Drop for DeriveRoutingDepthGuard {
    fn drop(&mut self) {
        DERIVE_ROUTING_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// Test-only depth-limit override. Its users are the Unix single-host tests,
/// so it stays out of Windows test builds where it would be dead code.
#[cfg(all(test, unix))]
struct DeriveRoutingDepthLimitGuard(usize);

#[cfg(all(test, unix))]
impl DeriveRoutingDepthLimitGuard {
    fn new(limit: usize) -> Self {
        let prev = DERIVE_ROUTING_DEPTH_LIMIT.with(|cell| cell.replace(limit));
        Self(prev)
    }
}

#[cfg(all(test, unix))]
impl Drop for DeriveRoutingDepthLimitGuard {
    fn drop(&mut self) {
        DERIVE_ROUTING_DEPTH_LIMIT.with(|cell| cell.set(self.0));
    }
}

#[cfg(test)]
static GIT_STATUS_PROBES: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();

/// Test-only per-root probe latency: `git_status_uncached` sleeps this long
/// before running the probe so a test can invalidate mid-flight.
#[cfg(test)]
static GIT_STATUS_PROBE_DELAY_MS: OnceLock<Mutex<HashMap<PathBuf, std::time::Duration>>> =
    OnceLock::new();

/// Park the next probe for `root` by `delay`. Pass `Duration::ZERO` (or drop
/// the entry) to release; tests clear the entry after the interleave ends.
#[cfg(test)]
pub(crate) fn set_git_status_probe_delay(root: &Path, delay: Option<std::time::Duration>) {
    let delays = GIT_STATUS_PROBE_DELAY_MS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = delays
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match delay {
        Some(value) => {
            map.insert(root.to_path_buf(), value);
        }
        None => {
            map.remove(root);
        }
    }
}

/// Test-only per-root wait bound: a waiter on `root`'s in-flight probe treats
/// the probe as dead after this long instead of the production bound. The
/// wedged/evicted-probe tests arm a tight bound for their own fixture root;
/// every other root keeps the production value so a slow-but-healthy probe
/// never spawns a parallel replacement probe.
#[cfg(test)]
static GIT_STATUS_WAIT_TIMEOUT_MS: OnceLock<Mutex<HashMap<PathBuf, std::time::Duration>>> =
    OnceLock::new();

/// Override the wait bound for one root; pass `None` to restore the
/// production default. Tests clear the entry when their interleave ends.
#[cfg(test)]
pub(crate) fn set_git_status_wait_timeout(root: &Path, timeout: Option<std::time::Duration>) {
    let timeouts = GIT_STATUS_WAIT_TIMEOUT_MS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = timeouts
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match timeout {
        Some(value) => {
            map.insert(root.to_path_buf(), value);
        }
        None => {
            map.remove(root);
        }
    }
}

#[cfg(test)]
fn git_status_wait_timeout(root: &Path) -> std::time::Duration {
    GIT_STATUS_WAIT_TIMEOUT_MS
        .get()
        .and_then(|timeouts| {
            timeouts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(root)
                .copied()
        })
        .unwrap_or(GIT_STATUS_WAIT_TIMEOUT)
}

#[cfg(not(test))]
fn git_status_wait_timeout(_root: &Path) -> std::time::Duration {
    GIT_STATUS_WAIT_TIMEOUT
}

/// Test-only identity sequence: the next calls to `repo_identity_for(root)`
/// return the queued paths instead of resolving the filesystem. A test uses it
/// to model an alias that resolves to one repository when a probe registers and
/// to a different one when the probe runs (Codex 7333351788 blocking 3).
#[cfg(test)]
static GIT_STATUS_IDENTITY_SEQUENCE: OnceLock<Mutex<HashMap<PathBuf, Vec<PathBuf>>>> =
    OnceLock::new();

#[cfg(test)]
pub(crate) fn set_git_status_identity_sequence(
    root: &Path,
    identities: impl IntoIterator<Item = PathBuf>,
) {
    let sequences = GIT_STATUS_IDENTITY_SEQUENCE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = sequences
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let queue = identities.into_iter().collect::<Vec<_>>();
    if queue.is_empty() {
        map.remove(root);
    } else {
        map.insert(root.to_path_buf(), queue);
    }
}

/// Serve one queued identity for `root`, if a test armed a sequence. The queue
/// is consumed from the front and removed when exhausted, so normal resolution
/// resumes by itself.
#[cfg(test)]
fn queued_git_status_identity(root: &Path) -> Option<PathBuf> {
    let sequences = GIT_STATUS_IDENTITY_SEQUENCE.get()?;
    let mut map = sequences
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let queue = map.get_mut(root)?;
    let next = queue.remove(0);
    let exhausted = queue.is_empty();
    if exhausted {
        map.remove(root);
    }
    Some(next)
}

#[cfg(test)]
pub(crate) fn reset_git_status_probe_count(root: &Path) {
    if let Some(probes) = GIT_STATUS_PROBES.get() {
        probes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(root);
    }
}

#[cfg(test)]
pub(crate) fn git_status_probe_count(root: &Path) -> usize {
    GIT_STATUS_PROBES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(root)
        .copied()
        .unwrap_or(0)
}

#[cfg(test)]
fn git_status_cache_has(root: &Path) -> bool {
    assert!(
        crate::test_env::lock_is_owned_by_current_thread(),
        "git_status_cache_has assertion outside a held test_env::lock() guard"
    );
    GIT_STATUS_CACHE
        .get_or_init(|| Mutex::new(GitStatusCacheState::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entries
        .contains_key(root)
}

/// Count cache entries that belong to `root`, regardless of expiry: a key
/// sharing a path prefix with it, a key whose canonical spelling equals its
/// canonical path, or an entry recorded under the same repository identity.
/// Expired-but-kept entries keep counting, so a retained entry stays `>= 1`
/// even when an observation point outlasts the TTL, while a dropped entry
/// reads `0`. Scoping keeps parallel tests' roots from polluting the count.
#[cfg(test)]
pub(crate) fn git_status_cache_entry_count_for(root: &Path) -> usize {
    let identity = std::fs::canonicalize(root).ok();
    GIT_STATUS_CACHE
        .get()
        .map(|cache| {
            cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .entries
                .iter()
                .filter(|(key, entry)| {
                    root.starts_with(key.as_path())
                        || key.starts_with(root)
                        || identity.as_ref().is_some_and(|identity| {
                            entry.repo_identity.as_ref() == Some(identity)
                                || std::fs::canonicalize(key.as_path()).ok().as_ref()
                                    == Some(identity)
                        })
                })
                .count()
        })
        .unwrap_or_default()
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ProjectInfo {
    pub root: PathBuf,
    pub vcs: Option<&'static str>,
    pub managed: bool,
    pub dirty: bool,
    pub changed_files: usize,
    pub git_status_observed: bool,
    pub git_status_source: Option<&'static str>,
    pub pane_ids: Vec<String>,
    pub cwds: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct ProjectTopology {
    pub projects: BTreeMap<PathBuf, ProjectInfo>,
    pub pane_to_workspace: HashMap<String, String>,
}

/// Derive project routing for a runtime backend from its authoritative root source.
///
/// - `RuntimeBackend::None`: builds [`ProjectTopology`] exclusively from validated
///   `workspace_roots` (Git root iff verified git toplevel; otherwise operational-only
///   root). Empty `workspace_roots` yields an empty topology (never falls back to
///   `cwd` or `HOME`).
/// - `RuntimeBackend::Tui` / `RuntimeBackend::HerdrCore`: returns the exact
///   snapshot-derived topology (never merges `workspace_roots`).
pub fn derive_routing_for_backend(
    backend: crate::config::RuntimeBackend,
    snapshot: Option<&Value>,
    workspace_roots: &[String],
) -> Result<ProjectTopology, String> {
    match backend {
        crate::config::RuntimeBackend::None => {
            let roots = validate_workspace_roots(workspace_roots)?;
            let mut projects = BTreeMap::new();
            for root in roots {
                let (vcs, managed) = if is_verified_git_toplevel(&root) {
                    (Some("git"), true)
                } else {
                    (None, false)
                };
                projects.insert(
                    root.clone(),
                    ProjectInfo {
                        root: root.clone(),
                        vcs,
                        managed,
                        dirty: false,
                        changed_files: 0,
                        git_status_observed: false,
                        git_status_source: None,
                        pane_ids: Vec::new(),
                        cwds: vec![root],
                    },
                );
            }
            Ok(ProjectTopology {
                projects,
                pane_to_workspace: HashMap::new(),
            })
        }
        crate::config::RuntimeBackend::Tui | crate::config::RuntimeBackend::HerdrCore => {
            Ok(snapshot.map(derive_routing).unwrap_or_default())
        }
    }
}

/// Validate configured `workspace_roots` once at the boundary: non-empty,
/// control-free, absolute, `..`-free, existing canonical directories,
/// deduplicated, and safe under `fs_security` (`HOME`/ancestors, secret paths,
/// macOS TCC-protected folders). Invalid entries fail closed with a clear error.
pub(crate) fn validate_workspace_roots(raw_roots: &[String]) -> Result<Vec<PathBuf>, String> {
    if raw_roots.is_empty() {
        return Ok(Vec::new());
    }
    if home_dir().is_none() {
        return Err(
            "unsafe workspace_roots: HOME directory is not set; cannot verify HOME ancestry or protected-path safety"
                .to_owned(),
        );
    }

    let mut seen = BTreeSet::new();
    let mut validated = Vec::with_capacity(raw_roots.len());
    for raw in raw_roots {
        if raw.is_empty() || raw.chars().any(char::is_control) {
            return Err(format!(
                "invalid workspace_roots entry '{raw}': must be non-empty and free of control characters"
            ));
        }
        let path = Path::new(raw);
        if !path.is_absolute() {
            return Err(format!(
                "invalid workspace_roots entry '{raw}': must be an absolute directory path"
            ));
        }
        if path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            return Err(format!(
                "invalid workspace_roots entry '{raw}': must not contain '..'"
            ));
        }
        if crate::fs_security::denied_secret_path(path) {
            return Err(format!(
                "unsafe workspace_roots entry '{raw}': secret/credential paths are denied"
            ));
        }
        if crate::macos_permissions::is_protected_user_path_lexical(path) {
            return Err(format!(
                "unsafe workspace_roots entry '{raw}': macOS TCC-protected folders (Documents/Desktop/Downloads) are not allowed in workspace_roots"
            ));
        }

        let real = canonicalize_workspace_root(path, raw)?;
        if crate::fs_security::denied_secret_path(&real) {
            return Err(format!(
                "unsafe workspace_roots entry '{raw}': resolved path '{}' is a denied secret/credential path",
                real.display()
            ));
        }
        #[cfg(target_os = "macos")]
        match crate::macos_permissions::check_resolved_user_path(&real) {
            crate::macos_permissions::ProtectedPathCheck::Ordinary => {}
            crate::macos_permissions::ProtectedPathCheck::Protected => {
                return Err(format!(
                    "unsafe workspace_roots entry '{raw}': resolved path '{}' is inside a macOS TCC-protected folder",
                    real.display()
                ));
            }
            crate::macos_permissions::ProtectedPathCheck::TimedOut => {
                return Err(format!(
                    "unsafe workspace_roots entry '{raw}': HOME canonicalization timed out while verifying macOS TCC-protected path safety"
                ));
            }
        }
        if !real.is_dir() {
            return Err(format!(
                "invalid workspace_roots entry '{raw}': '{}' must be an existing directory",
                real.display()
            ));
        }

        let mut probe_projects = BTreeMap::new();
        probe_projects.insert(
            real.clone(),
            ProjectInfo {
                root: real.clone(),
                vcs: None,
                managed: false,
                dirty: false,
                changed_files: 0,
                git_status_observed: false,
                git_status_source: None,
                pane_ids: Vec::new(),
                cwds: vec![real.clone()],
            },
        );
        let probe = ProjectTopology {
            projects: probe_projects,
            pane_to_workspace: HashMap::new(),
        };
        if !crate::fs_security::is_operational_root(&probe, &real) {
            return Err(format!(
                "unsafe workspace_roots entry '{raw}': resolved path '{}' is rejected by fs_security (HOME, HOME ancestor, or unsafe path)",
                real.display()
            ));
        }

        if seen.insert(real.clone()) {
            validated.push(real);
        }
    }
    Ok(validated)
}

fn canonicalize_workspace_root(path: &Path, raw: &str) -> Result<PathBuf, String> {
    #[cfg(target_os = "macos")]
    {
        match crate::macos_permissions::bounded_real_path(path) {
            crate::macos_permissions::BoundedRealPath::Resolved(real) => Ok(real),
            crate::macos_permissions::BoundedRealPath::NotFound => Err(format!(
                "invalid workspace_roots entry '{raw}': directory does not exist"
            )),
            crate::macos_permissions::BoundedRealPath::TimedOut => Err(format!(
                "unsafe workspace_roots entry '{raw}': canonicalization timed out (macOS TCC-protected or slow path)"
            )),
            crate::macos_permissions::BoundedRealPath::Failed => Err(format!(
                "invalid workspace_roots entry '{raw}': cannot resolve directory path"
            )),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::fs::canonicalize(path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                format!("invalid workspace_roots entry '{raw}': directory does not exist")
            } else {
                format!("invalid workspace_roots entry '{raw}': cannot resolve directory: {error}")
            }
        })
    }
}

fn is_verified_git_toplevel(real: &Path) -> bool {
    if !real.join(".git").exists() {
        return false;
    }
    let Some(output) = run_git(real, &["rev-parse", "--show-toplevel"], GIT_STATUS_TIMEOUT) else {
        return false;
    };
    if !output.success {
        return false;
    }
    let trimmed = String::from_utf8_lossy(&output.stdout);
    let trimmed = trimmed.trim();
    if trimmed.is_empty() {
        return false;
    }
    std::fs::canonicalize(Path::new(trimmed))
        .ok()
        .is_some_and(|top| top == real)
}

pub fn derive(snapshot: &Value) -> ProjectTopology {
    derive_inner(snapshot, true)
}

/// Derive project routing without running `git status` for dirty enrichment.
///
/// Security gates and busy-agent routing only need the managed Git root and
/// pane/workspace ownership. Keeping that path separate avoids paying for a
/// full repository status scan on every file read, write, grep, or exec gate.
///
/// Callers that need both managed-root validation and busy-agent checks in
/// the same request should derive once and pass the topology through
/// `fs_security` / `mutation` helpers so the same snapshot identity is not
/// recomputed.
pub fn derive_routing(snapshot: &Value) -> ProjectTopology {
    #[cfg(test)]
    let _depth_guard = DeriveRoutingDepthGuard::enter();
    #[cfg(test)]
    DERIVE_ROUTING_CALLS.with(|count| count.set(count.get() + 1));
    derive_inner(snapshot, false)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CachedTopologyMeta {
    pub(crate) id: u64,
    pub(crate) expires_at: Instant,
}

pub(crate) struct CachedTopology {
    pub(crate) topology: Arc<ProjectTopology>,
    pub(crate) cache_meta: Option<CachedTopologyMeta>,
}

pub(crate) fn routing_cache_now() -> Instant {
    #[cfg(test)]
    {
        cache_now() + Duration::from_millis(ROUTING_CLOCK_OFFSET_MS.with(std::cell::Cell::get))
    }
    #[cfg(not(test))]
    {
        Instant::now()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RoutingFingerprint {
    declared_roots: Vec<(String, PathBuf)>,
    protected_repo_storage: Vec<PathBuf>,
    pane_to_workspace: Vec<(String, String)>,
    pane_cwds: Vec<(String, PathBuf)>,
    home: Option<PathBuf>,
    process_cwd: Option<PathBuf>,
    is_broker_child: bool,
    in_process_readonly_enabled: bool,
    managed_host_protected_roots_ready: bool,
}

#[derive(Debug, Clone)]
struct OrdinaryGitWitness {
    #[cfg(target_os = "macos")]
    cwd: PathBuf,
    no_git_dirs: Vec<PathBuf>,
    git_root: Option<PathBuf>,
    stopped_at_protected: Option<PathBuf>,
}

impl OrdinaryGitWitness {
    fn is_valid(&self, is_broker_child: bool) -> bool {
        #[cfg(target_os = "macos")]
        if !is_broker_child
            && !is_herdr_managed_worktree(&self.cwd)
            && crate::macos_permissions::is_protected_user_path(&self.cwd)
        {
            return false;
        }
        #[cfg(not(target_os = "macos"))]
        let _ = is_broker_child;

        if let Some(stopped) = &self.stopped_at_protected
            && !crate::macos_permissions::runtime_must_not_probe(stopped)
        {
            return false;
        }

        for dir in &self.no_git_dirs {
            if crate::macos_permissions::runtime_must_not_probe(dir) {
                return false;
            }
            if dir.join(".git").exists() {
                return false;
            }
        }

        if let Some(git_root) = &self.git_root {
            if crate::macos_permissions::runtime_must_not_probe(git_root) {
                return false;
            }
            if !git_root.join(".git").exists() {
                return false;
            }
        }

        true
    }
}

#[derive(Debug, Clone)]
struct RoutingWitness {
    ordinary_git: Vec<OrdinaryGitWitness>,
    uses_broker_toplevel: bool,
    git_status_invalidation_epoch: u64,
}

struct RoutingCacheEntry {
    id: u64,
    expires_at: Instant,
    topology: Arc<ProjectTopology>,
    witness: RoutingWitness,
}

struct RoutingCacheState {
    entries: HashMap<RoutingFingerprint, RoutingCacheEntry>,
    next_id: u64,
    clear_epoch: u64,
}

impl Default for RoutingCacheState {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            next_id: 1,
            clear_epoch: 0,
        }
    }
}

static ROUTING_CACHE: OnceLock<Mutex<RoutingCacheState>> = OnceLock::new();

pub fn derive_routing_cached(snapshot: &Value) -> Arc<ProjectTopology> {
    derive_routing_cached_with_meta(snapshot).topology
}

pub(crate) fn derive_routing_cached_with_meta(snapshot: &Value) -> CachedTopology {
    if crate::tcc_broker::is_in_process_broker_dispatch() {
        return CachedTopology {
            topology: Arc::new(derive_routing(snapshot)),
            cache_meta: None,
        };
    }

    let fingerprint = build_routing_fingerprint(snapshot);
    let cache = ROUTING_CACHE.get_or_init(|| Mutex::new(RoutingCacheState::default()));
    let now = routing_cache_now();

    let hit = {
        let state = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .entries
            .get(&fingerprint)
            .filter(|entry| entry.expires_at > now)
            .map(|entry| {
                (
                    entry.topology.clone(),
                    entry.id,
                    entry.expires_at,
                    entry.witness.clone(),
                )
            })
    };

    if let Some((topology, id, expires_at, witness)) = hit {
        let epoch_valid = !witness.uses_broker_toplevel
            || git_status_invalidation_epoch() == witness.git_status_invalidation_epoch;
        let fs_valid = epoch_valid
            && witness
                .ordinary_git
                .iter()
                .all(|item| item.is_valid(fingerprint.is_broker_child));
        if fs_valid {
            return CachedTopology {
                topology,
                cache_meta: Some(CachedTopologyMeta { id, expires_at }),
            };
        }
    }

    let started_clear_epoch = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear_epoch;
    let started_git_epoch = git_status_invalidation_epoch();
    let started_at = routing_cache_now();

    #[cfg(test)]
    let _depth_guard = DeriveRoutingDepthGuard::enter();
    #[cfg(test)]
    ROUTING_CACHE_DERIVES.with(|count| count.set(count.get() + 1));

    let (topology, witness, broker_expires_cap, cacheable) =
        derive_inner_for_cache(snapshot, started_at, started_git_epoch);
    let topology = Arc::new(topology);

    #[cfg(test)]
    if let Some(hook) = ROUTING_DERIVE_TEST_HOOK
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
    {
        hook();
    }

    let base_expires = started_at + ROUTING_CACHE_TTL;
    let expires_at = broker_expires_cap.map_or(base_expires, |cap| base_expires.min(cap));
    let git_epoch_ok =
        !witness.uses_broker_toplevel || git_status_invalidation_epoch() == started_git_epoch;
    let now_after = routing_cache_now();

    if !cacheable || !git_epoch_ok || now_after >= expires_at {
        return CachedTopology {
            topology,
            cache_meta: None,
        };
    }

    let mut state = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.clear_epoch != started_clear_epoch {
        return CachedTopology {
            topology,
            cache_meta: None,
        };
    }
    if state.entries.len() >= ROUTING_CACHE_CAP && !state.entries.contains_key(&fingerprint) {
        state
            .entries
            .retain(|_, entry| entry.expires_at > now_after);
        if state.entries.len() >= ROUTING_CACHE_CAP && !state.entries.contains_key(&fingerprint) {
            state.entries.clear();
        }
    }
    let id = state.next_id;
    state.next_id = state.next_id.saturating_add(1);
    state.entries.insert(
        fingerprint,
        RoutingCacheEntry {
            id,
            expires_at,
            topology: topology.clone(),
            witness,
        },
    );

    CachedTopology {
        topology,
        cache_meta: Some(CachedTopologyMeta { id, expires_at }),
    }
}

#[cfg(test)]
pub(crate) struct RoutingClockGuard {
    previous: u64,
}

#[cfg(test)]
impl RoutingClockGuard {
    pub(crate) fn new() -> Self {
        let previous = ROUTING_CLOCK_OFFSET_MS.with(std::cell::Cell::get);
        Self { previous }
    }

    pub(crate) fn advance(&self, by: Duration) {
        ROUTING_CLOCK_OFFSET_MS
            .with(|cell| cell.set(cell.get().saturating_add(by.as_millis() as u64)));
    }
}

#[cfg(test)]
impl Drop for RoutingClockGuard {
    fn drop(&mut self) {
        ROUTING_CLOCK_OFFSET_MS.with(|cell| cell.set(self.previous));
    }
}

#[cfg(test)]
pub(crate) fn routing_cache_derive_count() -> usize {
    ROUTING_CACHE_DERIVES.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(crate) fn reset_routing_cache_derive_count() {
    ROUTING_CACHE_DERIVES.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn routing_cache_len() -> usize {
    ROUTING_CACHE
        .get()
        .map(|cache| {
            cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .entries
                .len()
        })
        .unwrap_or(0)
}

#[cfg(test)]
pub(crate) fn clear_routing_cache_for_tests() {
    assert!(
        crate::test_env::lock_is_owned_by_current_thread(),
        "clear_routing_cache_for_tests outside a held test_env::lock() guard"
    );
    if let Some(cache) = ROUTING_CACHE.get() {
        let mut state = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.entries.clear();
        state.clear_epoch = state.clear_epoch.saturating_add(1);
    }
}

#[cfg(test)]
pub(crate) fn set_next_routing_derive_hook(hook: Option<Box<dyn FnOnce() + Send>>) {
    *ROUTING_DERIVE_TEST_HOOK
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = hook;
}

/// Broker input for directories a non-TUI source has already proven.
///
/// `derive_inner` and the TCC broker both read pane cwds from a snapshot.
/// This projection carries only proven cwds and optional busy-agent rows
/// referencing those panes (never `cwd` or `workspace_id` on an agent row,
/// and never a worktree declaration). Callers must not put a TUI observation
/// in here. [`derive_routing`] then applies the same Git and operational-root
/// rules the TUI path uses.
pub fn proven_cwd_broker_snapshot_with_agents(
    cwds: &[(String, PathBuf)],
    agents: &[Value],
) -> Value {
    let panes = cwds
        .iter()
        .map(|(id, cwd)| {
            json!({
                "pane_id": id,
                "cwd": cwd.to_string_lossy(),
            })
        })
        .collect::<Vec<_>>();
    json!({
        "panes": panes,
        "agents": agents,
        "workspaces": [],
    })
}

/// Core `herdr_exec` snapshot projection: proven local cwds with layout-verified
/// workspace bindings (`workspace_id` only, never space names/labels), working
/// agent rows (never carrying `cwd` or `workspace_id`), and verified local space
/// entries.
pub fn proven_cwd_broker_snapshot_with_workspaces(
    panes: &[(String, Option<String>, PathBuf)],
    agents: &[Value],
    workspaces: &[Value],
) -> Value {
    let panes = panes
        .iter()
        .map(|(id, workspace_id, cwd)| match workspace_id {
            Some(workspace_id) => json!({
                "pane_id": id,
                "workspace_id": workspace_id,
                "cwd": cwd.to_string_lossy(),
            }),
            None => json!({
                "pane_id": id,
                "cwd": cwd.to_string_lossy(),
            }),
        })
        .collect::<Vec<_>>();
    json!({
        "panes": panes,
        "agents": agents,
        "workspaces": workspaces,
    })
}

#[cfg(test)]
#[allow(dead_code)]
pub fn proven_cwd_broker_snapshot(cwds: &[(String, PathBuf)]) -> Value {
    proven_cwd_broker_snapshot_with_agents(cwds, &[])
}

#[cfg(test)]
pub(crate) fn derive_routing_call_count() -> usize {
    DERIVE_ROUTING_CALLS.with(|count| count.get())
}

#[cfg(test)]
pub(crate) fn reset_derive_routing_call_count() {
    DERIVE_ROUTING_CALLS.with(|count| count.set(0));
}

fn derive_inner(snapshot: &Value, include_git_status: bool) -> ProjectTopology {
    let pane_to_workspace = pane_workspaces(snapshot);
    let pane_cwds = pane_cwds(snapshot);
    let declared_roots = declared_workspace_roots(snapshot);
    let home = home_dir();

    let mut grouped =
        BTreeMap::<PathBuf, (Option<&'static str>, BTreeSet<String>, BTreeSet<PathBuf>)>::new();
    for (pane_id, cwd) in pane_cwds {
        let git_root = declared_git_root(&pane_id, &cwd, &pane_to_workspace, &declared_roots)
            .or_else(|| git_toplevel_tcc_safe(snapshot, &cwd));
        let (root, vcs) = match git_root {
            Some(root) => (root, Some("git")),
            None => (cwd.clone(), None),
        };
        let entry = grouped
            .entry(root.clone())
            .or_insert_with(|| (vcs, BTreeSet::new(), BTreeSet::new()));
        entry.1.insert(pane_id.clone());
        entry.2.insert(cwd);
    }

    let statuses = if include_git_status {
        let status_roots = grouped
            .iter()
            .filter_map(|(root, (vcs, _, _))| {
                let managed = vcs.is_some() && !is_unmanaged_root(root, home.as_deref());
                managed.then_some(root.clone())
            })
            .collect::<Vec<_>>();
        git_statuses(snapshot, &status_roots)
    } else {
        HashMap::new()
    };

    let projects = grouped
        .into_iter()
        .map(|(root, (vcs, pane_ids, cwds))| {
            let managed = vcs.is_some() && !is_unmanaged_root(&root, home.as_deref());
            let status = statuses.get(&root);
            let (dirty, changed_files) = status
                .map(|status| (status.dirty, status.changed_files))
                .unwrap_or((false, 0));
            let info = ProjectInfo {
                root: root.clone(),
                vcs,
                managed,
                dirty,
                changed_files,
                git_status_observed: status.is_some(),
                git_status_source: status.map(|status| status.source),
                pane_ids: pane_ids.into_iter().collect(),
                cwds: cwds.into_iter().collect(),
            };
            (root, info)
        })
        .collect();

    ProjectTopology {
        projects,
        pane_to_workspace,
    }
}

fn build_routing_fingerprint(snapshot: &Value) -> RoutingFingerprint {
    let mut declared_roots: Vec<(String, PathBuf)> =
        declared_workspace_roots(snapshot).into_iter().collect();
    declared_roots.sort();

    let mut protected_repo_storage: Vec<PathBuf> = array(snapshot, "workspaces")
        .iter()
        .filter_map(|workspace| {
            let worktree = workspace.get("worktree")?.as_object()?;
            let checkout = worktree
                .get("checkout_path")
                .and_then(Value::as_str)
                .or_else(|| worktree.get("path").and_then(Value::as_str))?;
            let protected_repo = ["repo_key", "repo_root"]
                .into_iter()
                .filter_map(|field| worktree.get(field).and_then(Value::as_str))
                .any(|repo_path| {
                    crate::macos_permissions::is_protected_user_path_lexical(Path::new(repo_path))
                });
            protected_repo.then(|| PathBuf::from(checkout))
        })
        .collect();
    protected_repo_storage.sort();
    protected_repo_storage.dedup();

    let mut pane_to_workspace: Vec<(String, String)> =
        pane_workspaces(snapshot).into_iter().collect();
    pane_to_workspace.sort();

    let pane_cwds_map = pane_cwds(snapshot);
    let has_relative_cwd = pane_cwds_map.values().any(|cwd| !cwd.is_absolute());
    let pane_cwds: Vec<(String, PathBuf)> = pane_cwds_map.into_iter().collect();

    RoutingFingerprint {
        declared_roots,
        protected_repo_storage,
        pane_to_workspace,
        pane_cwds,
        home: home_dir(),
        process_cwd: has_relative_cwd
            .then(|| std::env::current_dir().ok())
            .flatten(),
        is_broker_child: crate::tcc_broker::is_broker_child_process(),
        in_process_readonly_enabled: crate::tcc_broker::in_process_readonly_enabled(),
        managed_host_protected_roots_ready:
            crate::tcc_auth::managed_host_protected_roots_ready_cached(),
    }
}

fn derive_inner_for_cache(
    snapshot: &Value,
    started_at: Instant,
    started_git_epoch: u64,
) -> (ProjectTopology, RoutingWitness, Option<Instant>, bool) {
    let pane_to_workspace = pane_workspaces(snapshot);
    let pane_cwds = pane_cwds(snapshot);
    let declared_roots = declared_workspace_roots(snapshot);
    let home = home_dir();

    let mut ordinary_witnesses: BTreeMap<PathBuf, OrdinaryGitWitness> = BTreeMap::new();
    let mut uses_broker_toplevel = false;
    let mut broker_expires_cap: Option<Instant> = None;
    let mut cacheable = true;

    let mut grouped =
        BTreeMap::<PathBuf, (Option<&'static str>, BTreeSet<String>, BTreeSet<PathBuf>)>::new();
    for (pane_id, cwd) in pane_cwds {
        let git_root = if let Some(root) =
            declared_git_root(&pane_id, &cwd, &pane_to_workspace, &declared_roots)
        {
            Some(root)
        } else if should_use_broker_for_toplevel(snapshot, &cwd) {
            uses_broker_toplevel = true;
            if !implicit_broker_git_probe_allowed(snapshot, &cwd) {
                let cap = started_at + BROKER_ROUTING_CACHE_TTL;
                broker_expires_cap = Some(broker_expires_cap.map_or(cap, |prev| prev.min(cap)));
                None
            } else {
                let root = cached_git_status(snapshot, &cwd).map(|status| status.root);
                match git_status_entry_remaining_ttl(&cwd) {
                    Some(remaining) => {
                        let cap = (started_at + BROKER_ROUTING_CACHE_TTL)
                            .min(routing_cache_now() + remaining);
                        broker_expires_cap =
                            Some(broker_expires_cap.map_or(cap, |prev| prev.min(cap)));
                    }
                    None => {
                        cacheable = false;
                    }
                }
                root
            }
        } else {
            let (root, witness) = git_toplevel_with_witness(&cwd);
            ordinary_witnesses.entry(cwd.clone()).or_insert(witness);
            root
        };

        let (root, vcs) = match git_root {
            Some(root) => (root, Some("git")),
            None => (cwd.clone(), None),
        };
        let entry = grouped
            .entry(root.clone())
            .or_insert_with(|| (vcs, BTreeSet::new(), BTreeSet::new()));
        entry.1.insert(pane_id.clone());
        entry.2.insert(cwd);
    }

    let projects = grouped
        .into_iter()
        .map(|(root, (vcs, pane_ids, cwds))| {
            let managed = vcs.is_some() && !is_unmanaged_root(&root, home.as_deref());
            let info = ProjectInfo {
                root: root.clone(),
                vcs,
                managed,
                dirty: false,
                changed_files: 0,
                git_status_observed: false,
                git_status_source: None,
                pane_ids: pane_ids.into_iter().collect(),
                cwds: cwds.into_iter().collect(),
            };
            (root, info)
        })
        .collect();

    let topology = ProjectTopology {
        projects,
        pane_to_workspace,
    };
    let witness = RoutingWitness {
        ordinary_git: ordinary_witnesses.into_values().collect(),
        uses_broker_toplevel,
        git_status_invalidation_epoch: started_git_epoch,
    };
    (topology, witness, broker_expires_cap, cacheable)
}

fn declared_workspace_roots(snapshot: &Value) -> HashMap<String, PathBuf> {
    array(snapshot, "workspaces")
        .iter()
        .filter_map(|workspace| {
            let workspace_id = workspace.get("workspace_id")?.as_str()?;
            let worktree = workspace.get("worktree")?.as_object()?;
            let root = worktree
                .get("checkout_path")
                .and_then(Value::as_str)
                .or_else(|| worktree.get("path").and_then(Value::as_str))?;
            let root = PathBuf::from(root);
            root.is_absolute().then(|| (workspace_id.to_owned(), root))
        })
        .collect()
}

fn declared_git_root(
    pane_id: &str,
    cwd: &Path,
    pane_to_workspace: &HashMap<String, String>,
    declared_roots: &HashMap<String, PathBuf>,
) -> Option<PathBuf> {
    if let Some(root) = pane_to_workspace
        .get(pane_id)
        .and_then(|workspace| declared_roots.get(workspace))
        .filter(|root| cwd.starts_with(root))
    {
        return Some(root.clone());
    }

    declared_roots
        .values()
        .filter(|root| cwd.starts_with(root))
        .max_by_key(|root| root.components().count())
        .cloned()
}

pub fn workspaces_for_root(topology: &ProjectTopology, root: &Path) -> Vec<String> {
    let mut workspaces = topology
        .projects
        .get(root)
        .map(|project| {
            project
                .pane_ids
                .iter()
                .filter_map(|pane| topology.pane_to_workspace.get(pane))
                .cloned()
                .collect::<BTreeSet<_>>()
        })
        .unwrap_or_default()
        .into_iter()
        .collect::<Vec<_>>();
    workspaces.sort();
    workspaces
}

pub fn projects_for_workspace(topology: &ProjectTopology, workspace_id: &str) -> Vec<ProjectInfo> {
    let mut projects = topology
        .projects
        .values()
        .filter(|project| {
            project.pane_ids.iter().any(|pane| {
                topology
                    .pane_to_workspace
                    .get(pane)
                    .is_some_and(|workspace| workspace == workspace_id)
            })
        })
        .cloned()
        .collect::<Vec<_>>();
    projects.sort_by(|left, right| left.root.cmp(&right.root));
    projects
}

fn pane_workspaces(snapshot: &Value) -> HashMap<String, String> {
    let mut result = HashMap::new();
    for key in ["agents", "panes"] {
        for item in array(snapshot, key) {
            let Some(pane_id) = item.get("pane_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(workspace_id) = item.get("workspace_id").and_then(Value::as_str) else {
                continue;
            };
            result
                .entry(pane_id.to_owned())
                .or_insert_with(|| workspace_id.to_owned());
        }
    }
    result
}

fn pane_cwds(snapshot: &Value) -> BTreeMap<String, PathBuf> {
    let mut result = BTreeMap::new();
    for key in ["agents", "panes"] {
        for item in array(snapshot, key) {
            let Some(pane_id) = item.get("pane_id").and_then(Value::as_str) else {
                continue;
            };
            let cwd = item
                .get("cwd")
                .and_then(Value::as_str)
                .or_else(|| item.get("foreground_cwd").and_then(Value::as_str));
            let Some(cwd) = cwd else {
                continue;
            };
            result
                .entry(pane_id.to_owned())
                .or_insert_with(|| PathBuf::from(cwd));
        }
    }
    result
}

fn git_toplevel(cwd: &Path) -> Option<PathBuf> {
    let mut current = absolute_path(cwd)?;
    loop {
        // Never probe a macOS privacy-protected folder from the rotating
        // runtime: the first `.git` lookup inside Documents/Desktop/Downloads
        // can block this thread on a consent prompt. Callers that need a
        // protected root resolve it through the stable broker instead.
        if crate::macos_permissions::runtime_must_not_probe(&current) {
            return None;
        }
        if current.join(".git").exists() {
            return Some(current);
        }
        if !current.pop() {
            break;
        }
    }

    None
}

fn git_toplevel_with_witness(cwd: &Path) -> (Option<PathBuf>, OrdinaryGitWitness) {
    let mut no_git_dirs = Vec::new();
    let Some(mut current) = absolute_path(cwd) else {
        return (
            None,
            OrdinaryGitWitness {
                #[cfg(target_os = "macos")]
                cwd: cwd.to_path_buf(),
                no_git_dirs,
                git_root: None,
                stopped_at_protected: None,
            },
        );
    };
    loop {
        if crate::macos_permissions::runtime_must_not_probe(&current) {
            return (
                None,
                OrdinaryGitWitness {
                    #[cfg(target_os = "macos")]
                    cwd: cwd.to_path_buf(),
                    no_git_dirs,
                    git_root: None,
                    stopped_at_protected: Some(current),
                },
            );
        }
        if current.join(".git").exists() {
            return (
                Some(current.clone()),
                OrdinaryGitWitness {
                    #[cfg(target_os = "macos")]
                    cwd: cwd.to_path_buf(),
                    no_git_dirs,
                    git_root: Some(current),
                    stopped_at_protected: None,
                },
            );
        }
        no_git_dirs.push(current.clone());
        if !current.pop() {
            break;
        }
    }

    (
        None,
        OrdinaryGitWitness {
            #[cfg(target_os = "macos")]
            cwd: cwd.to_path_buf(),
            no_git_dirs,
            git_root: None,
            stopped_at_protected: None,
        },
    )
}

fn git_status_invalidation_epoch() -> u64 {
    GIT_STATUS_CACHE
        .get()
        .map(|cache| {
            cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .invalidation_epoch
        })
        .unwrap_or(0)
}

fn git_status_entry_remaining_ttl(key: &Path) -> Option<Duration> {
    let cache = GIT_STATUS_CACHE.get()?;
    let state = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let entry = state.entries.get(key)?;
    let now = cache_now();
    (entry.expires_at > now).then(|| entry.expires_at.saturating_duration_since(now))
}

fn git_toplevel_bounded(cwd: &Path) -> Option<PathBuf> {
    let mut current = absolute_path(cwd)?;
    loop {
        if crate::macos_permissions::runtime_must_not_probe(&current) {
            return None;
        }
        match crate::fs_security::resolve_bounded(&current.join(".git")) {
            crate::fs_security::ResolvedPath::Verified(_) => return Some(current),
            crate::fs_security::ResolvedPath::NotFound => {}
            crate::fs_security::ResolvedPath::Denied
            | crate::fs_security::ResolvedPath::TimedOut => return None,
        }
        if !current.pop() {
            break;
        }
    }

    None
}

fn git_toplevel_tcc_safe(snapshot: &Value, cwd: &Path) -> Option<PathBuf> {
    if should_use_broker_for_toplevel(snapshot, cwd) {
        if crate::tcc_broker::is_in_process_broker_dispatch() {
            // Inside in-process dispatch this thread is already running the
            // routing path: starting a probe would recurse into it, and
            // waiting on another thread's probe can strand the dispatch. Only
            // evidence that already exists may be read here, or — when the
            // host already holds valid cached TCC auth — a bounded `.git`
            // check without renewing auth.
            if let Some(status) = cached_git_status_read_only(cwd) {
                return Some(status.root);
            }
            if crate::tcc_auth::managed_host_protected_roots_ready_cached() {
                return git_toplevel_bounded(cwd);
            }
            return None;
        }
        if !implicit_broker_git_probe_allowed(snapshot, cwd) {
            return None;
        }
        return cached_git_status(snapshot, cwd).map(|status| status.root);
    }
    git_toplevel(cwd)
}

/// Read-only view of the published Git-status cache for `root`, applying the
/// same validity rule as [`cached_git_status`] without any of its side effects:
/// no probe registration, no `in_flight` write, no probe start, and no wait on
/// another thread's probe. `try_lock` keeps that last promise — a cache lock
/// held elsewhere is not a reason to block a caller that must not wait.
fn cached_git_status_read_only(root: &Path) -> Option<GitStatus> {
    let state = GIT_STATUS_CACHE.get()?.try_lock().ok()?;
    let entry = state.entries.get(root)?;
    if entry.expires_at > cache_now() {
        entry.value.clone()
    } else {
        None
    }
}

fn should_use_broker_for_toplevel(snapshot: &Value, cwd: &Path) -> bool {
    !is_herdr_managed_worktree(cwd) && should_use_stable_broker(snapshot, cwd)
}

#[derive(Debug, Clone)]
struct GitStatus {
    root: PathBuf,
    dirty: bool,
    changed_files: usize,
    source: &'static str,
    /// Canonical repository identity when the probe source can prove it —
    /// the broker supplies one for protected roots it can see and the
    /// runtime cannot. `None` keeps invalidation on path prefixes only.
    repo_identity: Option<PathBuf>,
}

fn git_statuses(snapshot: &Value, roots: &[PathBuf]) -> HashMap<PathBuf, GitStatus> {
    #[cfg(test)]
    let lock_token = crate::test_env::lock_token_if_owned();
    thread::scope(|scope| {
        let jobs = roots
            .iter()
            .map(|root| {
                let root = root.clone();
                scope.spawn(move || {
                    #[cfg(test)]
                    let _adopted_test_lock = crate::test_env::adopt_lock_token(lock_token);
                    let status = if should_use_stable_broker(snapshot, &root)
                        && !implicit_broker_git_probe_allowed(snapshot, &root)
                    {
                        None
                    } else {
                        cached_git_status(snapshot, &root)
                    };
                    (root, status)
                })
            })
            .collect::<Vec<_>>();

        jobs.into_iter()
            .filter_map(|job| job.join().ok())
            .filter_map(|(root, status)| status.map(|status| (root, status)))
            .collect()
    })
}

fn cached_git_status(snapshot: &Value, root: &Path) -> Option<GitStatus> {
    let key = root.to_path_buf();
    let cache = GIT_STATUS_CACHE.get_or_init(|| Mutex::new(GitStatusCacheState::default()));
    loop {
        let state = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = state.entries.get(&key)
            && entry.expires_at > cache_now()
        {
            return entry.value.clone();
        }
        if let Some(waiter) = state.in_flight.get(&key).cloned() {
            if waiter.owner == thread::current().id() {
                return None;
            }
            drop(state);
            let mut done = waiter
                .done
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            while !*done {
                let wait = waiter
                    .ready
                    .wait_timeout(done, git_status_wait_timeout(&key))
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                done = wait.0;
                if !(wait.1.timed_out() && !*done) {
                    continue;
                }
                // The probe is wedged past the bound: drop its marker so the
                // next waiter becomes the prober instead of blocking forever.
                drop(done);
                let mut state = cache
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state
                    .in_flight
                    .get(&key)
                    .is_some_and(|current| Arc::ptr_eq(current, &waiter))
                {
                    state.in_flight.remove(&key);
                    // Poison the evicted waiter too: its late result must be
                    // refused at the publish fence even if it raced a new
                    // probe's registration (Codex 7035056472 / Claude
                    // 7035902838 P1).
                    waiter
                        .invalidated
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    drop(state);
                    *waiter
                        .done
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
                    waiter.ready.notify_all();
                } else {
                    drop(state);
                }
                break;
            }
            continue;
        }
        drop(state);

        // Resolve the caller-visible path identity OUTSIDE the lock:
        // `repo_identity_for` may block up to ~500ms on macOS
        // (bounded_real_path worker round-trip) and must not stall every
        // cache reader or invalidation.
        let probe_identity = repo_identity_for(&key);
        let mut state = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Re-check under the lock: a concurrent probe may have published or
        // registered while the identity resolved above. Both cases fold back
        // into the top of the loop, which returns the fresh entry or joins
        // the existing waiter. Any invalidation that ran meanwhile is also
        // covered: it removed the entry and bumped `invalidation_epoch`.
        if let Some(entry) = state.entries.get(&key)
            && entry.expires_at > cache_now()
        {
            return entry.value.clone();
        }
        if state.in_flight.contains_key(&key) {
            drop(state);
            continue;
        }
        let waiter = Arc::new(GitStatusInFlight {
            owner: thread::current().id(),
            done: Mutex::new(false),
            ready: Condvar::new(),
            invalidated: std::sync::atomic::AtomicBool::new(false),
            repo_identity: probe_identity,
            started_epoch: state.invalidation_epoch,
        });
        state.in_flight.insert(key.clone(), waiter.clone());
        drop(state);

        // `guard` drops after the publish below (or on probe panic), removing
        // the marker and waking waiters.
        let guard = GitStatusProbeGuard {
            key: key.clone(),
            waiter: waiter.clone(),
        };
        let value = git_status_uncached(snapshot, root);
        let mut state = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // This waiter may have been evicted by a wait-timeout — or poisoned
        // directly — while the probe ran; it may publish only while it is
        // still the registered in-flight probe for this key AND unflagged
        // (Codex 7035056472 / Claude 7035902838 P1). Generation fence: an
        // identity-less probe cannot be matched to any write's repo
        // identity, so it may only publish when NO invalidation at all ran
        // during the probe — the write could have landed through an alias
        // the runtime cannot see (Codex 7030506844 P1). Probes with a
        // provable identity rely on the direct `invalidated` flag instead:
        // unrelated writes must not churn them.
        let registered = state
            .in_flight
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, &waiter));
        // Symlink-rebinding fence (Codex 7333351788 blocking 3): the identity
        // resolved before registration and the identity this probe reports must
        // agree when both are known. An alias rebound in between — or a
        // repository that moved while the probe ran — makes this status
        // describe a DIFFERENT repository than `key` names, so publishing it
        // would serve that repository's dirty state under the wrong key until
        // the next write or TTL. Nothing is cached; the caller still gets the
        // value it asked for.
        let status_identity = value
            .as_ref()
            .and_then(|status| status.repo_identity.as_ref());
        let rebound = matches!(
            (&waiter.repo_identity, status_identity),
            (Some(registered), Some(observed)) if registered != observed
        );
        // A probe that cannot re-confirm the identity it registered with is
        // unproven too: the write that landed meanwhile may be the one that
        // rebound the alias. Such a result keeps the conservative epoch fence.
        let identity_proven =
            matches!((&waiter.repo_identity, status_identity), (Some(_), Some(_)));
        let stale = !registered
            || waiter
                .invalidated
                .load(std::sync::atomic::Ordering::Relaxed)
            || rebound
            || (!identity_proven && state.invalidation_epoch != waiter.started_epoch);
        if !stale {
            let now = cache_now();
            // Evict expired entries for other roots opportunistically so the
            // map stays bounded by live roots rather than every root seen.
            state.entries.retain(|_, entry| entry.expires_at > now);
            let expires_at = now + GIT_STATUS_CACHE_TTL;
            state.entries.insert(
                key.clone(),
                GitStatusCacheEntry {
                    expires_at,
                    value: value.clone(),
                    // Prefer the status's repo identity (broker-supplied for
                    // protected roots the runtime may not resolve); the cwd
                    // identity is the fallback so a subdirectory probe keeps
                    // its own alias identity for prefix overlap matching.
                    repo_identity: value
                        .as_ref()
                        .and_then(|status| status.repo_identity.clone())
                        .or_else(|| waiter.repo_identity.clone()),
                },
            );
            if let Some(status) = &value {
                state.entries.insert(
                    status.root.clone(),
                    GitStatusCacheEntry {
                        expires_at,
                        value: Some(status.clone()),
                        repo_identity: status
                            .repo_identity
                            .clone()
                            .or_else(|| waiter.repo_identity.clone()),
                    },
                );
            }
        }
        drop(state);
        drop(guard);
        return value;
    }
}

/// The single entry point for local writes (fs edit/write/patch, exec, text
/// transfer, utility runs). A path the runtime may resolve becomes a canonical
/// identity outside the cache lock, so a write through one symlink alias also
/// drops entries cached under every other alias of the same repository. A path
/// the runtime may not probe, that no longer exists, or that cannot be resolved
/// carries no identity: only the keys around its own spelling are dropped. A
/// local write never clears the whole cache and never touches entries recorded
/// without an identity.
pub fn invalidate_git_status_cache_for_path(path: &Path) {
    #[cfg(test)]
    assert_narrow_test_invalidation("invalidate_git_status_cache_for_path", path, None);
    // Nothing has ever been probed (always true in a broker child), so there
    // is nothing to drop: skip the filesystem resolution entirely.
    if GIT_STATUS_CACHE.get().is_none() {
        return;
    }
    // Straight to the bounded resolution: a synchronous `path.exists()` used to
    // run first, so an alias into a slow or consent-gated mount could park the
    // write path before the bounded probe that exists to prevent exactly that
    // (Codex 7333351788 blocking 3). A path that is missing, unreadable, or
    // off-limits to this runtime now simply resolves to `None`, which is the
    // same identity-less outcome `exists()` produced.
    let identity = repo_identity_for(path);
    invalidate_git_status_cache_matching(path, identity.as_deref(), false);
}

/// An absolute, non-empty path carried in a broker result field. Anything
/// else (missing, `null`, empty, relative) is not evidence of a location.
pub(crate) fn absolute_path_field<'a>(value: &'a Value, field: &str) -> Option<&'a Path> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(Path::new)
        .filter(|path| path.is_absolute())
}

/// Drop cached status evidence after a write when the caller knows the
/// touched repository's caller-visible `root` and, when available, its
/// canonical `repo_identity`. A key or in-flight probe is dropped when it
/// shares a path prefix with `root` OR shares a canonical identity prefix
/// with `repo_identity`. Identities overlap bidirectionally because a probe
/// keyed on a subdirectory records that subdirectory's canonical path while
/// a write reports the repository root — both spellings of the same repo
/// must still match (#1023, Claude 7011094552). Entries and probes recorded
/// without an identity can never prove they belong to a DIFFERENT repo, so
/// once the write carries an identity they are dropped conservatively —
/// otherwise a `value=None` cache (e.g. a protected root whose broker probe
/// failed transiently) keeps serving pre-write state until TTL
/// (Codex 7037947948 P2). That rule is `drop_unidentified`: a broker result
/// names only one alias of the written repository, so it passes `true`; a
/// local write passes `false`, because entries it cannot identify belong to
/// paths it never touched and dropping them would clear unrelated status on
/// every write.
pub fn invalidate_git_status_cache_matching(
    root: &Path,
    repo_identity: Option<&Path>,
    drop_unidentified: bool,
) {
    #[cfg(test)]
    {
        assert_narrow_test_invalidation(
            "invalidate_git_status_cache_matching",
            root,
            repo_identity,
        );
        if drop_unidentified {
            assert!(
                crate::test_env::lock_is_owned_by_current_test(),
                "invalidate_git_status_cache_matching(drop_unidentified=true) outside a held test_env::lock() guard"
            );
        }
    }
    let Some(cache) = GIT_STATUS_CACHE.get() else {
        return;
    };
    let identity = repo_identity.map(PathBuf::from);
    let matches = |key: &Path, entry_identity: Option<&PathBuf>| {
        if root.starts_with(key) || key.starts_with(root) {
            return true;
        }
        let Some(identity) = &identity else {
            return false;
        };
        let Some(entry_identity) = entry_identity else {
            return drop_unidentified;
        };
        entry_identity.starts_with(identity) || identity.starts_with(entry_identity)
    };
    let mut state = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.invalidation_epoch += 1;
    state
        .entries
        .retain(|key, entry| !matches(key, entry.repo_identity.as_ref()));
    for (key, in_flight) in &state.in_flight {
        if matches(key, in_flight.repo_identity.as_ref()) {
            in_flight
                .invalidated
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Drop ALL cached status evidence and poison every in-flight probe. Bounded
/// and strictly conservative: used when a write completed but the responder
/// could not report the touched repository (an old broker response without
/// `repo_identity` — Codex 7030506844 P1). Any cache state retained past
/// that point could alias the write's root, so nothing is trusted.
pub fn invalidate_git_status_cache_all() {
    // A process-wide clear races every test that asserts a cache hit, so in
    // tests it must run under the same serialization guard those tests hold.
    // The credential is the holding test, including a blocking worker that
    // adopted that test's token. A busy mutex held by some other test is not
    // enough (Codex 7333351788 blocking 2).
    #[cfg(test)]
    assert!(
        crate::test_env::lock_is_owned_by_current_test(),
        "whole-cache clear outside a held test_env::lock() guard"
    );
    let Some(cache) = GIT_STATUS_CACHE.get() else {
        return;
    };
    let mut state = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.invalidation_epoch += 1;
    state.entries.clear();
    for in_flight in state.in_flight.values() {
        in_flight
            .invalidated
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}
fn git_status_uncached(snapshot: &Value, root: &Path) -> Option<GitStatus> {
    #[cfg(test)]
    let delay = GIT_STATUS_PROBE_DELAY_MS
        .get()
        .and_then(|delays| delays.lock().ok().and_then(|map| map.get(root).copied()));
    let result = if should_use_stable_broker(snapshot, root) {
        if crate::tcc_broker::is_in_process_broker_dispatch() {
            None
        } else {
            broker_git_status(snapshot, root)
        }
    } else {
        git_status_direct(root).map(|(dirty, changed_files)| GitStatus {
            root: root.to_path_buf(),
            dirty,
            changed_files,
            source: "local_git",
            repo_identity: repo_identity_for(root),
        })
    };
    #[cfg(test)]
    {
        *GIT_STATUS_PROBES
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(root.to_path_buf())
            .or_insert(0) += 1;
        // Controlled latency AFTER the probe computed: a test parks the
        // prober on its way to publish so it can invalidate mid-flight and
        // still distinguish the probe's (already captured) result from a
        // fresh re-probe. The publish fences exist for exactly this
        // interleave (#1023).
        if let Some(delay) = delay {
            std::thread::sleep(delay);
        }
    }
    result
}

fn git_status_direct(root: &Path) -> Option<(bool, usize)> {
    let output = run_git(
        root,
        &["status", "--porcelain", "--untracked-files=normal"],
        GIT_STATUS_TIMEOUT,
    )?;
    if !output.success {
        return None;
    }
    let changed_files = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count();
    Some((changed_files > 0, changed_files))
}

/// Canonical repository identity for a probed root, without letting a
/// consent-gated path park the caller or probing what the runtime must not
/// touch (#1023: the unconditional `std::fs::canonicalize` here violated
/// `runtime_must_not_probe` on protected paths). Protected or unresolvable
/// paths return `None`; the broker-supplied identity on the status covers
/// them, and without one the entry keeps prefix-only matching.
fn repo_identity_for(root: &Path) -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(identity) = queued_git_status_identity(root) {
        return Some(identity);
    }
    if crate::macos_permissions::runtime_must_not_probe(root) {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        match crate::macos_permissions::bounded_real_path(root) {
            crate::macos_permissions::BoundedRealPath::Resolved(path) => Some(path),
            _ => None,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::fs::canonicalize(root).ok()
    }
}

fn should_use_stable_broker(snapshot: &Value, path: &Path) -> bool {
    if crate::tcc_broker::is_broker_child_process() {
        return false;
    }
    // Decide from the lexical form first: resolving a protected path to answer
    // "is this protected?" is itself the syscall that parks on a consent prompt.
    if crate::macos_permissions::is_protected_user_path_lexical(path)
        || is_herdr_managed_worktree(path)
        || snapshot_declares_protected_repo_storage(snapshot, path)
    {
        return true;
    }
    // Only a lexically unprotected path may be resolved, so a symlink alias
    // into a protected folder is still routed to the broker without ever
    // parking the caller on the protected target itself.
    crate::macos_permissions::is_protected_user_path(path)
}

fn implicit_broker_git_probe_allowed(snapshot: &Value, root: &Path) -> bool {
    if !crate::tcc_broker::in_process_readonly_enabled() {
        return true;
    }
    #[cfg(target_os = "macos")]
    {
        !implicit_git_probe_requires_protected_auth(snapshot, root)
            || crate::tcc_auth::managed_host_protected_roots_ready_cached()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (snapshot, root);
        true
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn implicit_git_probe_requires_protected_auth(snapshot: &Value, path: &Path) -> bool {
    if crate::macos_permissions::is_protected_user_path_lexical(path)
        || snapshot_declares_protected_repo_storage(snapshot, path)
        || crate::macos_permissions::is_protected_user_path(path)
    {
        return true;
    }
    is_herdr_managed_worktree(path) && worktree_gitdir_requires_protected_auth(path)
}

#[cfg(target_os = "macos")]
fn worktree_gitdir_requires_protected_auth(path: &Path) -> bool {
    let real_dot_git = match crate::fs_security::resolve_bounded(&path.join(".git")) {
        crate::fs_security::ResolvedPath::Verified(real) => real,
        crate::fs_security::ResolvedPath::NotFound => return false,
        crate::fs_security::ResolvedPath::Denied | crate::fs_security::ResolvedPath::TimedOut => {
            return true;
        }
    };
    if crate::macos_permissions::is_protected_user_path_lexical(&real_dot_git) {
        return true;
    }
    if !real_dot_git.is_file() {
        return false;
    }
    let Ok(content) = std::fs::read_to_string(&real_dot_git) else {
        return true;
    };
    let Some(raw) = content.trim().strip_prefix("gitdir:").map(str::trim) else {
        return false;
    };
    if raw.is_empty() {
        return false;
    }
    let git_dir = PathBuf::from(raw);
    let git_dir = if git_dir.is_absolute() {
        git_dir
    } else {
        path.join(git_dir)
    };
    crate::macos_permissions::is_protected_user_path(&git_dir)
}

fn is_herdr_managed_worktree(path: &Path) -> bool {
    home_dir().is_some_and(|home| path.starts_with(home.join(".herdr").join("worktrees")))
}

fn snapshot_declares_protected_repo_storage(snapshot: &Value, path: &Path) -> bool {
    array(snapshot, "workspaces").iter().any(|workspace| {
        let Some(worktree) = workspace.get("worktree").and_then(Value::as_object) else {
            return false;
        };
        let checkout = worktree
            .get("checkout_path")
            .and_then(Value::as_str)
            .or_else(|| worktree.get("path").and_then(Value::as_str))
            .map(Path::new);
        if !checkout.is_some_and(|checkout| path.starts_with(checkout)) {
            return false;
        }
        ["repo_key", "repo_root"]
            .into_iter()
            .filter_map(|field| worktree.get(field).and_then(Value::as_str))
            .any(|repo_path| {
                crate::macos_permissions::is_protected_user_path_lexical(Path::new(repo_path))
            })
    })
}

fn broker_git_status(snapshot: &Value, root: &Path) -> Option<GitStatus> {
    let value = crate::tcc_broker::git_status_via_stable_broker(snapshot, root).ok()?;
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let resolved_root = value.get("root").and_then(Value::as_str)?;
    let changed_files = value
        .get("counts")
        .and_then(|counts| counts.get("files"))
        .and_then(Value::as_u64)
        .and_then(|count| usize::try_from(count).ok())?;
    Some(GitStatus {
        root: PathBuf::from(resolved_root),
        dirty: changed_files > 0,
        changed_files,
        source: "tcc_broker",
        // The broker child resolves the canonical root where the runtime may
        // not probe, so its `repo_identity` lets a write through another alias
        // invalidate this entry. An empty or relative identity is no identity;
        // the entry then stays unidentified and any identified write drops it.
        repo_identity: absolute_path_field(&value, "repo_identity").map(Path::to_path_buf),
    })
}

struct CommandOutput {
    success: bool,
    stdout: Vec<u8>,
}

fn run_git(cwd: &Path, args: &[&str], timeout: Duration) -> Option<CommandOutput> {
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(cwd)
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    child_process::configure_process_group(&mut command);
    let mut child = command.spawn().ok()?;
    let _registration = child_process::register_owned_child("git-topology", &child);
    let stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;
    let stdout_reader = thread::spawn(move || read_limited(stdout, GIT_OUTPUT_LIMIT));
    let stderr_reader = thread::spawn(move || read_limited(stderr, 64 * 1024));
    let status = match child_process::wait_bounded(&mut child, timeout).ok()? {
        Some(status) => status,
        None => {
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return None;
        }
    };

    let stdout = stdout_reader.join().ok()??;
    let _ = stderr_reader.join().ok()??;
    Some(CommandOutput {
        success: status.success(),
        stdout,
    })
}

fn read_limited(mut reader: impl Read, limit: usize) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let count = reader.read(&mut buffer).ok()?;
        if count == 0 {
            return Some(output);
        }
        if output.len().saturating_add(count) > limit {
            return None;
        }
        output.extend_from_slice(&buffer[..count]);
    }
}

fn absolute_path(path: &Path) -> Option<PathBuf> {
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        std::env::current_dir().ok().map(|cwd| cwd.join(path))
    }
}

fn is_unmanaged_root(root: &Path, home: Option<&Path>) -> bool {
    root.parent().is_none() || home.is_some_and(|home| root == home)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir() -> PathBuf {
        // pid + atomic + nanos: parallel tests in this and other binaries must
        // never collide on the same fixture directory (Claude 7035902838).
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "herdr-mcp-projects-{}-{sequence}-{unique}",
            std::process::id()
        ))
    }

    #[test]
    fn agent_cwd_wins_over_pane_fallback() {
        let snapshot = json!({
            "agents": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": "/agent"}],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": "/pane"}]
        });
        let cwds = pane_cwds(&snapshot);
        assert_eq!(cwds["w1:p1"], PathBuf::from("/agent"));
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn derives_git_root_dirty_state_and_workspace_mapping() {
        let root = temp_dir();
        let nested = root.join("nested");
        fs::create_dir_all(&nested).unwrap();
        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .unwrap();
        assert!(status.success());
        fs::write(root.join("untracked.txt"), "hello").unwrap();

        let snapshot = json!({
            "panes": [{
                "pane_id": "w1:p1",
                "workspace_id": "w1",
                "cwd": nested.to_string_lossy()
            }],
            "agents": []
        });
        let topology = derive(&snapshot);
        let project = topology.projects.get(&root).unwrap();
        assert_eq!(project.vcs, Some("git"));
        assert!(project.managed);
        assert!(project.dirty);
        assert_eq!(project.changed_files, 1);
        assert!(project.git_status_observed);
        assert_eq!(project.git_status_source, Some("local_git"));
        assert_eq!(project.pane_ids, vec!["w1:p1"]);
        assert_eq!(topology.pane_to_workspace["w1:p1"], "w1");

        let routing = derive_routing(&snapshot);
        let routed_project = routing.projects.get(&root).unwrap();
        assert_eq!(routed_project.vcs, Some("git"));
        assert!(routed_project.managed);
        assert!(!routed_project.dirty);
        assert_eq!(routed_project.changed_files, 0);
        assert!(!routed_project.git_status_observed);
        assert_eq!(routed_project.git_status_source, None);
        assert_eq!(routed_project.pane_ids, vec!["w1:p1"]);
        assert_eq!(routing.pane_to_workspace["w1:p1"], "w1");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn routing_handles_non_repo_cwd_without_git_fallback() {
        let root = temp_dir();
        let nested = root.join("plain/nested");
        fs::create_dir_all(&nested).unwrap();
        let snapshot = json!({
            "panes": [{
                "pane_id": "w1:p1",
                "workspace_id": "w1",
                "cwd": nested.to_string_lossy()
            }],
            "agents": []
        });
        let routing = derive_routing(&snapshot);
        let project = routing.projects.get(&nested).unwrap();
        assert_eq!(project.vcs, None);
        assert!(!project.managed);
        fs::remove_dir_all(root).unwrap();
    }

    fn git_snapshot(root: &Path) -> Value {
        json!({
            "panes": [{
                "pane_id": "w1:p1",
                "workspace_id": "w1",
                "cwd": root.to_string_lossy()
            }],
            "agents": []
        })
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn concurrent_derives_singleflight_one_git_status_probe() {
        // Cache-hit assertions: serialize against tests that clear the whole
        // git-status cache (they hold the same guard).
        let _cache_guard = crate::test_env::lock();
        let root = temp_dir();
        fs::create_dir_all(&root).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        let snapshot = git_snapshot(&root);
        invalidate_git_status_cache_for_path(&root);
        reset_git_status_probe_count(&root);
        let handles = (0..8)
            .map(|_| {
                let snapshot = snapshot.clone();
                std::thread::spawn(move || derive(&snapshot))
            })
            .collect::<Vec<_>>();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(git_status_probe_count(&root), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn git_status_ttl_expiry_refreshes_the_probe() {
        // Shared-cache invalidations from parallel tests must not poison this
        // probe count (pi 7035463441).
        let _env_guard = crate::test_env::lock();
        let root = temp_dir();
        fs::create_dir_all(&root).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        let snapshot = git_snapshot(&root);
        invalidate_git_status_cache_for_path(&root);
        reset_git_status_probe_count(&root);
        let first = derive(&snapshot);
        assert!(!first.projects[&root].dirty);
        advance_git_status_clock(GIT_STATUS_CACHE_TTL + Duration::from_millis(1));
        let second = derive(&snapshot);
        assert!(!second.projects[&root].dirty);
        assert_eq!(git_status_probe_count(&root), 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn write_invalidation_makes_next_inspect_see_new_git_status() {
        let root = temp_dir();
        fs::create_dir_all(&root).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        let snapshot = git_snapshot(&root);
        invalidate_git_status_cache_for_path(&root);
        let clean = derive(&snapshot);
        assert!(!clean.projects[&root].dirty);
        fs::write(root.join("created-by-exec.txt"), "changed").unwrap();
        invalidate_git_status_cache_for_path(&root);
        let refreshed = derive(&snapshot);
        assert!(refreshed.projects[&root].dirty);
        assert_eq!(refreshed.projects[&root].changed_files, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn write_invalidation_for_path_makes_next_inspect_see_new_git_status() {
        let root = temp_dir();
        let nested = root.join("subdir");
        fs::create_dir_all(&nested).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        let snapshot = git_snapshot(&root);
        invalidate_git_status_cache_for_path(&root);
        let clean = derive(&snapshot);
        assert!(!clean.projects[&root].dirty);
        // A write surface that only knows the touched path still drops the
        // repository entry (the repo root is an ancestor of the path).
        let touched = nested.join("created-by-write.txt");
        fs::write(&touched, "changed").unwrap();
        invalidate_git_status_cache_for_path(&touched);
        let refreshed = derive(&snapshot);
        assert!(refreshed.projects[&root].dirty);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn write_invalidation_leaves_sibling_root_with_shared_name_prefix() {
        // Cache-residency assertions must serialize against whole-cache clears
        // and virtual clock advances that hold the same guard.
        let _cache_guard = crate::test_env::lock();
        let parent = temp_dir();
        let repo = parent.join("repo");
        let sibling = parent.join("repo-backup");
        for root in [&repo, &sibling] {
            fs::create_dir_all(root).unwrap();
            assert!(
                Command::new("git")
                    .args(["init", "-q"])
                    .current_dir(root)
                    .status()
                    .unwrap()
                    .success()
            );
            invalidate_git_status_cache_for_path(root);
        }
        derive(&git_snapshot(&repo));
        derive(&git_snapshot(&sibling));
        assert!(git_status_cache_has(&sibling));
        // Path::starts_with compares whole components, so invalidating a path
        // under `repo` must not evict `repo-backup`'s entry.
        let touched = repo.join("created-by-write.txt");
        fs::write(&touched, "changed").unwrap();
        invalidate_git_status_cache_for_path(&touched);
        assert!(!git_status_cache_has(&repo));
        assert!(
            git_status_cache_has(&sibling),
            "a sibling root sharing a name prefix keeps its cache entry"
        );
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn expired_entries_are_evicted_on_the_next_probe() {
        // The clear-all fallback poisons unrelated in-flight probes; hold the
        // shared-cache lock so this probe count cannot be disturbed (pi
        // 7035463441).
        let _env_guard = crate::test_env::lock();
        let root_a = temp_dir();
        let root_b = temp_dir();
        for root in [&root_a, &root_b] {
            fs::create_dir_all(root).unwrap();
            assert!(
                Command::new("git")
                    .args(["init", "-q"])
                    .current_dir(root)
                    .status()
                    .unwrap()
                    .success()
            );
            invalidate_git_status_cache_for_path(root);
            reset_git_status_probe_count(root);
        }
        let snapshot_a = git_snapshot(&root_a);
        let snapshot_b = git_snapshot(&root_b);
        derive(&snapshot_a);
        derive(&snapshot_b);
        advance_git_status_clock(GIT_STATUS_CACHE_TTL + Duration::from_millis(1));
        derive(&snapshot_b);
        assert_eq!(git_status_probe_count(&root_b), 2);
        assert!(
            !git_status_cache_has(&root_a),
            "the stale A entry must be swept by B's publish"
        );
        assert!(git_status_cache_has(&root_b));
        fs::remove_dir_all(root_a).unwrap();
        fs::remove_dir_all(root_b).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn wedged_probe_marker_is_released_and_waiters_recover() {
        // Cache-hit assertions: serialize against tests that clear the whole
        // git-status cache (they hold the same guard).
        let _cache_guard = crate::test_env::lock();
        let root = temp_dir();
        fs::create_dir_all(&root).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        invalidate_git_status_cache_for_path(&root);
        reset_git_status_probe_count(&root);
        // Tight eviction bound for this fixture root only: the orphan marker
        // must be dropped quickly instead of blocking the test for the full
        // production bound.
        set_git_status_wait_timeout(&root, Some(Duration::from_millis(50)));
        // Simulate a probe that died without its cleanup: an orphan marker
        // with no live prober. A waiter must not block on it forever.
        let orphan = Arc::new(GitStatusInFlight {
            owner: thread::current().id(),
            done: Mutex::new(false),
            ready: Condvar::new(),
            invalidated: std::sync::atomic::AtomicBool::new(false),
            repo_identity: None,
            started_epoch: 0,
        });
        GIT_STATUS_CACHE
            .get_or_init(|| Mutex::new(GitStatusCacheState::default()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .in_flight
            .insert(root.clone(), orphan.clone());
        let snapshot = git_snapshot(&root);
        let handle = std::thread::spawn(move || derive(&snapshot));
        let topology = handle.join().unwrap();
        assert!(topology.projects[&root].git_status_observed);
        assert!(!topology.projects[&root].dirty);
        assert_eq!(git_status_probe_count(&root), 1);
        set_git_status_wait_timeout(&root, None);
        fs::remove_dir_all(root).unwrap();
    }

    /// user operator | Given a probe wedged past the wait bound, a second
    /// caller that takes over, and a write during the takeover | When the
    /// evicted probe finally returns | Then its stale result is refused and
    /// the invalidation wins — no entry is backfilled (Codex 7035056472 /
    /// Claude 7035902838 P1).
    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn evicted_probe_result_is_refused_after_a_write() {
        let _env_guard = crate::test_env::lock();
        let root = temp_dir();
        fs::create_dir_all(&root).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );

        // T1 probes slowly; the second caller waits past the tight eviction
        // bound armed for this fixture root, evicts T1's marker, and becomes
        // the replacement prober.
        set_git_status_wait_timeout(&root, Some(Duration::from_millis(50)));
        reset_git_status_probe_count(&root);
        set_git_status_probe_delay(&root, Some(Duration::from_millis(200)));
        let snapshot = git_snapshot(&root);
        let first = std::thread::spawn({
            let snapshot = snapshot.clone();
            move || derive(&snapshot)
        });
        // Barrier: the first probe must actually be parked inside
        // git_status_uncached before the takeover attempt starts.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while git_status_probe_count(&root) == 0 {
            assert!(std::time::Instant::now() < deadline, "probe never ran");
            std::thread::yield_now();
        }
        // This derive waits on T1, times out at the armed bound, evicts the
        // marker, and starts its own delayed probe.
        let second = std::thread::spawn({
            let snapshot = snapshot.clone();
            move || derive(&snapshot)
        });
        // Barrier: the takeover probe registered (count 2) before the write
        // lands, so the invalidation runs strictly between takeover and its
        // publish.
        while git_status_probe_count(&root) < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "takeover probe never ran"
            );
            std::thread::yield_now();
        }
        // The write lands while BOTH probes are parked post-computation.
        std::fs::write(root.join("written-after-probe.txt"), "dirty\n").unwrap();
        invalidate_git_status_cache_for_path(&root);
        first.join().unwrap();
        second.join().unwrap();
        set_git_status_probe_delay(&root, None);
        set_git_status_wait_timeout(&root, None);

        // Distinguishing evidence: every parked probe captured the CLEAN
        // status before the write, so any dirty result now observable can
        // only come from a fresh re-probe — had an evicted or invalidated
        // probe published, the cache would read clean forever.
        let latest = derive(&snapshot);
        assert!(
            latest.projects[&root].dirty,
            "the post-write state is observable — no stale clean publish survived: {latest:?}"
        );
        assert!(
            git_status_probe_count(&root) >= 3,
            "the refused publishes must have forced a fresh probe: {}",
            git_status_probe_count(&root)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn identity_less_probe_never_publishes_across_a_write() {
        let _env_guard = crate::test_env::lock();
        // Codex 7030506844 P1: a probe whose repo identity cannot be proven
        // (protected root, or any path the runtime cannot resolve) must not
        // publish pre-write state once ANY invalidation ran mid-flight — the
        // write could have landed through an alias nobody can see. Here the
        // "write" reports an unrelated root: neither path nor identity
        // matches the probe's key, so only the epoch fence can stop it.
        // The snapshot declares a worktree so the project is real, and the
        // probe count proves the interleave actually ran (Claude 7035902838:
        // the previous form could pass vacuously).
        let gone = temp_dir().join("identity-less-probe");
        let unrelated = temp_dir().join("unrelated-write");
        fs::create_dir_all(&unrelated).unwrap();
        let snapshot = json!({
            "workspaces": [{
                "workspace_id": "w1",
                "worktree": {"checkout_path": gone.to_string_lossy()}
            }],
            "panes": [{
                "pane_id": "w1:p1",
                "workspace_id": "w1",
                "cwd": gone.to_string_lossy()
            }],
            "agents": []
        });
        reset_git_status_probe_count(&gone);
        set_git_status_probe_delay(&gone, Some(Duration::from_millis(400)));
        let probe_snapshot = snapshot.clone();
        let gone_probe = gone.clone();
        let handle = std::thread::spawn(move || derive(&probe_snapshot));
        // Explicit barrier: spin until the prober has registered AND parked
        // inside the delayed probe — only then invalidate, so the order
        // register → invalidate → resume → refuse is deterministic, not
        // timing luck.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while git_status_probe_count(&gone) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the prober never reached git_status_uncached"
            );
            std::thread::yield_now();
        }
        invalidate_git_status_cache_matching(&unrelated, None, true);
        handle.join().unwrap();
        set_git_status_probe_delay(&gone, None);
        assert_eq!(git_status_probe_count(&gone), 1, "exactly one probe ran");
        assert_eq!(
            git_status_cache_entry_count_for(&gone_probe),
            0,
            "an identity-less probe must not publish a result gathered while \
             a write could have landed elsewhere (stale publish would be \
             indistinguishable from the pre-write state it replaces)"
        );
        fs::remove_dir_all(unrelated.parent().unwrap()).unwrap_or_default();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn identified_probe_survives_an_unrelated_write() {
        let _env_guard = crate::test_env::lock();
        // The fence's inverse: a probe whose repo identity IS provable keeps
        // its result when the invalidation cannot match it — unrelated writes
        // must not churn healthy probes.
        let root = temp_dir();
        fs::create_dir_all(&root).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        let unrelated = temp_dir().join("unrelated-write-b");
        fs::create_dir_all(&unrelated).unwrap();
        let snapshot = git_snapshot(&root);
        set_git_status_probe_delay(&root, Some(Duration::from_millis(400)));
        let probe_snapshot = snapshot.clone();
        let handle = std::thread::spawn(move || derive(&probe_snapshot));
        std::thread::sleep(Duration::from_millis(50));
        invalidate_git_status_cache_matching(&unrelated, None, true);
        handle.join().unwrap();
        set_git_status_probe_delay(&root, None);
        assert!(
            git_status_cache_has(&root),
            "a probe with a provable identity publishes despite an unrelated write"
        );
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(unrelated).unwrap();
    }

    /// user operator | Given an alias that resolves to one repository when a
    /// probe registers and to a different repository when that probe runs |
    /// When the probe returns the second repository's status | Then nothing is
    /// published under the alias and the next inspect re-probes with the real
    /// identity (Codex 7333351788 blocking 3).
    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn probe_that_observes_a_rebound_identity_is_not_published() {
        let _env_guard = crate::test_env::lock();
        let root = temp_dir();
        fs::create_dir_all(&root).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        let registered = std::fs::canonicalize(&root).unwrap();
        // The second identity is the shape a symlink rebinding produces: a
        // different canonical path for the same key. The fence compares, so
        // the value only has to differ.
        let rebound = registered.join("rebound-repository");
        let snapshot = git_snapshot(&root);
        reset_git_status_probe_count(&root);
        // Registration consumes the first identity, the probe the second.
        set_git_status_identity_sequence(&root, [registered.clone(), rebound.clone()]);
        let refused = derive(&snapshot);
        assert!(
            refused.projects[&root].git_status_observed,
            "refusing to cache must not turn a successful probe into a miss: {refused:?}"
        );
        assert_eq!(
            git_status_cache_entry_count_for(&root),
            0,
            "a status gathered for `{}` must not be published under `{}`",
            rebound.display(),
            root.display()
        );

        // The sequence is exhausted: the next inspect resolves the real
        // identity, probes again, and publishes normally.
        reset_git_status_probe_count(&root);
        let fresh = derive(&snapshot);
        assert!(fresh.projects[&root].git_status_observed, "{fresh:?}");
        assert!(
            git_status_cache_has(&root),
            "a probe whose registered and observed identities agree publishes"
        );
        assert_eq!(git_status_probe_count(&root), 1);
        fs::remove_dir_all(root).unwrap();
    }

    /// user operator | Given alias A's cached status was recorded without a
    /// repo identity | When a write succeeds through alias B of the same
    /// repository carrying its canonical identity | Then A's entry drops
    /// conservatively and the next inspect re-probes (Codex 7037947948 P2).
    #[cfg(unix)]
    #[test]
    fn unknown_identity_entry_drops_on_an_identified_write_through_another_alias() {
        use std::os::unix::fs::symlink;

        let _env_guard = crate::test_env::lock();
        let real = temp_dir().join("real");
        fs::create_dir_all(&real).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&real)
                .status()
                .unwrap()
                .success()
        );
        let fixture = real.parent().unwrap().to_path_buf();
        let alias_a = fixture.join("alias-a");
        let alias_b = fixture.join("alias-b");
        symlink(&real, &alias_a).unwrap();
        symlink(&real, &alias_b).unwrap();

        // Seed a value=None, identity-less entry keyed on alias A — the
        // shape a protected-root probe leaves when its broker call failed.
        GIT_STATUS_CACHE
            .get_or_init(|| Mutex::new(GitStatusCacheState::default()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .insert(
                alias_a.clone(),
                GitStatusCacheEntry {
                    expires_at: cache_now() + GIT_STATUS_CACHE_TTL,
                    value: None,
                    repo_identity: None,
                },
            );

        // The write lands through alias B and reports the repo's canonical
        // identity: A's entry cannot prove it is a different repo, so it must
        // drop rather than keep serving pre-write state until TTL.
        let identity = std::fs::canonicalize(&real).unwrap();
        invalidate_git_status_cache_matching(&alias_b, Some(&identity), true);
        assert_eq!(
            git_status_cache_entry_count_for(&alias_a),
            0,
            "an identity-less entry cannot rule out the written repo and must drop"
        );

        // The next inspect re-probes instead of serving the dropped entry.
        let snapshot = json!({
            "workspaces": [{
                "workspace_id": "w1",
                "worktree": {"checkout_path": alias_a.to_string_lossy()}
            }],
            "panes": [{
                "pane_id": "w1:p1",
                "workspace_id": "w1",
                "cwd": alias_a.to_string_lossy()
            }],
            "agents": []
        });
        reset_git_status_probe_count(&alias_a);
        let latest = derive(&snapshot);
        assert!(latest.projects.contains_key(&alias_a), "{latest:?}");
        assert_eq!(
            git_status_probe_count(&alias_a),
            1,
            "alias A must re-probe immediately after the identified write"
        );
        fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    fn routing_trusts_declared_worktree_without_touching_the_filesystem() {
        #[cfg(unix)]
        let root = PathBuf::from("/Users/example/Documents/does-not-need-to-exist");
        #[cfg(windows)]
        let root = PathBuf::from(r"C:\Users\example\Documents\does-not-need-to-exist");
        let nested = root.join("nested");
        let snapshot = json!({
            "workspaces": [{
                "workspace_id": "w1",
                "worktree": {
                    "checkout_path": root.to_string_lossy(),
                    "repo_root": root.to_string_lossy(),
                    "repo_key": root.join(".git").to_string_lossy()
                }
            }],
            "panes": [{
                "pane_id": "w1:p1",
                "workspace_id": "w1",
                "cwd": nested.to_string_lossy()
            }],
            "agents": []
        });

        let topology = derive_routing(&snapshot);
        let project = topology.projects.get(&root).unwrap();
        assert_eq!(project.vcs, Some("git"));
        assert!(project.managed);
        assert!(!project.git_status_observed);
        assert_eq!(project.cwds, vec![nested]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn declared_protected_repo_storage_routes_linked_checkout_to_broker() {
        let _env_guard = crate::test_env::lock();
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let checkout = PathBuf::from("/tmp/herdr-linked-checkout-not-present");
        let repo_root = home.join("Documents").join("repo-not-present");
        let snapshot = json!({
            "workspaces": [{
                "workspace_id": "w1",
                "worktree": {
                    "checkout_path": checkout.to_string_lossy(),
                    "repo_key": repo_root.join(".git").to_string_lossy(),
                    "repo_root": repo_root.to_string_lossy()
                }
            }]
        });
        assert!(snapshot_declares_protected_repo_storage(
            &snapshot, &checkout
        ));
    }

    #[test]
    fn herdr_managed_worktree_root_discovery_does_not_require_broker() {
        let _env_guard = crate::test_env::lock();
        let home = PathBuf::from(
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .unwrap(),
        );
        let checkout = home
            .join(".herdr")
            .join("worktrees")
            .join("repo")
            .join("feature-not-present");
        assert!(is_herdr_managed_worktree(&checkout));
        assert!(!should_use_broker_for_toplevel(&json!({}), &checkout));
    }

    #[test]
    fn git_status_cache_test_guards_reject_unguarded_global_mutations() {
        // Hold the lock on this thread so the spawned threads observe the real
        // concurrent case (another thread holds the mutex, they do not own it).
        let _guard = crate::test_env::lock();
        let temp_root = std::env::temp_dir();
        let narrow = temp_dir();

        assert!(
            std::thread::spawn(|| advance_git_status_clock(Duration::from_millis(1)))
                .join()
                .is_err(),
            "advancing the global test clock without owning test_env::lock() must panic"
        );
        assert!(
            std::thread::spawn({
                let temp_root = temp_root.clone();
                move || invalidate_git_status_cache_for_path(&temp_root)
            })
            .join()
            .is_err(),
            "invalidating std::env::temp_dir() would evict unrelated parallel test fixtures"
        );
        #[cfg(unix)]
        assert!(
            std::thread::spawn(|| invalidate_git_status_cache_for_path(Path::new("/tmp")))
                .join()
                .is_err(),
            "invalidating /tmp would evict unrelated parallel test fixtures"
        );
        assert!(
            std::thread::spawn(move || {
                invalidate_git_status_cache_matching(&narrow, None, true);
            })
            .join()
            .is_err(),
            "drop_unidentified=true invalidation without owning test_env::lock() must panic"
        );
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn derive_routing_for_backend_none_builds_git_and_operational_roots_and_tui_stays_snapshot_only()
     {
        let base = temp_dir();
        let git_repo = base.join("git-repo");
        let git_sub = git_repo.join("sub");
        let plain = base.join("plain-dir");
        let tui_repo = base.join("tui-repo");
        for dir in [&git_sub, &plain, &tui_repo] {
            fs::create_dir_all(dir).unwrap();
        }
        for repo in [&git_repo, &tui_repo] {
            assert!(
                Command::new("git")
                    .args(["init", "-q"])
                    .current_dir(repo)
                    .status()
                    .unwrap()
                    .success()
            );
        }

        let canon_git = std::fs::canonicalize(&git_repo).unwrap();
        let canon_sub = std::fs::canonicalize(&git_sub).unwrap();
        let canon_plain = std::fs::canonicalize(&plain).unwrap();
        let canon_tui = std::fs::canonicalize(&tui_repo).unwrap();

        let tui_snapshot = git_snapshot(&canon_tui);
        let configured = vec![
            git_repo.to_string_lossy().to_string(),
            format!("{}/", git_repo.to_string_lossy()),
            plain.to_string_lossy().to_string(),
            git_sub.to_string_lossy().to_string(),
        ];

        let none_topology = derive_routing_for_backend(
            crate::config::RuntimeBackend::None,
            Some(&tui_snapshot),
            &configured,
        )
        .unwrap();
        assert_eq!(none_topology.projects.len(), 3);
        assert!(!none_topology.projects.contains_key(&canon_tui));

        let git_project = none_topology.projects.get(&canon_git).unwrap();
        assert_eq!(git_project.vcs, Some("git"));
        assert!(git_project.managed);
        assert!(!crate::fs_security::is_operational_root(
            &none_topology,
            &canon_git
        ));

        for op_root in [&canon_plain, &canon_sub] {
            let op_project = none_topology.projects.get(op_root).unwrap();
            assert_eq!(op_project.vcs, None);
            assert!(!op_project.managed);
            assert!(crate::fs_security::is_operational_root(
                &none_topology,
                op_root
            ));
        }

        let managed = crate::fs_security::managed_roots_from(&none_topology);
        assert_eq!(managed, vec![canon_git.clone()]);
        let validated = crate::fs_security::validated_roots_from(&none_topology);
        assert_eq!(validated.len(), 3);
        assert!(validated.contains(&canon_git));
        assert!(validated.contains(&canon_plain));
        assert!(validated.contains(&canon_sub));

        let empty_none = derive_routing_for_backend(
            crate::config::RuntimeBackend::None,
            Some(&tui_snapshot),
            &[],
        )
        .unwrap();
        assert!(empty_none.projects.is_empty());

        let tui_topology = derive_routing_for_backend(
            crate::config::RuntimeBackend::Tui,
            Some(&tui_snapshot),
            &configured,
        )
        .unwrap();
        assert_eq!(
            tui_topology.projects.keys().cloned().collect::<Vec<_>>(),
            vec![canon_tui]
        );

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn derive_routing_for_backend_none_fails_closed_on_invalid_or_unsafe_roots() {
        // Validation verdicts for HOME-ancestry roots are computed against the
        // process-wide HOME env var. Parallel tests mutate HOME under the test
        // lock (e.g. runtime_adapter's herdr-core fixtures), so this test must
        // serialize on the same lock or its `home` bad-root verdict flips when
        // HOME transiently points elsewhere.
        let _env_guard = crate::test_env::lock();
        let base = temp_dir();
        let file_path = base.join("not-a-dir.txt");
        let ssh_dir = base.join(".ssh");
        fs::create_dir_all(&ssh_dir).unwrap();
        fs::write(&file_path, "x").unwrap();

        let mut bad_roots = vec![
            "relative/path".to_owned(),
            base.join("missing").to_string_lossy().to_string(),
            file_path.to_string_lossy().to_string(),
            "/".to_owned(),
            ssh_dir.to_string_lossy().to_string(),
        ];
        if let Some(home) = home_dir() {
            bad_roots.push(home.to_string_lossy().to_string());
            #[cfg(target_os = "macos")]
            bad_roots.push(
                home.join("Documents/nw1-nonexistent-probe-test")
                    .to_string_lossy()
                    .to_string(),
            );
        }

        for bad in bad_roots {
            assert!(
                derive_routing_for_backend(crate::config::RuntimeBackend::None, None, &[bad])
                    .is_err()
            );
        }

        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    struct TestHomeRestore(Option<std::ffi::OsString>);
    #[cfg(unix)]
    impl Drop for TestHomeRestore {
        fn drop(&mut self) {
            unsafe {
                match self.0.take() {
                    Some(val) => std::env::set_var("HOME", val),
                    None => std::env::remove_var("HOME"),
                }
            }
        }
    }

    #[cfg(unix)]
    struct TestDirCleanup(PathBuf);
    #[cfg(unix)]
    impl Drop for TestDirCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn setup_test_home() -> (TestDirCleanup, TestHomeRestore, PathBuf, PathBuf) {
        let base = temp_dir();
        fs::create_dir_all(&base).unwrap();
        let cleanup = TestDirCleanup(base.clone());
        let base = fs::canonicalize(&base).unwrap();
        let home = base.join("home");
        fs::create_dir_all(&home).unwrap();
        let restore = TestHomeRestore(std::env::var_os("HOME"));
        unsafe { std::env::set_var("HOME", &home) };
        (cleanup, restore, base, home)
    }

    #[cfg(unix)]
    fn run_test_git(dir: &Path, args: &[&str]) {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(dir)
                .status()
                .unwrap()
                .success()
        );
    }

    #[cfg(unix)]
    fn activate_test_host_tcc(
        home: &Path,
        ttl_ms: u64,
        with_identity: bool,
        now_fn: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> (
        Arc<crate::tcc_auth::HostTccController>,
        crate::tcc_auth::HostTccActiveGuard,
    ) {
        let config_dir = home.join(".config/herdr-mcp");
        fs::create_dir_all(&config_dir).unwrap();
        let identity = with_identity.then(|| crate::tcc_auth::RuntimeCodeIdentity {
            mode: "local-self-signed".to_owned(),
            identifier: Some("dev.herdr-mcp.host".to_owned()),
            team: None,
            cdhash: Some("1111111111111111111111111111111111111111".to_owned()),
            designated_requirement: None,
        });
        let controller = Arc::new(crate::tcc_auth::HostTccController::with_injected(
            cfg!(target_os = "macos"),
            config_dir,
            None,
            Some(crate::tcc_auth::managed_host_bundle_path(home)),
            "dev.herdr-mcp.host".to_owned(),
            std::process::id(),
            "test-boot".to_owned(),
            identity,
            ttl_ms,
            Arc::new(|| crate::tcc_auth::BoundedProbeOutcome::Granted),
            now_fn,
        ));
        let guard = crate::tcc_auth::HostTccActiveGuard::activate(controller.clone());
        (controller, guard)
    }

    #[cfg(unix)]
    fn test_workspace_snapshot(cwd: &Path, worktree: Option<(&Path, &Path)>) -> Value {
        let mut ws = json!({"workspace_id": "w1", "name": "main"});
        if let Some((checkout, repo_root)) = worktree {
            ws["worktree"] = json!({
                "checkout_path": checkout.to_string_lossy(),
                "repo_root": repo_root.to_string_lossy(),
            });
        }
        json!({
            "workspaces": [ws],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": cwd.to_string_lossy()}],
            "agents": []
        })
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn single_host_in_process_tcc_derive_routing_does_not_recurse_on_protected_cwd() {
        use std::os::unix::fs::symlink;

        let _env_guard = crate::test_env::lock();
        let (_dir_cleanup, _home_guard, base, home) = setup_test_home();
        let repo = home.join("Documents/repro-repo");
        let alias = base.join("alias-to-protected");
        fs::create_dir_all(&repo).unwrap();
        run_test_git(&repo, &["init", "-q"]);
        let hello = repo.join("hello.txt");
        fs::write(&hello, "hello single-host\n").unwrap();
        symlink(&repo, &alias).unwrap();

        let _tcc_guard = crate::tcc_broker::InProcessTccGuard::activate();
        let snapshot = test_workspace_snapshot(&repo, None);
        let alias_snapshot = test_workspace_snapshot(&alias, None);

        // Inside in-process broker dispatch, nested derive_routing stays at depth 1.
        {
            let _limit = DeriveRoutingDepthLimitGuard::new(1);
            invalidate_git_status_cache_all();
            reset_derive_routing_call_count();
            let git_val = crate::tcc_broker::route_fs_git(
                "git",
                &snapshot,
                &json!({"root": repo.to_string_lossy(), "action": "status"}),
            )
            .unwrap()
            .unwrap();
            assert_eq!(derive_routing_call_count(), 1);
            assert_eq!(git_val["ok"], false, "unexpected git result: {git_val}");
            assert_eq!(git_val["reason"], "outside_managed_roots");

            let fs_val = crate::tcc_broker::route_fs_git(
                "fs_read",
                &snapshot,
                &json!({"path": hello.to_string_lossy()}),
            )
            .unwrap()
            .unwrap();
            assert_eq!(fs_val["ok"], true, "unexpected fs_read result: {fs_val}");
            assert!(
                fs_val["content"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("hello single-host")
            );

            invalidate_git_status_cache_all();
            reset_derive_routing_call_count();
            let full = derive(&snapshot);
            assert_eq!(derive_routing_call_count(), 0);
            let full_project = full.projects.get(&repo).expect("repo cwd missing");
            assert_eq!(full_project.vcs, None);
            assert!(!full_project.managed);
        }

        // Outside dispatch without cached host TCC authorization, implicit
        // derive_routing must not start a broker probe.
        for (snap, path) in [(&snapshot, &repo), (&alias_snapshot, &alias)] {
            invalidate_git_status_cache_all();
            reset_derive_routing_call_count();
            let topology = derive_routing(snap);
            assert_eq!(derive_routing_call_count(), 1);
            let project = topology.projects.get(path).expect("cwd missing");
            assert_eq!(project.vcs, None);
            assert!(!project.managed);
        }

        // With valid cached host TCC authorization, outside-dispatch derive and
        // derive_routing enter broker once, prove the Git root via bounded
        // `.git` lookup inside dispatch, and stop without recursing.
        let (controller, _host_tcc_guard) =
            activate_test_host_tcc(&home, 60_000, true, Arc::new(|| 1_700_000_000_000));
        assert!(controller.verify_now().ready);

        invalidate_git_status_cache_all();
        reset_derive_routing_call_count();
        let full = derive(&snapshot);
        assert_eq!(derive_routing_call_count(), 1);
        let full_project = full.projects.get(&repo).expect("repo cwd missing");
        assert_eq!(full_project.vcs, Some("git"));
        assert!(full_project.managed);

        for (snap, path) in [(&snapshot, &repo), (&alias_snapshot, &alias)] {
            invalidate_git_status_cache_all();
            reset_derive_routing_call_count();
            let topology = derive_routing(snap);
            assert_eq!(derive_routing_call_count(), 2);
            let project = topology.projects.get(path).expect("cwd missing");
            assert_eq!(project.vcs, Some("git"));
            assert!(project.managed);
        }
    }

    /// user keeps a Git root inside in-process TCC dispatch | Given a path that
    /// routes to the stable broker and a still-valid cached Git status | When
    /// routing runs inside the in-process dispatch | Then the cached root is
    /// returned, and an empty or expired cache answers `None` without probing.
    #[cfg(target_os = "macos")]
    #[test]
    fn dispatch_serves_an_existing_git_cache_entry_without_probing() {
        let _env_guard = crate::test_env::lock();
        let (_dir_cleanup, _home_guard, _base, home) = setup_test_home();
        let repo = home.join("Documents/cached-repo");
        fs::create_dir_all(&repo).unwrap();
        run_test_git(&repo, &["init", "-q"]);
        let snapshot = test_workspace_snapshot(&repo, None);
        assert!(
            should_use_broker_for_toplevel(&snapshot, &repo),
            "fixture must route to the stable broker for this test to mean anything"
        );
        invalidate_git_status_cache_all();
        reset_git_status_probe_count(&repo);

        let _dispatch = crate::tcc_broker::InProcessBrokerDispatchGuard::enter();

        assert_eq!(
            git_toplevel_tcc_safe(&snapshot, &repo),
            None,
            "an empty cache inside dispatch must answer None rather than probe"
        );
        assert_eq!(
            git_status_probe_count(&repo),
            0,
            "dispatch must never start a git status probe"
        );

        GIT_STATUS_CACHE
            .get_or_init(|| Mutex::new(GitStatusCacheState::default()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .insert(
                repo.clone(),
                GitStatusCacheEntry {
                    expires_at: cache_now() + GIT_STATUS_CACHE_TTL,
                    value: Some(GitStatus {
                        root: repo.clone(),
                        dirty: true,
                        changed_files: 2,
                        source: "tcc_broker",
                        repo_identity: None,
                    }),
                    repo_identity: None,
                },
            );

        assert_eq!(
            git_toplevel_tcc_safe(&snapshot, &repo),
            Some(repo.clone()),
            "a valid cached entry must supply the root inside dispatch"
        );
        assert_eq!(git_status_probe_count(&repo), 0);

        advance_git_status_clock(GIT_STATUS_CACHE_TTL + Duration::from_millis(1));
        assert_eq!(
            git_toplevel_tcc_safe(&snapshot, &repo),
            None,
            "an expired entry is a miss, and dispatch still must not probe"
        );
        assert_eq!(git_status_probe_count(&repo), 0);
    }

    #[cfg(unix)]
    #[test]
    fn single_host_declared_herdr_worktree_observes_git_status_with_stale_auth_cache() {
        let _env_guard = crate::test_env::lock();
        let (_dir_cleanup, _home_guard, base, home) = setup_test_home();
        let normal_repo = base.join("normal-repo");
        let worktree = home.join(".herdr/worktrees/normal-repo/feature");
        fs::create_dir_all(&normal_repo).unwrap();
        fs::create_dir_all(worktree.parent().unwrap()).unwrap();

        run_test_git(&normal_repo, &["init", "-q"]);
        fs::write(normal_repo.join("README.md"), "init\n").unwrap();
        run_test_git(&normal_repo, &["add", "README.md"]);
        run_test_git(
            &normal_repo,
            &[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=Test",
                "commit",
                "-q",
                "-m",
                "init",
            ],
        );
        run_test_git(
            &normal_repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                worktree.to_str().unwrap(),
            ],
        );
        fs::write(worktree.join("dirty.txt"), "uncommitted\n").unwrap();

        let _tcc_guard = crate::tcc_broker::InProcessTccGuard::activate();
        let now_ms = Arc::new(std::sync::atomic::AtomicU64::new(1_700_000_000_000));
        let clock = now_ms.clone();
        let (controller, _host_tcc_guard) = activate_test_host_tcc(
            &home,
            5_000,
            false,
            Arc::new(move || clock.load(std::sync::atomic::Ordering::Relaxed)),
        );
        let _ = controller.verify_now();
        now_ms.store(1_700_000_006_000, std::sync::atomic::Ordering::Relaxed);
        assert!(!crate::tcc_auth::managed_host_protected_roots_ready_cached());

        let snapshot = test_workspace_snapshot(&worktree, Some((&worktree, &normal_repo)));
        let _limit = DeriveRoutingDepthLimitGuard::new(1);
        invalidate_git_status_cache_all();
        let topology = derive(&snapshot);
        let project = topology
            .projects
            .get(&worktree)
            .expect("declared worktree root missing");
        assert_eq!(project.vcs, Some("git"));
        assert!(project.managed);
        assert!(project.git_status_observed);
        assert!(project.dirty);
        assert_eq!(project.changed_files, 1);
        assert_eq!(project.git_status_source, Some("tcc_broker"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn single_host_declared_secret_protected_repo_still_refused_by_validate_existing() {
        let _env_guard = crate::test_env::lock();
        let (_dir_cleanup, _home_guard, _base, home) = setup_test_home();
        let secret_repo = home.join("Documents/.ssh/repo");
        fs::create_dir_all(&secret_repo).unwrap();
        run_test_git(&secret_repo, &["init", "-q"]);
        fs::write(secret_repo.join("dirty.txt"), "secret\n").unwrap();

        let _tcc_guard = crate::tcc_broker::InProcessTccGuard::activate();
        let (controller, _host_tcc_guard) =
            activate_test_host_tcc(&home, 60_000, true, Arc::new(|| 1_700_000_000_000));
        let verified = controller.verify_now();
        assert!(verified.ready);
        assert!(crate::tcc_auth::managed_host_protected_roots_ready_cached());

        let snapshot = test_workspace_snapshot(&secret_repo, Some((&secret_repo, &secret_repo)));
        let _limit = DeriveRoutingDepthLimitGuard::new(1);
        invalidate_git_status_cache_all();
        let topology = derive(&snapshot);
        let project = topology
            .projects
            .get(&secret_repo)
            .expect("declared secret repo root missing");
        assert!(!project.git_status_observed);
        assert!(!project.dirty);
        assert_eq!(project.changed_files, 0);

        let git_val = crate::tcc_broker::route_fs_git(
            "git",
            &snapshot,
            &json!({"root": secret_repo.to_string_lossy(), "action": "status"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(git_val["ok"], false, "unexpected git result: {git_val}");
        assert_eq!(git_val["reason"], "secret_path_denied");
    }

    #[test]
    fn cached_git_status_breaks_same_thread_reentrancy_without_waiting() {
        struct InFlightCleanup(PathBuf);
        impl Drop for InFlightCleanup {
            fn drop(&mut self) {
                if let Some(cache) = GIT_STATUS_CACHE.get() {
                    let mut state = cache
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.in_flight.remove(&self.0);
                }
            }
        }

        let _env_guard = crate::test_env::lock();
        let root = temp_dir();
        invalidate_git_status_cache_all();
        reset_git_status_probe_count(&root);
        let in_flight = Arc::new(GitStatusInFlight {
            owner: thread::current().id(),
            done: Mutex::new(false),
            ready: Condvar::new(),
            invalidated: std::sync::atomic::AtomicBool::new(false),
            repo_identity: None,
            started_epoch: 0,
        });
        GIT_STATUS_CACHE
            .get_or_init(|| Mutex::new(GitStatusCacheState::default()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .in_flight
            .insert(root.clone(), in_flight.clone());
        let _cleanup = InFlightCleanup(root.clone());

        let result = cached_git_status(&json!({}), &root);
        assert!(result.is_none());
        assert!(
            !in_flight
                .invalidated
                .load(std::sync::atomic::Ordering::Relaxed)
        );
        assert!(!*in_flight.done.lock().unwrap());
        assert_eq!(git_status_probe_count(&root), 0);
        let still_registered = GIT_STATUS_CACHE
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .in_flight
            .get(&root)
            .is_some_and(|current| Arc::ptr_eq(current, &in_flight));
        assert!(
            still_registered,
            "same-thread re-entry must leave outer in_flight marker intact"
        );
    }

    /// user cannot bypass Documents protection via firmlinked HOME | Given HOME
    /// spelled via `/System/Volumes/Data` and a symlink pointing to `<primary-home>/Documents/...` |
    /// When `validate_workspace_roots` checks the symlink | Then it rejects the root
    /// as inside a macOS TCC-protected folder.
    #[cfg(target_os = "macos")]
    #[test]
    fn user_validate_workspace_roots_rejects_documents_symlink_when_home_uses_data_firmlink() {
        use std::os::unix::fs::symlink;

        let _env_guard = crate::test_env::lock();
        let (_dir_cleanup, _home_guard, base, home) = setup_test_home();
        let real_home = home.canonicalize().unwrap();
        let primary_docs_proj = real_home.join("Documents").join("docs-proj");
        fs::create_dir_all(&primary_docs_proj).unwrap();

        let firmlink_home = Path::new("/System/Volumes/Data").join(
            real_home
                .strip_prefix("/")
                .expect("canonical temp home is absolute"),
        );
        unsafe {
            std::env::set_var("HOME", &firmlink_home);
        }

        let alias = base.join("ordinary-link");
        symlink(&primary_docs_proj, &alias).unwrap();

        let err = validate_workspace_roots(&[alias.to_string_lossy().into_owned()]).expect_err(
            "symlink into primary Documents must be rejected when HOME uses Data firmlink",
        );
        assert!(
            err.contains("TCC-protected"),
            "unexpected rejection reason: {err}"
        );
    }

    /// user sees timeout instead of protected-folder error when HOME resolution stalls |
    /// Given a parked protected probe slot, a symlinked HOME, and an ordinary root whose
    /// path contains a `Documents` component | When `validate_workspace_roots` checks it |
    /// Then it reports a HOME canonicalization timeout rather than a TCC-protected folder.
    #[cfg(target_os = "macos")]
    #[test]
    fn user_validate_workspace_roots_reports_home_timeout_not_protected_folder() {
        use std::os::unix::fs::symlink;

        const CHILD: &str = "HERDR_TEST_PROJECTS_HOME_TIMEOUT";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        let _env_guard = crate::test_env::lock();
        let (_dir_cleanup, _home_guard, base, home) = setup_test_home();
        let base_real = base.canonicalize().unwrap();
        let home_real = home.canonicalize().unwrap();
        let home_link = base_real.join("home-link");
        symlink(&home_real, &home_link).unwrap();
        unsafe {
            std::env::set_var("HOME", &home_link);
        }
        let ordinary_proj = base_real.join("work").join("ordinary-proj");
        let ordinary_with_docs_component = base_real.join("work").join("Documents").join("proj");
        fs::create_dir_all(&ordinary_proj).unwrap();
        fs::create_dir_all(&ordinary_with_docs_component).unwrap();

        let _release = crate::macos_permissions::park_path_probe();
        assert!(
            validate_workspace_roots(&[ordinary_proj.to_string_lossy().into_owned()]).is_ok(),
            "ordinary root without protected components must succeed even with symlinked HOME and parked slot"
        );
        assert_eq!(
            crate::macos_permissions::check_resolved_user_path(&ordinary_with_docs_component),
            crate::macos_permissions::ProtectedPathCheck::TimedOut,
            "HOME timeout must be reported as TimedOut, not Protected"
        );
        let err = validate_workspace_roots(&[ordinary_with_docs_component
            .to_string_lossy()
            .into_owned()])
        .expect_err("parked resolution with Documents component and symlink HOME must fail closed with timeout");
        assert!(err.contains("timed out"), "unexpected error: {err}");
        assert!(
            !err.contains("inside a macOS TCC-protected folder"),
            "timeout must not be folded into protected-folder error: {err}"
        );
    }

    /// user resolves Git root inside dispatch | Given an in-process dispatch
    /// context and a protected Git repo | When `git_toplevel_tcc_safe` runs on
    /// a cache hit, a cache miss with valid auth, a `.git` timeout, and an
    /// expired auth state | Then cache hits skip `.git` probes, valid misses
    /// run a bounded `.git` lookup, timeouts fail closed to `None`, and
    /// expired auth returns `None` with zero `.git` probes.
    #[cfg(target_os = "macos")]
    #[test]
    fn user_dispatch_bounded_git_lookup_runs_only_on_cache_miss_with_valid_auth() {
        let _env_guard = crate::test_env::lock();
        let (_dir_cleanup, _home_guard, _base, home) = setup_test_home();
        let repo = home.join("Documents/dispatch-git-repo");
        fs::create_dir_all(&repo).unwrap();
        run_test_git(&repo, &["init", "-q"]);
        let snapshot = test_workspace_snapshot(&repo, None);

        let now_ms = Arc::new(std::sync::atomic::AtomicU64::new(1_700_000_000_000));
        let clock = now_ms.clone();
        let (controller, _host_tcc_guard) = activate_test_host_tcc(
            &home,
            5_000,
            true,
            Arc::new(move || clock.load(std::sync::atomic::Ordering::Relaxed)),
        );
        assert!(controller.verify_now().ready);

        invalidate_git_status_cache_all();
        reset_git_status_probe_count(&repo);
        GIT_STATUS_CACHE
            .get_or_init(|| Mutex::new(GitStatusCacheState::default()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .insert(
                repo.clone(),
                GitStatusCacheEntry {
                    expires_at: cache_now() + GIT_STATUS_CACHE_TTL,
                    value: Some(GitStatus {
                        root: repo.clone(),
                        dirty: false,
                        changed_files: 0,
                        source: "tcc_broker",
                        repo_identity: None,
                    }),
                    repo_identity: None,
                },
            );

        let _dispatch = crate::tcc_broker::InProcessBrokerDispatchGuard::enter();
        crate::fs_security::clear_resolution_faults();

        // 1. Cache hit skips bounded `.git` lookup.
        assert_eq!(git_toplevel_tcc_safe(&snapshot, &repo), Some(repo.clone()));
        assert_eq!(crate::fs_security::resolution_count(&repo.join(".git")), 0);

        // 2. Cache miss with valid cached auth uses bounded `.git` lookup.
        advance_git_status_clock(GIT_STATUS_CACHE_TTL + Duration::from_millis(1));
        assert_eq!(git_toplevel_tcc_safe(&snapshot, &repo), Some(repo.clone()));
        assert_eq!(crate::fs_security::resolution_count(&repo.join(".git")), 1);
        assert_eq!(git_status_probe_count(&repo), 0);

        // 3. `.git` timeout fails closed to `None`.
        crate::fs_security::inject_resolution_fault(
            &repo.join(".git"),
            0,
            crate::fs_security::ResolvedPath::TimedOut,
        );
        assert_eq!(git_toplevel_tcc_safe(&snapshot, &repo), None);
        crate::fs_security::clear_resolution_faults();

        // 4. Expired auth inside dispatch returns `None` without resolving `.git`.
        now_ms.fetch_add(6_000, std::sync::atomic::Ordering::Relaxed);
        assert!(!crate::tcc_auth::managed_host_protected_roots_ready_cached());
        assert_eq!(git_toplevel_tcc_safe(&snapshot, &repo), None);
        assert_eq!(crate::fs_security::resolution_count(&repo.join(".git")), 0);
    }

    /// user inspects projects without renewing TCC auth | Given single-host
    /// mode with declared protected Git roots and a worktree backed by a
    /// protected repo | When `projects::derive` runs with expired auth and
    /// then after an explicit `verify_now()` | Then expired auth triggers zero
    /// TCC or Git probes without poisoning the cache, and existing valid auth
    /// lets the next `derive` observe Git status without renewing.
    #[cfg(target_os = "macos")]
    #[test]
    fn user_implicit_discovery_uses_only_existing_auth_without_renewing() {
        let _env_guard = crate::test_env::lock();
        let (_dir_cleanup, _home_guard, _base, home) = setup_test_home();

        let declared_repo = home.join("Documents/declared-repo");
        fs::create_dir_all(&declared_repo).unwrap();
        run_test_git(&declared_repo, &["init", "-q"]);
        fs::write(declared_repo.join("dirty.txt"), "dirty\n").unwrap();

        let protected_repo = home.join("Documents/protected-repo");
        let protected_worktree = home.join(".herdr/worktrees/protected-repo/feat");
        fs::create_dir_all(&protected_repo).unwrap();
        fs::create_dir_all(protected_worktree.parent().unwrap()).unwrap();
        run_test_git(&protected_repo, &["init", "-q"]);
        fs::write(protected_repo.join("README.md"), "init\n").unwrap();
        run_test_git(&protected_repo, &["add", "README.md"]);
        run_test_git(
            &protected_repo,
            &[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=Test",
                "commit",
                "-q",
                "-m",
                "init",
            ],
        );
        run_test_git(
            &protected_repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat",
                protected_worktree.to_str().unwrap(),
            ],
        );
        fs::write(protected_worktree.join("wt-dirty.txt"), "dirty\n").unwrap();

        let config_dir = home.join(".config/herdr-mcp");
        fs::create_dir_all(&config_dir).unwrap();
        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let probes_c = probes.clone();
        let now_ms = Arc::new(std::sync::atomic::AtomicU64::new(1_700_000_000_000));
        let clock = now_ms.clone();
        let identity = crate::tcc_auth::RuntimeCodeIdentity {
            mode: "local-self-signed".to_owned(),
            identifier: Some("dev.herdr-mcp.host".to_owned()),
            team: None,
            cdhash: Some("1111111111111111111111111111111111111111".to_owned()),
            designated_requirement: None,
        };
        let controller = Arc::new(crate::tcc_auth::HostTccController::with_injected(
            true,
            config_dir,
            None,
            Some(crate::tcc_auth::managed_host_bundle_path(&home)),
            "dev.herdr-mcp.host".to_owned(),
            std::process::id(),
            "test-boot".to_owned(),
            Some(identity),
            5_000,
            Arc::new(move || {
                probes_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                crate::tcc_auth::BoundedProbeOutcome::Granted
            }),
            Arc::new(move || clock.load(std::sync::atomic::Ordering::Relaxed)),
        ));
        let _host_tcc_guard = crate::tcc_auth::HostTccActiveGuard::activate(controller.clone());
        let _tcc_guard = crate::tcc_broker::InProcessTccGuard::activate();

        assert!(controller.verify_now().ready);
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Expire host TCC auth before implicit discovery.
        now_ms.fetch_add(6_000, std::sync::atomic::Ordering::Relaxed);
        assert!(!crate::tcc_auth::managed_host_protected_roots_ready_cached());

        let snapshot = json!({
            "workspaces": [
                {
                    "workspace_id": "w1",
                    "name": "declared",
                    "worktree": {"checkout_path": declared_repo.to_string_lossy()},
                },
                {
                    "workspace_id": "w2",
                    "name": "wt",
                    "worktree": {
                        "checkout_path": protected_worktree.to_string_lossy(),
                        "repo_root": protected_repo.to_string_lossy(),
                    },
                },
            ],
            "panes": [
                {"pane_id": "w1:p1", "workspace_id": "w1", "cwd": declared_repo.to_string_lossy()},
                {"pane_id": "w2:p1", "workspace_id": "w2", "cwd": protected_worktree.to_string_lossy()},
            ],
            "agents": [],
        });

        invalidate_git_status_cache_all();
        reset_git_status_probe_count(&declared_repo);
        reset_git_status_probe_count(&protected_worktree);

        let before = derive(&snapshot);
        assert_eq!(
            probes.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "implicit discovery must never renew expired TCC auth"
        );
        assert_eq!(git_status_probe_count(&declared_repo), 0);
        assert_eq!(git_status_probe_count(&protected_worktree), 0);
        assert!(!before.projects[&declared_repo].git_status_observed);
        assert!(!before.projects[&protected_worktree].git_status_observed);

        // Explicitly verify auth, then implicit discovery uses existing auth
        // without renewing and without having poisoned GIT_STATUS_CACHE.
        assert!(controller.verify_now().ready);
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 2);
        let after = derive(&snapshot);
        assert_eq!(
            probes.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "derive after verify_now must reuse existing auth without renewing"
        );
        assert!(after.projects[&declared_repo].git_status_observed);
        assert!(after.projects[&declared_repo].dirty);
        assert!(after.projects[&protected_worktree].git_status_observed);
        assert!(after.projects[&protected_worktree].dirty);
    }

    #[cfg(unix)]
    #[test]
    fn user_routing_cache_rejects_stale_git_root_across_all_surfaces_when_dot_git_removed() {
        let _env_guard = crate::test_env::lock();
        clear_routing_cache_for_tests();
        crate::fs_security::clear_validated_roots_cache_for_tests();

        let base = temp_dir();
        let repo = base.join("repo");
        let sub = repo.join("sub");
        let state_dir = base.join("exec-state");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        run_test_git(&repo, &["init", "-q"]);
        let sibling = repo.join("sibling.txt");
        let child = sub.join("child.txt");
        fs::write(&sibling, "before\n").unwrap();
        fs::write(&child, "child\n").unwrap();

        let snap = json!({
            "workspaces": [{"workspace_id": "w1"}],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": sub}],
            "agents": [],
        });

        let _ = derive_routing_cached(&snap);
        let initial_read = crate::fs_tools::read(&snap, &json!({"path": sibling}));
        assert_eq!(initial_read["ok"], true, "initial read: {initial_read}");

        fs::remove_dir_all(repo.join(".git")).unwrap();

        let read_after = crate::fs_tools::read(&snap, &json!({"path": sibling}));
        assert_eq!(read_after["ok"], false);
        assert_eq!(read_after["reason"], "outside_managed_roots");

        let patch_text = format!(
            "*** Begin Patch\n*** Update File: {}\n@@\n-before\n+after\n*** End Patch",
            sibling.display()
        );
        let patch_after = crate::fs_patch::apply(
            &snap,
            &json!({"root": repo, "patch": patch_text, "confirm_dirty": true}),
        );
        assert_eq!(patch_after["ok"], false);
        assert_eq!(patch_after["reason"], "outside_managed_roots");
        assert_eq!(fs::read_to_string(&sibling).unwrap(), "before\n");

        let edit_sibling = crate::fs_mutation::edit(
            &snap,
            &json!({"path": sibling, "old_string": "before", "new_string": "after", "confirm_dirty": true}),
        );
        assert_eq!(edit_sibling["reason"], "outside_managed_roots");

        let write_sibling = crate::fs_mutation::write(
            &snap,
            &json!({"path": sibling, "content": "after\n", "overwrite": true, "confirm_dirty": true}),
        );
        assert_eq!(write_sibling["reason"], "outside_managed_roots");

        let edit_child = crate::fs_mutation::edit(
            &snap,
            &json!({"path": child, "old_string": "child", "new_string": "changed", "confirm_dirty": true}),
        );
        assert_eq!(
            edit_child["reason"],
            "operational_root_mutation_unsupported"
        );

        let write_child = crate::fs_mutation::write(
            &snap,
            &json!({"path": child, "content": "changed\n", "overwrite": true, "confirm_dirty": true}),
        );
        assert_eq!(
            write_child["reason"],
            "operational_root_mutation_unsupported"
        );

        let registry = crate::exec_sessions::ExecRegistry::new(state_dir).unwrap();
        let exec_start = crate::exec_tools::start_core(
            &snap,
            &registry,
            &json!({"root": repo, "command": "echo hi"}),
        );
        assert_eq!(exec_start["ok"], false);
        assert_eq!(exec_start["reason"], "outside_managed_roots");

        let store = Arc::new(Mutex::new(
            crate::state_store::StateStore::open(":memory:").unwrap(),
        ));
        let util_explicit = crate::utility_exec::run_durable_for_core(
            &snap,
            &registry,
            &store,
            &json!({"workspace": "w1", "project_root": repo, "command": "echo hi"}),
        );
        assert_eq!(util_explicit["ok"], false);
        assert_eq!(util_explicit["reason"], "project_root_not_in_workspace");
        let candidates = util_explicit["candidates"].as_array().unwrap();
        assert!(candidates.contains(&json!(sub.to_string_lossy())));
        assert!(!candidates.contains(&json!(repo.to_string_lossy())));

        let util_implicit = crate::utility_exec::run_durable_for_core(
            &snap,
            &registry,
            &store,
            &json!({"workspace": "w1", "command": "pwd"}),
        );
        assert_eq!(util_implicit["ok"], true, "util_implicit: {util_implicit}");
        assert_eq!(util_implicit["project_root"], json!(sub.to_string_lossy()));

        fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn user_routing_cache_allows_write_and_patch_when_operational_root_gains_dot_git() {
        let _env_guard = crate::test_env::lock();
        clear_routing_cache_for_tests();
        crate::fs_security::clear_validated_roots_cache_for_tests();

        let base = temp_dir();
        let root = base.join("op-to-git");
        fs::create_dir_all(&root).unwrap();
        let note = root.join("note.txt");
        fs::write(&note, "v1\n").unwrap();

        let snap = json!({
            "workspaces": [{"workspace_id": "w1"}],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": root}],
            "agents": [],
        });

        let before_write = crate::fs_mutation::write(
            &snap,
            &json!({"path": note, "content": "v2\n", "overwrite": true, "confirm_dirty": true}),
        );
        assert_eq!(
            before_write["reason"],
            "operational_root_mutation_unsupported"
        );

        run_test_git(&root, &["init", "-q"]);

        let patch_text = format!(
            "*** Begin Patch\n*** Update File: {}\n@@\n-v1\n+v2\n*** End Patch",
            note.display()
        );
        let patch_after = crate::fs_patch::apply(
            &snap,
            &json!({"root": root, "patch": patch_text, "confirm_dirty": true}),
        );
        assert_eq!(patch_after["ok"], true, "patch_after: {patch_after}");

        let write_after = crate::fs_mutation::write(
            &snap,
            &json!({"path": note, "content": "v3\n", "overwrite": true, "confirm_dirty": true}),
        );
        assert_eq!(write_after["ok"], true, "write_after: {write_after}");

        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn user_routing_cache_keeps_declared_checkout_without_dot_git_writable_matching_main() {
        let _env_guard = crate::test_env::lock();
        clear_routing_cache_for_tests();
        crate::fs_security::clear_validated_roots_cache_for_tests();

        let base = temp_dir();
        let root = base.join("declared-no-git");
        fs::create_dir_all(&root).unwrap();
        let file = root.join("file.txt");
        fs::write(&file, "v1\n").unwrap();

        let snap = json!({
            "workspaces": [{
                "workspace_id": "w1",
                "worktree": {"checkout_path": root},
            }],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": root}],
            "agents": [],
        });

        reset_routing_cache_derive_count();
        let first = derive_routing_cached(&snap);
        let second = derive_routing_cached(&snap);
        assert!(
            Arc::ptr_eq(&first, &second),
            "declared checkout must hit cache"
        );
        assert_eq!(routing_cache_derive_count(), 1);

        let patch_text = format!(
            "*** Begin Patch\n*** Update File: {}\n@@\n-v1\n+v2\n*** End Patch",
            file.display()
        );
        let patch_res = crate::fs_patch::apply(
            &snap,
            &json!({"root": root, "patch": patch_text, "confirm_dirty": true}),
        );
        assert_eq!(patch_res["ok"], true, "patch_res: {patch_res}");

        let write_res = crate::fs_mutation::write(
            &snap,
            &json!({"path": file, "content": "v3\n", "overwrite": true, "confirm_dirty": true}),
        );
        assert_eq!(write_res["ok"], true, "write_res: {write_res}");

        fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn user_routing_cache_hits_on_scroll_misses_on_routing_inputs_and_distinguishes_git_vs_operational_probes()
     {
        let _env_guard = crate::test_env::lock();
        clear_routing_cache_for_tests();
        crate::fs_security::clear_validated_roots_cache_for_tests();
        crate::fs_security::clear_resolution_faults();

        let base = temp_dir();
        let git_root = base.join("git-repo");
        let op_root = base.join("op-dir");
        fs::create_dir_all(&git_root).unwrap();
        fs::create_dir_all(&op_root).unwrap();
        run_test_git(&git_root, &["init", "-q"]);

        let git_snap = json!({
            "workspaces": [{"workspace_id": "w1"}],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": git_root, "scroll_offset": 0}],
            "agents": [],
        });
        let git_snap_scroll = json!({
            "workspaces": [{"workspace_id": "w1"}],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": git_root, "scroll_offset": 42}],
            "agents": [],
        });

        reset_routing_cache_derive_count();
        crate::fs_security::clear_resolution_faults();
        let t1 = derive_routing_cached(&git_snap);
        let r1 = crate::fs_security::validated_roots_cached(&git_snap);
        assert_eq!(routing_cache_derive_count(), 1);
        crate::fs_security::clear_resolution_faults();

        let t2 = derive_routing_cached(&git_snap_scroll);
        let r2 = crate::fs_security::validated_roots_cached(&git_snap_scroll);
        assert!(Arc::ptr_eq(&t1, &t2));
        assert!(Arc::ptr_eq(&r1, &r2));
        assert_eq!(routing_cache_derive_count(), 1);
        assert_eq!(
            crate::fs_security::resolution_count(&git_root),
            0,
            "Git root hit must perform 0 resolution probes"
        );

        let op_snap = json!({
            "workspaces": [{"workspace_id": "w1"}],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": op_root, "scroll_offset": 0}],
            "agents": [],
        });
        let op_snap_scroll = json!({
            "workspaces": [{"workspace_id": "w1"}],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": op_root, "scroll_offset": 99}],
            "agents": [],
        });

        let _ = crate::fs_security::validated_roots_cached(&op_snap);
        assert!(crate::fs_security::resolution_count(&op_root) >= 1);
        crate::fs_security::clear_resolution_faults();
        let before_op_hit = routing_cache_derive_count();
        let op_r2 = crate::fs_security::validated_roots_cached(&op_snap_scroll);
        assert_eq!(op_r2.as_slice(), std::slice::from_ref(&op_root));
        assert_eq!(routing_cache_derive_count(), before_op_hit);
        assert_eq!(
            crate::fs_security::resolution_count(&op_root),
            1,
            "operational root hit must perform exactly 1 bounded witness check"
        );

        // Changing routing inputs must immediately miss:
        // 1) declared checkout_path
        let before = routing_cache_derive_count();
        let _ = derive_routing_cached(&json!({
            "workspaces": [{"workspace_id": "w1", "worktree": {"checkout_path": git_root}}],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": git_root}],
            "agents": [],
        }));
        assert_eq!(routing_cache_derive_count(), before + 1);

        // 2) protected repo_key/repo_root even without workspace_id
        #[cfg(target_os = "macos")]
        {
            let protected_repo_key = home_dir().unwrap().join("Documents/protected-repo-key");
            let before = routing_cache_derive_count();
            let _ = derive_routing_cached(&json!({
                "workspaces": [{"worktree": {"checkout_path": git_root, "repo_key": protected_repo_key}}],
                "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": git_root}],
                "agents": [],
            }));
            assert_eq!(routing_cache_derive_count(), before + 1);
        }

        // 3) pane_to_workspace
        let before = routing_cache_derive_count();
        let _ = derive_routing_cached(&json!({
            "workspaces": [{"workspace_id": "w1"}],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w2", "cwd": git_root}],
            "agents": [],
        }));
        assert_eq!(routing_cache_derive_count(), before + 1);

        // 4) pane cwd
        let before = routing_cache_derive_count();
        let _ = derive_routing_cached(&json!({
            "workspaces": [{"workspace_id": "w1"}],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": base}],
            "agents": [],
        }));
        assert_eq!(routing_cache_derive_count(), before + 1);

        // 5) HOME change
        let _home_guard = TestHomeRestore(std::env::var_os("HOME"));
        let other_home = base.join("other-home");
        fs::create_dir_all(&other_home).unwrap();
        unsafe {
            std::env::set_var("HOME", &other_home);
        }
        let before = routing_cache_derive_count();
        let _ = derive_routing_cached(&git_snap);
        assert_eq!(routing_cache_derive_count(), before + 1);

        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn user_routing_cache_enforces_cap_ttl_unpublished_fence_and_test_env_lock_guard() {
        // Test-env lock guard check on a thread that does not own test_env::lock()
        let unguarded_routing = std::thread::spawn(|| {
            clear_routing_cache_for_tests();
        })
        .join();
        assert!(
            unguarded_routing.is_err(),
            "clear_routing_cache_for_tests must panic without test_env::lock()"
        );
        let unguarded_roots = std::thread::spawn(|| {
            crate::fs_security::clear_validated_roots_cache_for_tests();
        })
        .join();
        assert!(
            unguarded_roots.is_err(),
            "clear_validated_roots_cache_for_tests must panic without test_env::lock()"
        );

        let _env_guard = crate::test_env::lock();
        clear_routing_cache_for_tests();
        crate::fs_security::clear_validated_roots_cache_for_tests();

        let base = temp_dir();
        fs::create_dir_all(&base).unwrap();

        // CAP bound check
        for idx in 0..(ROUTING_CACHE_CAP + 4) {
            let dir = base.join(format!("cap-{idx}"));
            fs::create_dir_all(&dir).unwrap();
            let snap = json!({
                "workspaces": [{"workspace_id": "w1", "worktree": {"checkout_path": dir}}],
                "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": dir}],
                "agents": [],
            });
            let _ = derive_routing_cached(&snap);
        }
        assert!(routing_cache_len() > 0);
        assert!(routing_cache_len() <= ROUTING_CACHE_CAP);

        // TTL check via RoutingClockGuard
        clear_routing_cache_for_tests();
        crate::fs_security::clear_validated_roots_cache_for_tests();
        let ttl_dir = base.join("ttl-dir");
        fs::create_dir_all(&ttl_dir).unwrap();
        let ttl_snap = json!({
            "workspaces": [{"workspace_id": "w1", "worktree": {"checkout_path": ttl_dir}}],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": ttl_dir}],
            "agents": [],
        });
        reset_routing_cache_derive_count();
        {
            let clock = RoutingClockGuard::new();
            let _ = derive_routing_cached(&ttl_snap);
            assert_eq!(routing_cache_derive_count(), 1);
            clock.advance(ROUTING_CACHE_TTL + Duration::from_millis(1));
            let _ = derive_routing_cached(&ttl_snap);
            assert_eq!(routing_cache_derive_count(), 2);
        }

        // Slow-derivation unpublished fence: clear mid-derivation -> cache_meta.is_none() & Layer 2 stays empty
        clear_routing_cache_for_tests();
        crate::fs_security::clear_validated_roots_cache_for_tests();
        set_next_routing_derive_hook(Some(Box::new(|| {
            clear_routing_cache_for_tests();
        })));
        let res = derive_routing_cached_with_meta(&ttl_snap);
        assert!(
            res.cache_meta.is_none(),
            "mid-derivation clear must prevent publishing into ROUTING_CACHE"
        );
        assert_eq!(routing_cache_len(), 0);
        let _ = crate::fs_security::validated_roots_cached(&ttl_snap);
        // After a fresh non-interrupted call, Layer 2 caches; so check directly with hook:
        clear_routing_cache_for_tests();
        crate::fs_security::clear_validated_roots_cache_for_tests();
        set_next_routing_derive_hook(Some(Box::new(|| {
            clear_routing_cache_for_tests();
        })));
        let _ = crate::fs_security::validated_roots_cached(&ttl_snap);
        assert_eq!(routing_cache_len(), 0);
        assert_eq!(crate::fs_security::validated_roots_cache_len(), 0);

        fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn user_routing_cache_keeps_target_symlink_escape_and_secret_denial_live() {
        let _env_guard = crate::test_env::lock();
        clear_routing_cache_for_tests();
        crate::fs_security::clear_validated_roots_cache_for_tests();

        let base = temp_dir();
        let repo = base.join("repo");
        let outside = base.join("outside");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&outside).unwrap();
        run_test_git(&repo, &["init", "-q"]);
        let outside_file = outside.join("leak.txt");
        fs::write(&outside_file, "secret\n").unwrap();

        let snap = json!({
            "workspaces": [{"workspace_id": "w1"}],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": repo}],
            "agents": [],
        });

        reset_routing_cache_derive_count();
        let _ = derive_routing_cached(&snap);
        assert_eq!(routing_cache_derive_count(), 1);

        let link = repo.join("escape.txt");
        std::os::unix::fs::symlink(&outside_file, &link).unwrap();
        let escape_res = crate::fs_tools::read(&snap, &json!({"path": link}));
        assert_eq!(escape_res["reason"], "symlink_escape");

        let env_file = repo.join(".env");
        fs::write(&env_file, "TOKEN=123\n").unwrap();
        let secret_res = crate::fs_tools::read(&snap, &json!({"path": env_file}));
        assert_eq!(secret_res["reason"], "secret_path_denied");
        assert_eq!(routing_cache_derive_count(), 1);

        fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn user_routing_cache_caps_protected_broker_entry_to_git_status_ttl_and_invalidates_immediately()
     {
        let _env_guard = crate::test_env::lock();
        clear_routing_cache_for_tests();
        crate::fs_security::clear_validated_roots_cache_for_tests();
        invalidate_git_status_cache_all();

        let (_dir_cleanup, _home_guard, _base, home) = setup_test_home();
        let repo = home.join("Documents/protected-cache-repo");
        fs::create_dir_all(&repo).unwrap();
        run_test_git(&repo, &["init", "-q"]);
        let (_controller, _host_tcc_guard) =
            activate_test_host_tcc(&home, 60_000, true, Arc::new(|| 1_700_000_000_000));
        let snap = test_workspace_snapshot(&repo, None);

        // Populate GIT_STATUS_CACHE first, then advance git_status_clock by 150ms (100ms remaining).
        let _ = derive(&snap);
        advance_git_status_clock(Duration::from_millis(150));

        // Shift thread-local routing clock too, proving dual-clock alignment.
        let _routing_clock = RoutingClockGuard::new();
        _routing_clock.advance(Duration::from_millis(500));

        reset_routing_cache_derive_count();
        let first = derive_routing_cached_with_meta(&snap);
        let meta = first
            .cache_meta
            .expect("published broker status must allow caching");
        assert!(
            meta.expires_at <= routing_cache_now() + Duration::from_millis(100),
            "broker routing entry must cap expires_at to remaining GIT_STATUS_CACHE TTL"
        );
        assert_eq!(routing_cache_derive_count(), 1);

        // Still valid before 100ms elapses
        let hit = derive_routing_cached_with_meta(&snap);
        assert!(hit.cache_meta.is_some());
        assert_eq!(routing_cache_derive_count(), 1);

        // Advancing git_status_clock by 101ms expires both GIT_STATUS_CACHE and routing entry (no 250+250ms stack)
        advance_git_status_clock(Duration::from_millis(101));
        let after_expiry = derive_routing_cached_with_meta(&snap);
        assert_eq!(routing_cache_derive_count(), 2);
        assert!(after_expiry.cache_meta.is_some());

        // Immediate invalidation via invalidate_git_status_cache_for_path
        invalidate_git_status_cache_for_path(&repo);
        let after_inval = derive_routing_cached_with_meta(&snap);
        assert_eq!(routing_cache_derive_count(), 3);
        let _ = after_inval;

        // In-process broker dispatch bypasses both Layer 1 and Layer 2
        let hello = repo.join("hello.txt");
        fs::write(&hello, "hello\n").unwrap();
        let _tcc_guard = crate::tcc_broker::InProcessTccGuard::activate();
        clear_routing_cache_for_tests();
        crate::fs_security::clear_validated_roots_cache_for_tests();
        let fs_val = crate::tcc_broker::route_fs_git("fs_read", &snap, &json!({"path": hello}))
            .unwrap()
            .unwrap();
        assert_eq!(fs_val["ok"], true, "unexpected fs_read: {fs_val}");
        assert_eq!(routing_cache_len(), 0);
        assert_eq!(crate::fs_security::validated_roots_cache_len(), 0);
    }
}
