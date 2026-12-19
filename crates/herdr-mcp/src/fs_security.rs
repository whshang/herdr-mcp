use crate::projects::{self, ProjectTopology};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct ManagedPath {
    pub root: PathBuf,
    pub resolved: PathBuf,
    pub real: PathBuf,
    /// Root kind proven by the same pass that accepted `root`.
    ///
    /// A mutation decision reuses this instead of probing the root again: a
    /// second probe that times out would otherwise read as "not an operational
    /// root" and skip the fail-closed Git-dirty refusal. `None` when the
    /// caller supplied the root itself (the in-root helpers).
    pub(crate) root_kind: Option<RootKind>,
}

/// Outcome of one bounded real-path resolution.
///
/// The four states exist so a timeout can never be read as a proven result:
/// [`ResolvedPath::NotFound`] is a proven absence, [`ResolvedPath::Denied`] a
/// proven refusal, [`ResolvedPath::TimedOut`] means "unknown" (macOS is still
/// showing a consent prompt), and only [`ResolvedPath::Verified`] carries the
/// real directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResolvedPath {
    Verified(PathBuf),
    NotFound,
    Denied,
    // Only the macOS consent-gated probe can time out.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    TimedOut,
}

#[cfg(target_os = "macos")]
fn map_bounded_real_path(outcome: crate::macos_permissions::BoundedRealPath) -> ResolvedPath {
    match outcome {
        crate::macos_permissions::BoundedRealPath::Resolved(real) => ResolvedPath::Verified(real),
        crate::macos_permissions::BoundedRealPath::NotFound => ResolvedPath::NotFound,
        crate::macos_permissions::BoundedRealPath::Failed => ResolvedPath::Denied,
        crate::macos_permissions::BoundedRealPath::TimedOut => ResolvedPath::TimedOut,
    }
}

#[cfg(not(target_os = "macos"))]
fn canonicalize_resolved(path: &Path) -> ResolvedPath {
    // No other target gates path resolution behind a consent prompt, so an
    // ordinary canonicalize already carries the same four states.
    match std::fs::canonicalize(path) {
        Ok(real) => ResolvedPath::Verified(real),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => ResolvedPath::NotFound,
        Err(_) => ResolvedPath::Denied,
    }
}

/// Resolve `path` to its real directory through the single consent-gated probe
/// slot.
///
/// Every caller whose answer must survive a pending macOS consent prompt goes
/// through here, and each decision point picks its own fail-closed answer for
/// the uncertainty states instead of collapsing them into "missing".
pub(crate) fn resolve_bounded(path: &Path) -> ResolvedPath {
    #[cfg(test)]
    if let Some(state) = injected_resolution(path) {
        return state;
    }
    #[cfg(target_os = "macos")]
    {
        map_bounded_real_path(crate::macos_permissions::bounded_real_path(path))
    }
    #[cfg(not(target_os = "macos"))]
    {
        canonicalize_resolved(path)
    }
}

#[cfg(unix)]
fn resolve_home_ancestor_bounded(path: &Path, home: &Path) -> ResolvedPath {
    #[cfg(test)]
    if let Some(state) = injected_resolution(path) {
        return state;
    }
    #[cfg(target_os = "macos")]
    {
        map_bounded_real_path(
            crate::macos_permissions::bounded_real_path_for_home_ancestor(path, home),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = home;
        canonicalize_resolved(path)
    }
}

/// Test-only resolution fault: after `remaining` ordinary resolutions of
/// `path`, answer `state` instead.
#[cfg(test)]
struct ResolutionFault {
    path: PathBuf,
    remaining: usize,
    state: ResolvedPath,
}

#[cfg(test)]
thread_local! {
    static RESOLUTION_FAULTS: std::cell::RefCell<Vec<ResolutionFault>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static RESOLUTION_LOG: std::cell::RefCell<Vec<PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Answer an injected fault for `path`, or `None` to resolve for real.
#[cfg(test)]
fn injected_resolution(path: &Path) -> Option<ResolvedPath> {
    RESOLUTION_LOG.with(|log| log.borrow_mut().push(path.to_path_buf()));
    RESOLUTION_FAULTS.with(|faults| {
        let mut faults = faults.borrow_mut();
        let fault = faults.iter_mut().find(|fault| fault.path == path)?;
        if fault.remaining > 0 {
            fault.remaining -= 1;
            return None;
        }
        Some(fault.state.clone())
    })
}

/// Make `path` answer `state` once it has resolved normally `after_ok` times.
#[cfg(test)]
pub(crate) fn inject_resolution_fault(path: &Path, after_ok: usize, state: ResolvedPath) {
    RESOLUTION_FAULTS.with(|faults| {
        let mut faults = faults.borrow_mut();
        faults.retain(|fault| fault.path != path);
        faults.push(ResolutionFault {
            path: path.to_path_buf(),
            remaining: after_ok,
            state,
        });
    });
}

#[cfg(test)]
pub(crate) fn clear_resolution_faults() {
    RESOLUTION_FAULTS.with(|faults| faults.borrow_mut().clear());
    RESOLUTION_LOG.with(|log| log.borrow_mut().clear());
}

/// How often the calling test thread resolved `path` (through any state).
#[cfg(test)]
pub(crate) fn resolution_count(path: &Path) -> usize {
    RESOLUTION_LOG.with(|log| log.borrow().iter().filter(|seen| *seen == path).count())
}

pub fn managed_roots(snapshot: &Value) -> Vec<PathBuf> {
    managed_roots_from(&projects::derive_routing(snapshot))
}

/// Unified validated-root access surface: managed Git roots plus vcs-less
/// Operational roots proven by the live topology.
///
/// `validated_roots_from` is the single root set for the read/exec surface
/// (`herdr_fs_read` / `herdr_fs_list` / `herdr_fs_grep` / `herdr_exec`).
/// [`managed_roots_from`] keeps the pre-existing Git-only meaning for every
/// Git-oriented consumer, so Git semantics are unchanged.
pub fn validated_roots_from(topology: &ProjectTopology) -> Vec<PathBuf> {
    validated_roots_with_kinds(topology)
        .into_iter()
        .map(|(root, _)| root)
        .collect()
}

pub fn validated_roots_cached(snapshot: &Value) -> Arc<Vec<PathBuf>> {
    let cached = projects::derive_routing_cached_with_meta(snapshot);
    validated_roots_from_cached(&cached)
}

const VALIDATED_ROOTS_CACHE_CAP: usize = 32;

#[derive(Debug, Clone)]
struct HomeWitness {
    home: PathBuf,
    expected_real: Option<PathBuf>,
    #[cfg(unix)]
    expected_identity: Option<FileIdentity>,
}

impl HomeWitness {
    fn capture(home: &Path) -> Self {
        #[cfg(unix)]
        let resolved = resolve_home_ancestor_bounded(home, home);
        #[cfg(not(unix))]
        let resolved = resolve_bounded(home);
        let expected_real = match resolved {
            ResolvedPath::Verified(real) => Some(real),
            _ => None,
        };
        #[cfg(unix)]
        let expected_identity = expected_real
            .as_deref()
            .and_then(|real| witness_metadata(real, Some(home)))
            .and_then(|meta| file_identity(&meta));
        Self {
            home: home.to_path_buf(),
            expected_real,
            #[cfg(unix)]
            expected_identity,
        }
    }

    fn is_valid(&self) -> bool {
        if home_dir().as_deref() != Some(self.home.as_path()) {
            return false;
        }
        #[cfg(unix)]
        let resolved = resolve_home_ancestor_bounded(&self.home, &self.home);
        #[cfg(not(unix))]
        let resolved = resolve_bounded(&self.home);
        let ResolvedPath::Verified(real) = resolved else {
            return false;
        };
        if self.expected_real.as_ref() != Some(&real) {
            return false;
        }
        #[cfg(unix)]
        {
            let identity =
                witness_metadata(&real, Some(&self.home)).and_then(|meta| file_identity(&meta));
            if identity.is_none() || identity != self.expected_identity {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Clone)]
struct OperationalRootWitness {
    root: PathBuf,
    expected_real: Option<PathBuf>,
    #[cfg(unix)]
    expected_identity: Option<FileIdentity>,
    extra_cwds: Vec<PathBuf>,
}

impl OperationalRootWitness {
    fn is_valid(&self, home: Option<&Path>) -> bool {
        let Some(expected_real) = &self.expected_real else {
            return true;
        };
        let ResolvedPath::Verified(real) = resolve_bounded(&self.root) else {
            return false;
        };
        if &real != expected_real {
            return false;
        }
        #[cfg(unix)]
        {
            let Some(meta) = witness_metadata(&real, home) else {
                return false;
            };
            if !meta.is_dir() {
                return false;
            }
            let identity = file_identity(&meta);
            if identity.is_none() || identity != self.expected_identity {
                return false;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = home;
            if !real.is_dir() {
                return false;
            }
        }
        for cwd in &self.extra_cwds {
            match resolve_bounded(cwd) {
                ResolvedPath::Verified(cwd_real) if &cwd_real == expected_real => {}
                _ => return false,
            }
        }
        true
    }
}

#[cfg(unix)]
fn witness_metadata(real: &Path, home: Option<&Path>) -> Option<std::fs::Metadata> {
    #[cfg(target_os = "macos")]
    {
        crate::macos_permissions::bounded_resolved_metadata(real, home).and_then(Result::ok)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = home;
        std::fs::metadata(real).ok()
    }
}

struct ValidatedRootsCacheEntry {
    expires_at: Instant,
    roots: Arc<Vec<PathBuf>>,
    roots_with_kinds: Arc<Vec<(PathBuf, Option<RootKind>)>>,
    home_witness: Option<HomeWitness>,
    operational_witnesses: Vec<OperationalRootWitness>,
}

#[derive(Default)]
struct ValidatedRootsCacheState {
    entries: HashMap<u64, ValidatedRootsCacheEntry>,
    clear_epoch: u64,
}

static VALIDATED_ROOTS_CACHE: OnceLock<Mutex<ValidatedRootsCacheState>> = OnceLock::new();

#[cfg(test)]
fn has_active_resolution_faults() -> bool {
    RESOLUTION_FAULTS.with(|faults| !faults.borrow().is_empty())
}

struct CachedValidatedRoots {
    roots: Arc<Vec<PathBuf>>,
    roots_with_kinds: Arc<Vec<(PathBuf, Option<RootKind>)>>,
}

struct ComputedValidatedRoots {
    entries: Vec<(PathBuf, RootKind)>,
    home_witness: Option<HomeWitness>,
    operational_witnesses: Vec<OperationalRootWitness>,
    all_operational_validated: bool,
    has_delegated: bool,
}

fn validated_roots_cache_lookup_or_compute(
    cached: &projects::CachedTopology,
) -> CachedValidatedRoots {
    #[cfg(test)]
    if has_active_resolution_faults() {
        let with_kinds = Arc::new(validated_roots_with_optional_kinds(&cached.topology));
        let roots = Arc::new(with_kinds.iter().map(|(root, _)| root.clone()).collect());
        return CachedValidatedRoots {
            roots,
            roots_with_kinds: with_kinds,
        };
    }

    let Some(meta) = cached.cache_meta else {
        let with_kinds = Arc::new(validated_roots_with_optional_kinds(&cached.topology));
        let roots = Arc::new(with_kinds.iter().map(|(root, _)| root.clone()).collect());
        return CachedValidatedRoots {
            roots,
            roots_with_kinds: with_kinds,
        };
    };

    let cache =
        VALIDATED_ROOTS_CACHE.get_or_init(|| Mutex::new(ValidatedRootsCacheState::default()));
    let now = projects::routing_cache_now();
    let hit = {
        let state = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .entries
            .get(&meta.id)
            .filter(|entry| entry.expires_at > now)
            .map(|entry| {
                (
                    entry.roots.clone(),
                    entry.roots_with_kinds.clone(),
                    entry.home_witness.clone(),
                    entry.operational_witnesses.clone(),
                )
            })
    };

    if let Some((roots, roots_with_kinds, home_witness, op_witnesses)) = hit {
        let home_ok = home_witness.as_ref().is_none_or(HomeWitness::is_valid);
        let home_ref = home_witness.as_ref().map(|item| item.home.as_path());
        let ops_ok = home_ok && op_witnesses.iter().all(|w| w.is_valid(home_ref));
        if ops_ok {
            return CachedValidatedRoots {
                roots,
                roots_with_kinds,
            };
        }
    }

    let started_clear_epoch = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear_epoch;
    let started_at = projects::routing_cache_now();

    let computed = compute_validated_roots_with_witnesses(&cached.topology);
    let roots_with_kinds = Arc::new(
        computed
            .entries
            .into_iter()
            .map(|(root, kind)| (root, Some(kind)))
            .collect::<Vec<_>>(),
    );
    let roots = Arc::new(
        roots_with_kinds
            .iter()
            .map(|(root, _)| root.clone())
            .collect::<Vec<_>>(),
    );

    if !computed.all_operational_validated {
        return CachedValidatedRoots {
            roots,
            roots_with_kinds,
        };
    }

    let effective_expires_at = if computed.has_delegated {
        meta.expires_at
            .min(started_at + projects::BROKER_ROUTING_CACHE_TTL)
    } else {
        meta.expires_at
    };
    let now_after = projects::routing_cache_now();
    if now_after >= effective_expires_at {
        return CachedValidatedRoots {
            roots,
            roots_with_kinds,
        };
    }

    let mut state = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.clear_epoch != started_clear_epoch {
        return CachedValidatedRoots {
            roots,
            roots_with_kinds,
        };
    }
    if state.entries.len() >= VALIDATED_ROOTS_CACHE_CAP && !state.entries.contains_key(&meta.id) {
        state
            .entries
            .retain(|_, entry| entry.expires_at > now_after);
        if state.entries.len() >= VALIDATED_ROOTS_CACHE_CAP {
            state.entries.clear();
        }
    }
    state.entries.insert(
        meta.id,
        ValidatedRootsCacheEntry {
            expires_at: effective_expires_at,
            roots: roots.clone(),
            roots_with_kinds: roots_with_kinds.clone(),
            home_witness: computed.home_witness,
            operational_witnesses: computed.operational_witnesses,
        },
    );

    CachedValidatedRoots {
        roots,
        roots_with_kinds,
    }
}

pub(crate) fn validated_roots_from_cached(cached: &projects::CachedTopology) -> Arc<Vec<PathBuf>> {
    validated_roots_cache_lookup_or_compute(cached).roots
}

fn validated_roots_with_optional_kinds_cached(
    cached: &projects::CachedTopology,
) -> Arc<Vec<(PathBuf, Option<RootKind>)>> {
    validated_roots_cache_lookup_or_compute(cached).roots_with_kinds
}

#[cfg(test)]
pub(crate) fn validated_roots_cache_len() -> usize {
    VALIDATED_ROOTS_CACHE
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
pub(crate) fn clear_validated_roots_cache_for_tests() {
    assert!(
        crate::test_env::lock_is_owned_by_current_thread(),
        "clear_validated_roots_cache_for_tests outside a held test_env::lock() guard"
    );
    if let Some(cache) = VALIDATED_ROOTS_CACHE.get() {
        let mut state = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.entries.clear();
        state.clear_epoch = state.clear_epoch.saturating_add(1);
    }
}

/// Validated roots paired with the kind proven by the same pass.
///
/// This is the single place a root kind is decided for a request: the read and
/// mutation surfaces both consume this projection, so a mutation never re-probes
/// the root it was just authorized against.
fn validated_roots_with_kinds(topology: &ProjectTopology) -> Vec<(PathBuf, RootKind)> {
    compute_validated_roots_with_witnesses(topology).entries
}

fn compute_validated_roots_with_witnesses(topology: &ProjectTopology) -> ComputedValidatedRoots {
    let home = home_dir();
    let mut cached_home_guard: Option<HomeGuard> = None;
    let mut entries = Vec::new();
    let mut op_witnesses = Vec::new();
    let mut all_operational_validated = true;
    let mut has_delegated = false;

    for project in topology.projects.values() {
        match project.vcs {
            Some("git") if project.managed => {
                entries.push((project.root.clone(), RootKind::Git));
            }
            None => {
                let (status, witness) = operational_root_status_with_guard(
                    project,
                    home.as_deref(),
                    &mut cached_home_guard,
                );
                match status {
                    ProjectRootValidation::Validated(kind) => {
                        entries.push((project.root.clone(), kind));
                        if let Some(witness) = witness {
                            if witness.expected_real.is_none() {
                                has_delegated = true;
                            }
                            op_witnesses.push(witness);
                        }
                    }
                    ProjectRootValidation::Unvalidated | ProjectRootValidation::Indeterminate => {
                        all_operational_validated = false;
                    }
                }
            }
            _ => {}
        }
    }

    let home_witness = (!op_witnesses.is_empty())
        .then(|| home.as_deref().map(HomeWitness::capture))
        .flatten();
    ComputedValidatedRoots {
        entries: sorted_deepest_first_by_root(entries),
        home_witness,
        operational_witnesses: op_witnesses,
        all_operational_validated,
        has_delegated,
    }
}

/// Extract managed Git roots from an already-derived routing topology.
///
/// Git roots are exactly the `managed && vcs == Some("git")` projects; this
/// stays Git-only so no Git-oriented consumer widens silently.
///
/// Prefer this when the same request also needs busy-agent checks so the
/// cwd→git-root identity is resolved once for the snapshot.
pub fn managed_roots_from(topology: &ProjectTopology) -> Vec<PathBuf> {
    sorted_deepest_first(
        topology
            .projects
            .values()
            .filter(|project| project.managed && project.vcs == Some("git"))
            .map(|project| project.root.clone())
            .collect(),
    )
}

fn sorted_deepest_first(mut roots: Vec<PathBuf>) -> Vec<PathBuf> {
    roots.sort_by(|left, right| {
        right
            .components()
            .count()
            .cmp(&left.components().count())
            .then_with(|| left.cmp(right))
    });
    roots.dedup();
    roots
}

/// Same deepest-first order for root/kind pairs, so lookup order is unchanged.
fn sorted_deepest_first_by_root(mut entries: Vec<(PathBuf, RootKind)>) -> Vec<(PathBuf, RootKind)> {
    entries.sort_by(|(left, _), (right, _)| {
        right
            .components()
            .count()
            .cmp(&left.components().count())
            .then_with(|| left.cmp(right))
    });
    entries.dedup_by(|(left, _), (right, _)| left == right);
    entries
}

/// Whether a root validated by the unified surface is vcs-less Operational.
///
/// Operational roots are read/exec-only: mutations that rely on Git-dirty
/// confirmation must fail closed for them instead of fabricating Git state.
pub fn is_operational_root(topology: &ProjectTopology, root: &Path) -> bool {
    topology.projects.get(root).is_some_and(|project| {
        root_kind_of(project).is_some_and(|(_, kind)| kind == RootKind::Operational)
    })
}

/// Deterministic fail-closed guard for mutations whose safety depends on
/// Git-dirty confirmation. Returns the error value when `root` is an
/// operational root, otherwise `None`.
pub fn reject_operational_root_mutation(topology: &ProjectTopology, root: &Path) -> Option<Value> {
    is_operational_root(topology, root).then(|| operational_root_mutation_error(root))
}

/// The same fail-closed refusal for a target whose root kind was decided by the
/// validation pass that produced it.
///
/// No second probe happens here: re-resolving the root could time out and read
/// as "not an operational root", which would silently skip the refusal a first,
/// verified pass had already established.
pub fn reject_operational_root_mutation_verified(target: &ManagedPath) -> Option<Value> {
    (target.root_kind == Some(RootKind::Operational))
        .then(|| operational_root_mutation_error(&target.root))
}

fn operational_root_mutation_error(root: &Path) -> Value {
    json!({
        "ok": false,
        "reason": "operational_root_mutation_unsupported",
        "root": root.to_string_lossy(),
        "hint": "this vcs-less operational root has no Git dirty state to confirm against; write inside a Git-backed project root, or restrict this change to reading it",
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RootKind {
    /// A Git-backed managed root (pre-existing behavior, unchanged).
    Git,
    /// A vcs-less canonical existing directory exactly proven by live
    /// workspace/pane cwd.
    Operational,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProjectRootValidation {
    Validated(RootKind),
    Unvalidated,
    Indeterminate,
}

pub(crate) fn validate_project_root(project: &projects::ProjectInfo) -> ProjectRootValidation {
    let home = home_dir();
    match project.vcs {
        Some("git") => {
            if project.managed {
                ProjectRootValidation::Validated(RootKind::Git)
            } else {
                ProjectRootValidation::Unvalidated
            }
        }
        None => operational_root_status(project, home.as_deref()),
        _ => ProjectRootValidation::Unvalidated,
    }
}

fn root_kind_of(project: &projects::ProjectInfo) -> Option<(PathBuf, RootKind)> {
    match validate_project_root(project) {
        ProjectRootValidation::Validated(kind) => Some((project.root.clone(), kind)),
        ProjectRootValidation::Unvalidated | ProjectRootValidation::Indeterminate => None,
    }
}

#[cfg(all(test, unix))]
fn operational_root_eligible(project: &projects::ProjectInfo, home: Option<&Path>) -> bool {
    matches!(
        operational_root_status(project, home),
        ProjectRootValidation::Validated(RootKind::Operational)
    )
}

/// An Operational root must be a vcs-less canonical existing directory that
/// the live workspace/pane cwds prove exactly.
///
/// Rejected: HOME itself or any ancestor of HOME, any unproven sibling, a
/// secret-like path, and a symlink escape (the canonical real path must still
/// be a directory that is not HOME or an ancestor of HOME).
fn operational_root_status(
    project: &projects::ProjectInfo,
    home: Option<&Path>,
) -> ProjectRootValidation {
    let mut cached_home_guard = None;
    operational_root_status_with_guard(project, home, &mut cached_home_guard).0
}

fn operational_root_status_with_guard(
    project: &projects::ProjectInfo,
    home: Option<&Path>,
    cached_home_guard: &mut Option<HomeGuard>,
) -> (ProjectRootValidation, Option<OperationalRootWitness>) {
    if project.vcs.is_some() || project.cwds.is_empty() {
        return (ProjectRootValidation::Unvalidated, None);
    }
    let Some(home) = home else {
        // Without a known HOME the ancestry guard cannot be evaluated, so a
        // vcs-less root fails closed instead of guessing.
        return (ProjectRootValidation::Unvalidated, None);
    };
    let guard = cached_home_guard.get_or_insert_with(|| HomeGuard::new(home));
    let root = &project.root;
    if !root.is_absolute()
        || guard.rejects_lexically(root)
        || denied_secret_path(root)
        || guard.ancestor_check == HomeGuardCheck::Rejected
    {
        return (ProjectRootValidation::Unvalidated, None);
    }
    // During an ancestor timeout only an inaccessible candidate can rely on
    // the broker. A known identity still needs the full ancestor comparison.
    let (candidate, first_real) = bounded_identity(root);
    // A later metadata timeout cannot erase an already resolved HOME alias.
    if first_real
        .as_deref()
        .is_some_and(|real| guard.rejects_lexically(real) || denied_secret_path(real))
    {
        return (ProjectRootValidation::Unvalidated, None);
    }
    let delegated = tcc_delegated_root(home, root)
        && (guard.ancestor_check == HomeGuardCheck::Allowed
            || matches!(
                candidate,
                BoundedIdentity::Unknown | BoundedIdentity::TimedOut
            ));
    match guard.identity_check(candidate) {
        HomeGuardCheck::Rejected => return (ProjectRootValidation::Unvalidated, None),
        HomeGuardCheck::Allowed => {}
        HomeGuardCheck::Indeterminate if !delegated => {
            return (
                if cfg!(target_os = "macos") {
                    ProjectRootValidation::Indeterminate
                } else {
                    ProjectRootValidation::Unvalidated
                },
                None,
            );
        }
        HomeGuardCheck::Indeterminate => {}
    }
    // "canonical existing directory": the live cwd must resolve to a real
    // directory, and that real directory must itself survive the HOME-ancestry
    // and secret-path guards, so a symlinked cwd cannot escape them.
    let root_real = match resolve_bounded(root) {
        ResolvedPath::Verified(real) => {
            if !real.is_dir() || guard.rejects_lexically(&real) || denied_secret_path(&real) {
                return (ProjectRootValidation::Unvalidated, None);
            }
            match guard.identity_check(bounded_identity(&real).0) {
                HomeGuardCheck::Allowed => Some(real),
                HomeGuardCheck::Rejected => return (ProjectRootValidation::Unvalidated, None),
                HomeGuardCheck::Indeterminate => {
                    return (
                        if cfg!(target_os = "macos") {
                            ProjectRootValidation::Indeterminate
                        } else {
                            ProjectRootValidation::Unvalidated
                        },
                        None,
                    );
                }
            }
        }
        // The rotating runtime is deliberately not the macOS TCC client, so
        // Documents/Desktop/Downloads existence, symlink resolution, and real
        // paths are verified by the stable broker (`herdr_fs_*`) or the
        // delegated utility pane (`herdr_exec`) instead — the same route the
        // pre-existing protected-root command preflight already uses. That
        // delegation proof is kept for every unresolvable state, so it survives
        // a timeout; every other unresolvable path is refused.
        _ if delegated => None,
        ResolvedPath::Denied if !cfg!(target_os = "macos") => {
            return (ProjectRootValidation::Unvalidated, None);
        }
        ResolvedPath::NotFound => return (ProjectRootValidation::Unvalidated, None),
        ResolvedPath::Denied | ResolvedPath::TimedOut => {
            return (ProjectRootValidation::Indeterminate, None);
        }
    };
    // Exactly proven by live cwd: every cwd attached to this project resolves
    // to this root's real directory (or, when the real path is delegated to
    // TCC, must be this exact cwd). A sibling outside the group therefore
    // cannot borrow this root's authority.
    let mut extra_cwds = Vec::new();
    for cwd in &project.cwds {
        match (&root_real, resolve_bounded(cwd)) {
            (Some(root_real), ResolvedPath::Verified(cwd_real)) if &cwd_real != root_real => {
                return (ProjectRootValidation::Unvalidated, None);
            }
            (Some(_), ResolvedPath::Verified(_)) => {
                if cwd != root {
                    extra_cwds.push(cwd.clone());
                }
            }
            // An unresolved cwd cannot borrow a verified root's authority just by
            // spelling the same path. A proven absence or denial keeps the
            // pre-existing exact-spelling comparison.
            (Some(_), ResolvedPath::TimedOut) => {
                return (ProjectRootValidation::Indeterminate, None);
            }
            _ if cwd != root => return (ProjectRootValidation::Unvalidated, None),
            _ => {}
        }
    }
    #[cfg(unix)]
    let expected_identity = root_real
        .as_deref()
        .and_then(|real| witness_metadata(real, Some(home)))
        .and_then(|meta| file_identity(&meta));
    let witness = OperationalRootWitness {
        root: root.clone(),
        expected_real: root_real,
        #[cfg(unix)]
        expected_identity,
        extra_cwds,
    };
    (
        ProjectRootValidation::Validated(RootKind::Operational),
        Some(witness),
    )
}

/// macOS Documents/Desktop/Downloads roots are executed/read through the TCC
/// broker or utility pane, which can verify what this runtime cannot.
fn tcc_delegated_root(home: &Path, candidate: &Path) -> bool {
    cfg!(target_os = "macos")
        && ["Documents", "Desktop", "Downloads"]
            .iter()
            .any(|name| candidate.starts_with(home.join(name)))
}

/// Stable filesystem identity of an existing path: `(device, inode)` on Unix.
///
/// This is deliberately not a string comparison. On macOS the Data-volume
/// firmlink makes `/Users/<u>` and `/System/Volumes/Data/Users/<u>` the same
/// directory while `realpath(3)`/`canonicalize` happily returns the spelling it
/// was given, so only device+inode identifies them as one object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

/// Stable identity evidence for a path.
///
/// `Unknown` is not "different": the identity layer answers through the bounded
/// slot, so a pending consent prompt or a denial means an alias of HOME cannot
/// be ruled out and the guard rejects instead of guessing.
// Non-Unix targets have no device+inode pair and only ever answer `Absent`.
#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundedIdentity {
    Verified(FileIdentity),
    /// The path is proven not to exist, so it is no alias of HOME.
    Absent,
    /// The bounded resolver exhausted its budget.
    TimedOut,
    /// Resolution or stat failed without proving absence.
    Unknown,
}

/// Guard-level tests compare identities directly; a path that cannot be
/// proven to exist has no identity to compare.
#[cfg(all(test, unix))]
fn path_identity(path: &Path) -> Option<FileIdentity> {
    match bounded_identity(path).0 {
        BoundedIdentity::Verified(identity) => Some(identity),
        BoundedIdentity::Absent | BoundedIdentity::Unknown | BoundedIdentity::TimedOut => None,
    }
}

/// Identity of `path`, following symlinks, resolved without parking the caller.
#[cfg(unix)]
fn identity_from_resolved(
    resolved: ResolvedPath,
    home: Option<&Path>,
) -> (BoundedIdentity, Option<PathBuf>) {
    match resolved {
        ResolvedPath::Verified(real) => {
            #[cfg(target_os = "macos")]
            let Some(metadata) = crate::macos_permissions::bounded_resolved_metadata(&real, home)
            else {
                return (BoundedIdentity::TimedOut, Some(real));
            };
            #[cfg(not(target_os = "macos"))]
            let metadata = {
                let _ = home;
                std::fs::metadata(&real)
            };
            let identity = metadata
                .ok()
                .and_then(|metadata| file_identity(&metadata))
                .map_or(BoundedIdentity::Unknown, BoundedIdentity::Verified);
            (identity, Some(real))
        }
        ResolvedPath::NotFound => (BoundedIdentity::Absent, None),
        ResolvedPath::Denied => (BoundedIdentity::Unknown, None),
        ResolvedPath::TimedOut => (BoundedIdentity::TimedOut, None),
    }
}

#[cfg(unix)]
fn bounded_identity(path: &Path) -> (BoundedIdentity, Option<PathBuf>) {
    identity_from_resolved(resolve_bounded(path), home_dir().as_deref())
}

#[cfg(unix)]
fn bounded_home_ancestor_identity(path: &Path, home: &Path) -> (BoundedIdentity, Option<PathBuf>) {
    identity_from_resolved(resolve_home_ancestor_bounded(path, home), Some(home))
}

#[cfg(not(unix))]
fn bounded_identity(_path: &Path) -> (BoundedIdentity, Option<PathBuf>) {
    // No portable device+inode pair here; the lexical and canonical-path layers
    // decide exactly as before.
    (BoundedIdentity::Absent, None)
}

#[cfg(not(unix))]
fn bounded_home_ancestor_identity(path: &Path, home: &Path) -> (BoundedIdentity, Option<PathBuf>) {
    let _ = (path, home);
    (BoundedIdentity::Absent, None)
}

#[cfg(unix)]
fn file_identity(metadata: &std::fs::Metadata) -> Option<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    Some(FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

/// Rejects HOME itself, any ancestor of HOME, and any alternate spelling of
/// either, before a vcs-less cwd may become an operational root.
///
/// Three independent layers, because each one alone is bypassable:
///
/// 1. lexical ancestry against both the given and firmlink-normalized spelling
///    (`/System/Volumes/Data/Users` is an ancestor of HOME even though no
///    lexical prefix check on `$HOME` sees it);
/// 2. stable identity (`device`+`inode`) against HOME and each of its
///    ancestors, which catches symlinked and firmlink aliases regardless of
///    spelling, and keeps working when `canonicalize` cannot run;
/// 3. the caller additionally re-runs this guard on the canonical real path.
struct HomeGuard {
    spellings: Vec<PathBuf>,
    identities: std::collections::BTreeSet<FileIdentity>,
    /// A denial takes precedence over a timeout in either ancestor chain.
    ancestor_check: HomeGuardCheck,
}

impl HomeGuard {
    fn new(home: &Path) -> Self {
        let mut spellings = vec![home.to_path_buf()];
        #[cfg(windows)]
        if let Ok(canonical) = std::fs::canonicalize(home) {
            spellings.push(canonical);
        }
        if let Some(primary) = firmlink_primary_spelling(home) {
            spellings.push(primary);
        }
        let mut identities = std::collections::BTreeSet::new();
        let mut ancestor_check = HomeGuardCheck::Allowed;
        let mut record_ancestor = |identity| match identity {
            BoundedIdentity::Verified(identity) => {
                identities.insert(identity);
            }
            BoundedIdentity::Unknown => ancestor_check = HomeGuardCheck::Rejected,
            BoundedIdentity::TimedOut if ancestor_check == HomeGuardCheck::Allowed => {
                ancestor_check = HomeGuardCheck::Indeterminate;
            }
            BoundedIdentity::Absent | BoundedIdentity::TimedOut => {}
        };
        let mut resolved_home = None;
        for ancestor in home.ancestors() {
            let (identity, real) = bounded_home_ancestor_identity(ancestor, home);
            if ancestor == home
                && let Some(real) = real
                && real != home
            {
                resolved_home = Some(real);
            }
            record_ancestor(identity);
        }
        if let Some(real_home) = resolved_home {
            spellings.push(real_home.clone());
            if let Some(primary) = firmlink_primary_spelling(&real_home) {
                spellings.push(primary);
            }
            for ancestor in real_home.ancestors().skip(1) {
                if home.ancestors().any(|seen| seen == ancestor) {
                    continue;
                }
                record_ancestor(bounded_home_ancestor_identity(ancestor, &real_home).0);
            }
        }
        Self {
            spellings,
            identities,
            ancestor_check,
        }
    }

    #[cfg(test)]
    fn rejects(&self, candidate: &Path) -> bool {
        // Fail closed: an unknowable identity may be an alias of HOME.
        self.rejects_lexically(candidate)
            || !matches!(
                self.identity_check(bounded_identity(candidate).0),
                HomeGuardCheck::Allowed
            )
    }

    /// Layer 1: HOME itself, its ancestors, and firmlink spellings.
    fn rejects_lexically(&self, candidate: &Path) -> bool {
        let mut candidates = vec![candidate.to_path_buf()];
        if let Some(primary) = firmlink_primary_spelling(candidate) {
            candidates.push(primary);
        }
        candidates.iter().any(|candidate| {
            self.spellings
                .iter()
                .any(|home| home == candidate || home.starts_with(candidate))
        })
    }

    /// Layer 2: stable identity. `Indeterminate` means the identity is
    /// unknowable, which is not the same answer as "a different directory".
    fn identity_check(&self, candidate: BoundedIdentity) -> HomeGuardCheck {
        match candidate {
            BoundedIdentity::Verified(identity) if self.identities.contains(&identity) => {
                HomeGuardCheck::Rejected
            }
            BoundedIdentity::Verified(_) => self.ancestor_check,
            BoundedIdentity::Unknown | BoundedIdentity::TimedOut => HomeGuardCheck::Indeterminate,
            BoundedIdentity::Absent => HomeGuardCheck::Allowed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HomeGuardCheck {
    Allowed,
    Rejected,
    Indeterminate,
}

/// macOS firmlink alias for the Data volume. `/System/Volumes/Data/<rest>` is
/// the same object as `/<rest>` for firmlinked subtrees such as `/Users`.
const FIRMLINK_DATA_PREFIX: &str = "/System/Volumes/Data";

/// Map an alternate Data-volume spelling onto its primary spelling so the
/// lexical ancestor checks see through the firmlink. Returns `None` when the
/// path does not use that prefix.
fn firmlink_primary_spelling(candidate: &Path) -> Option<PathBuf> {
    let rest = candidate.strip_prefix(FIRMLINK_DATA_PREFIX).ok()?;
    Some(Path::new("/").join(rest))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Validate an existing path against managed Git roots only.
///
/// Git-oriented consumers (for example `herdr_git`) keep this pre-existing
/// Git-only boundary so Git semantics do not change.
pub fn validate_existing(snapshot: &Value, input: &str) -> Result<ManagedPath, Value> {
    validate_existing_scoped(
        snapshot,
        input,
        &git_root_kinds(&managed_roots(snapshot)),
        default_worktrees_root().as_deref(),
    )
}

/// Managed Git roots paired with their kind, for the shared scoped entry.
fn git_root_kinds(roots: &[PathBuf]) -> Vec<(PathBuf, Option<RootKind>)> {
    roots
        .iter()
        .map(|root| (root.clone(), Some(RootKind::Git)))
        .collect()
}

/// Validate an existing path against managed Git roots from an already-derived
/// routing topology.
pub fn validate_existing_with_topology(
    topology: &ProjectTopology,
    input: &str,
) -> Result<ManagedPath, Value> {
    validate_existing_with_roots(&managed_roots_from(topology), input)
}

/// Shared entry point behind both the Git-only and the validated fs surface.
///
/// The target-scoped Herdr worktree special case (`~/.herdr/worktrees/<repo>
/// /<branch>` without a declared managed root) is part of both, so linked
/// worktree fs reads keep the pre-existing behavior.
fn validate_existing_scoped(
    snapshot: &Value,
    input: &str,
    roots: &[(PathBuf, Option<RootKind>)],
    worktrees_root: Option<&Path>,
) -> Result<ManagedPath, Value> {
    if let Ok(resolved) = resolve_input(input)
        && let Some(worktrees_root) = worktrees_root
    {
        match target_scoped_worktree_root_under(snapshot, &resolved, worktrees_root) {
            TargetScopedWorktree::Verified(root) => {
                return validate_existing_with_kinds(&[(root, Some(RootKind::Git))], input);
            }
            // Reading the target as an ordinary path instead would let an
            // undecided `.git` probe turn "unknown" into "not a worktree".
            TargetScopedWorktree::Unknown => return Err(resolution_uncertain(&resolved)),
            TargetScopedWorktree::NotAWorktree => {}
        }
    }
    validate_existing_with_kinds(roots, input)
}

/// Fail-closed refusal for a target whose worktree status could not be decided.
fn resolution_uncertain(path: &Path) -> Value {
    json!({
        "ok": false,
        "reason": "path_resolution_uncertain",
        "path": path.to_string_lossy(),
        "message": "could not prove whether this path is a target-scoped Herdr worktree: the `.git` probe was denied or timed out (macOS consent prompt); retry once it is answered",
    })
}

fn default_worktrees_root() -> Option<PathBuf> {
    let home = home_dir()?;
    Some(home.join(".herdr/worktrees"))
}

/// Whether a target-scoped path is its own linked worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TargetScopedWorktree {
    /// The `.git` entry proving the root was found.
    Verified(PathBuf),
    /// The path is outside the worktrees root, or no `.git` entry exists.
    NotAWorktree,
    /// A `.git` probe was denied or timed out, so neither answer is proven.
    Unknown,
}

fn target_scoped_worktree_root_under(
    snapshot: &Value,
    resolved: &Path,
    worktrees_root: &Path,
) -> TargetScopedWorktree {
    if !resolved.is_absolute() || !resolved.starts_with(worktrees_root) {
        return TargetScopedWorktree::NotAWorktree;
    }

    let mut current = resolved.to_path_buf();
    let root = loop {
        if current == worktrees_root {
            return TargetScopedWorktree::NotAWorktree;
        }
        // Only a resolved *directory* can hold a `.git` entry; probing below a
        // file component would answer ENOTDIR, which is not an undecided probe.
        let directory = match resolve_bounded(&current) {
            ResolvedPath::Verified(real) if real.is_dir() => Some(real),
            ResolvedPath::Verified(_) | ResolvedPath::NotFound => None,
            ResolvedPath::Denied | ResolvedPath::TimedOut => {
                return TargetScopedWorktree::Unknown;
            }
        };
        if let Some(directory) = directory {
            match resolve_bounded(&directory.join(".git")) {
                ResolvedPath::Verified(_) => break current,
                ResolvedPath::NotFound => {}
                ResolvedPath::Denied | ResolvedPath::TimedOut => {
                    return TargetScopedWorktree::Unknown;
                }
            }
        }
        if !current.pop() || !current.starts_with(worktrees_root) {
            return TargetScopedWorktree::NotAWorktree;
        }
    };

    let live_cwd_declares_root = ["panes", "agents"].into_iter().any(|key| {
        snapshot
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| {
                item.get("cwd")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("foreground_cwd").and_then(Value::as_str))
            })
            .map(Path::new)
            .any(|cwd| cwd.starts_with(&root))
    });
    let live_workspace_declares_root = snapshot
        .get("workspaces")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|workspace| workspace.get("worktree").and_then(Value::as_object))
        .filter_map(|worktree| {
            worktree
                .get("checkout_path")
                .and_then(Value::as_str)
                .or_else(|| worktree.get("path").and_then(Value::as_str))
        })
        .map(Path::new)
        .any(|checkout| checkout == root);

    if live_cwd_declares_root || live_workspace_declares_root {
        TargetScopedWorktree::Verified(root)
    } else {
        TargetScopedWorktree::NotAWorktree
    }
}

/// Validate an existing path against the unified validated-root surface
/// (managed Git roots plus operational roots proven by the live topology).
pub fn validate_existing_validated(snapshot: &Value, input: &str) -> Result<ManagedPath, Value> {
    validate_existing_validated_with_worktrees_root(snapshot, input, default_worktrees_root())
}

fn validate_existing_validated_with_worktrees_root(
    snapshot: &Value,
    input: &str,
    worktrees_root: Option<PathBuf>,
) -> Result<ManagedPath, Value> {
    let cached = projects::derive_routing_cached_with_meta(snapshot);
    let roots = validated_roots_with_optional_kinds_cached(&cached);
    validate_existing_scoped(snapshot, input, &roots, worktrees_root.as_deref())
}

/// Validated roots paired with the kind their single verification pass proved.
fn validated_roots_with_optional_kinds(
    topology: &ProjectTopology,
) -> Vec<(PathBuf, Option<RootKind>)> {
    validated_roots_with_kinds(topology)
        .into_iter()
        .map(|(root, kind)| (root, Some(kind)))
        .collect()
}

/// See [`validate_existing_validated`]. Reuses one routing topology per
/// request so the root identity is resolved once.
pub fn validate_existing_validated_with_topology(
    topology: &ProjectTopology,
    input: &str,
) -> Result<ManagedPath, Value> {
    validate_existing_with_kinds(&validated_roots_with_optional_kinds(topology), input)
}

pub(crate) fn validate_existing_validated_with_cached(
    cached: &projects::CachedTopology,
    input: &str,
) -> Result<ManagedPath, Value> {
    let roots = validated_roots_with_optional_kinds_cached(cached);
    validate_existing_with_kinds(&roots, input)
}

/// Validate that `input` is exactly one root on the unified validated-root
/// surface, using only live topology metadata.
///
/// This is the protected-path (macOS Documents/Desktop/Downloads) preflight
/// form: existence is delegated to the Herdr utility pane, exactly as the
/// pre-existing Git-only variant does.
pub fn validate_exact_validated_root_with_topology(
    topology: &ProjectTopology,
    input: &str,
) -> Result<ManagedPath, Value> {
    validate_exact_root_with_roots(&validated_roots_from(topology), input)
}

pub(crate) fn validate_exact_validated_root_with_cached(
    cached: &projects::CachedTopology,
    input: &str,
) -> Result<ManagedPath, Value> {
    let roots = validated_roots_from_cached(cached);
    validate_exact_root_with_roots(&roots, input)
}

/// Validate that `input` is exactly one project root already declared by the
/// live topology without touching the filesystem.
///
/// This is intentionally narrower than ordinary fs validation. It exists for
/// command preflight where the tool contract already requires a project root
/// and the actual protected-folder execution is delegated to a Herdr pane.
/// Never use it to authorize arbitrary descendant reads/writes.
pub fn validate_exact_project_root_with_topology(
    topology: &ProjectTopology,
    input: &str,
) -> Result<ManagedPath, Value> {
    validate_exact_root_with_roots(&managed_roots_from(topology), input)
}

fn validate_exact_root_with_roots(roots: &[PathBuf], input: &str) -> Result<ManagedPath, Value> {
    let resolved = resolve_input(input)?;
    let Some(root) = roots.iter().find(|root| **root == resolved).cloned() else {
        return Err(json!({
            "ok": false,
            "reason": "root_not_project_root",
            "path": resolved.to_string_lossy(),
            "managed_roots": roots.iter().map(|root| root.to_string_lossy()).collect::<Vec<_>>(),
            "hint": "root must exactly match a managed project root from the live snapshot",
        }));
    };
    if denied_secret_path(&resolved) {
        return Err(json!({
            "ok": false,
            "reason": "secret_path_denied",
            "path": resolved.to_string_lossy(),
        }));
    }
    Ok(ManagedPath {
        root: root.clone(),
        resolved: root.clone(),
        real: root,
        // Metadata-only: this preflight never proves a root kind.
        root_kind: None,
    })
}

/// Validate an existing path against one project root that was already
/// validated as managed by the caller.
pub fn validate_existing_in_root(project_root: &Path, input: &str) -> Result<ManagedPath, Value> {
    validate_existing_with_roots(&[project_root.to_path_buf()], input)
}

fn validate_existing_with_roots(roots: &[PathBuf], input: &str) -> Result<ManagedPath, Value> {
    let roots = roots
        .iter()
        .map(|root| (root.clone(), None))
        .collect::<Vec<_>>();
    validate_existing_with_kinds(&roots, input)
}

fn validate_existing_with_kinds(
    roots: &[(PathBuf, Option<RootKind>)],
    input: &str,
) -> Result<ManagedPath, Value> {
    let resolved = resolve_input(input)?;
    let Some((root, root_kind)) = roots
        .iter()
        .find(|(root, _)| path_within(root, &resolved))
        .cloned()
    else {
        return Err(json!({
            "ok": false,
            "reason": "outside_managed_roots",
            "path": resolved.to_string_lossy(),
            "managed_roots": roots.iter().map(|(root, _)| root.to_string_lossy()).collect::<Vec<_>>(),
            "hint": outside_managed_roots_hint(),
        }));
    };
    if denied_secret_path(&resolved) {
        return Err(json!({
            "ok": false,
            "reason": "secret_path_denied",
            "path": resolved.to_string_lossy(),
        }));
    }
    let real = std::fs::canonicalize(&resolved).map_err(|error| {
        crate::macos_permissions::io_error_to_fs_value("not_found", &resolved, error)
    })?;
    let root_real = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    if !path_within(&root_real, &real) {
        return Err(json!({
            "ok": false,
            "reason": "symlink_escape",
            "path": resolved.to_string_lossy(),
            "real": real.to_string_lossy(),
        }));
    }
    if denied_secret_path(&real) {
        return Err(json!({
            "ok": false,
            "reason": "secret_path_denied",
            "path": resolved.to_string_lossy(),
            "real": real.to_string_lossy(),
        }));
    }
    Ok(ManagedPath {
        root,
        resolved,
        real,
        root_kind,
    })
}

/// Validate a writable target against the unified validated-root surface.
///
/// Callers must still fail closed for operational roots when their safety
/// depends on Git-dirty confirmation; see
/// [`reject_operational_root_mutation`] and the kind-carrying
/// [`reject_operational_root_mutation_verified`].
pub fn validate_target_validated_with_topology(
    topology: &ProjectTopology,
    input: &str,
) -> Result<ManagedPath, Value> {
    validate_target_with_kinds(&validated_roots_with_optional_kinds(topology), input)
}

/// Validate a writable target against one project root that was already
/// validated as managed by the caller.
pub fn validate_target_in_root(project_root: &Path, input: &str) -> Result<ManagedPath, Value> {
    validate_target_with_roots(&[project_root.to_path_buf()], input)
}

fn validate_target_with_roots(roots: &[PathBuf], input: &str) -> Result<ManagedPath, Value> {
    let roots = roots
        .iter()
        .map(|root| (root.clone(), None))
        .collect::<Vec<_>>();
    validate_target_with_kinds(&roots, input)
}

fn validate_target_with_kinds(
    roots: &[(PathBuf, Option<RootKind>)],
    input: &str,
) -> Result<ManagedPath, Value> {
    let resolved = resolve_input(input)?;
    let Some((root, root_kind)) = roots
        .iter()
        .find(|(root, _)| path_within(root, &resolved))
        .cloned()
    else {
        return Err(json!({
            "ok": false,
            "reason": "outside_managed_roots",
            "path": resolved.to_string_lossy(),
            "managed_roots": roots.iter().map(|(root, _)| root.to_string_lossy()).collect::<Vec<_>>(),
            "hint": outside_managed_roots_hint(),
        }));
    };
    if denied_secret_path(&resolved) {
        return Err(
            json!({"ok": false, "reason": "secret_path_denied", "path": resolved.to_string_lossy()}),
        );
    }
    let root_real = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    let real = if resolved.exists() {
        std::fs::canonicalize(&resolved).map_err(|error| {
            crate::macos_permissions::io_error_to_fs_value("target_unresolvable", &resolved, error)
        })?
    } else {
        let parent = resolved.parent().ok_or_else(|| {
            json!({
                "ok": false,
                "reason": "parent_not_found",
                "path": resolved.to_string_lossy(),
            })
        })?;
        let parent_real = std::fs::canonicalize(parent).map_err(|error| {
            crate::macos_permissions::io_error_to_fs_value("parent_not_found", &resolved, error)
        })?;
        if !parent_real.is_dir() {
            return Err(
                json!({"ok": false, "reason": "parent_not_directory", "path": resolved.to_string_lossy()}),
            );
        }
        let name = resolved.file_name().ok_or_else(|| {
            json!({
                "ok": false,
                "reason": "invalid_target",
                "path": resolved.to_string_lossy(),
            })
        })?;
        parent_real.join(name)
    };
    if !path_within(&root_real, &real) {
        return Err(json!({
            "ok": false,
            "reason": "symlink_escape",
            "path": resolved.to_string_lossy(),
            "real": real.to_string_lossy(),
        }));
    }
    if denied_secret_path(&real) {
        return Err(json!({
            "ok": false,
            "reason": "secret_path_denied",
            "path": resolved.to_string_lossy(),
            "real": real.to_string_lossy(),
        }));
    }
    Ok(ManagedPath {
        root,
        resolved,
        real,
        root_kind,
    })
}

/// Shared actionable hint for `outside_managed_roots` failures.
///
/// A path is rejected because it is neither inside a Git-backed project root
/// nor inside a vcs-less operational root proven by the live Herdr snapshot.
/// When the snapshot exposes no validated roots, the hint must tell the user
/// to open/create a Herdr workspace or pane whose cwd is exactly the intended
/// directory, keep it available, then retry. A coding agent is not required
/// for this step.
pub fn outside_managed_roots_hint() -> &'static str {
    "only paths inside project roots visible in the live snapshot are accessible: a Git-backed project root, or a non-Git operational root exactly proven by a live Herdr workspace/pane cwd; open or create a Herdr workspace/pane whose cwd is exactly the intended directory (or is inside the intended Git repository) and keep it available, then retry (no coding agent required)"
}

/// Directory names whose entire subtree is credential material. A match on any
/// single component denies the path, so nesting, `..` spelling, symlink
/// resolution and case variants are all covered by the callers that re-run this
/// on the canonical real path.
const DENIED_SECRET_DIRECTORIES: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".azure",
    ".password-store",
];

/// Credential directories that only exist below `~/.config`.
const DENIED_CONFIG_DIRECTORIES: &[&str] = &["gcloud", "gh"];

pub fn denied_secret_path(path: &Path) -> bool {
    let normalized = path.to_string_lossy().replace('\\', "/");
    let lower = normalized.to_ascii_lowercase();
    if lower.ends_with("/.git/config") {
        return true;
    }

    let segments = path
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(value) => {
                Some(value.to_string_lossy().to_ascii_lowercase())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    if segments
        .iter()
        .any(|segment| denied_secret_segment(segment))
    {
        return true;
    }
    segments
        .windows(2)
        .any(|pair| pair[0] == ".config" && DENIED_CONFIG_DIRECTORIES.contains(&pair[1].as_str()))
}

fn denied_secret_segment(segment: &str) -> bool {
    if segment == ".git" {
        return false;
    }
    DENIED_SECRET_DIRECTORIES.contains(&segment)
        || segment == ".env"
        || segment.starts_with(".env.")
        || segment.starts_with("id_rsa")
        || segment.starts_with("id_dsa")
        || segment.starts_with("id_ecdsa")
        || segment.starts_with("id_ed25519")
        || segment.contains("secret")
        || segment.contains("token")
        || segment.contains("credential")
        || segment.ends_with(".env")
        || segment.ends_with(".pem")
        || segment.ends_with(".key")
        || segment.ends_with(".p12")
        || segment.ends_with(".pfx")
}

/// Extended credential-path guard for HOME-wide text transfer and herdr-core
/// file operations. This intentionally does not alter the shared project guard.
pub(crate) fn denied_home_credential_path(path: &Path) -> bool {
    // File-shaped credentials the text transfer surface additionally refuses.
    // The credential *directory* set is shared with `denied_secret_path` so the
    // file tools and the text transfer surface cannot drift apart (#938).
    const EXTRA_FILE_SEGMENTS: &[&str] = &[
        ".netrc",
        ".npmrc",
        ".pypirc",
        ".git-credentials",
        ".htpasswd",
    ];
    denied_secret_path(path)
        || path.components().any(|component| {
            let segment = component.as_os_str().to_string_lossy().to_ascii_lowercase();
            EXTRA_FILE_SEGMENTS.contains(&segment.as_str())
        })
}

pub fn path_within(root: &Path, path: &Path) -> bool {
    path == root || path.starts_with(root)
}

fn resolve_input(input: &str) -> Result<PathBuf, Value> {
    let path = PathBuf::from(input);
    let resolved = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|error| {
                json!({
                    "ok": false,
                    "reason": "path_resolution_failed",
                    "path": input,
                    "message": error.to_string(),
                })
            })?
    };
    Ok(normalize_lexical(&resolved))
}

pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_REPO_ID: AtomicU64 = AtomicU64::new(0);

    fn repo() -> PathBuf {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = NEXT_REPO_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "herdr-mcp-security-{}-{timestamp}-{sequence}",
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
        root
    }

    fn snapshot(root: &Path) -> Value {
        json!({
            "panes": [{
                "pane_id": "w1:p1",
                "workspace_id": "w1",
                "cwd": root.to_string_lossy()
            }],
            "agents": []
        })
    }

    /// A vcs-less scratch parent plus the named child directories under it.
    fn plain_parent(name: &str, children: &[&str]) -> PathBuf {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = NEXT_REPO_ID.fetch_add(1, Ordering::Relaxed);
        let parent = std::env::temp_dir().join(format!(
            "herdr-mcp-operational-{name}-{}-{timestamp}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&parent).unwrap();
        for child in children {
            fs::create_dir_all(parent.join(child)).unwrap();
        }
        parent
    }

    #[test]
    fn exact_live_non_git_cwd_is_an_operational_root() {
        let parent = plain_parent("exact", &["project"]);
        let root = parent.join("project");
        let file = root.join("artifact.md");
        fs::write(&file, "lark-cli output\n").unwrap();
        let snap = snapshot(&root);

        let topology = projects::derive_routing(&snap);
        let project = topology.projects.get(&root).unwrap();
        assert_eq!(project.vcs, None);
        // Operational roots never claim managed-Git or fabricate Git state.
        assert!(!project.managed);
        assert!(!project.dirty);
        assert_eq!(project.changed_files, 0);
        assert!(!project.git_status_observed);
        assert_eq!(project.git_status_source, None);
        assert!(is_operational_root(&topology, &root));

        let validated = validate_existing_validated(&snap, file.to_str().unwrap()).unwrap();
        assert_eq!(validated.root, root);
        assert_eq!(validated.real, fs::canonicalize(&file).unwrap());
        assert_eq!(
            validated_roots_from(&topology),
            vec![root.clone()],
            "the proven live cwd is the operational root identity"
        );

        // Git semantics are unchanged: the Git-only surface still refuses it.
        assert_eq!(managed_roots(&snap), Vec::<PathBuf>::new());
        assert_eq!(
            validate_existing(&snap, file.to_str().unwrap()).unwrap_err()["reason"],
            "outside_managed_roots"
        );
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn unproven_siblings_and_parent_directories_are_rejected() {
        let parent = plain_parent("sibling", &["project", "other", "elsewhere"]);
        let root = parent.join("project");
        let sibling_file = parent.join("other/artifact.md");
        fs::write(&sibling_file, "not mine\n").unwrap();
        let snap = snapshot(&root);

        // A sibling directory is never covered by the proven root.
        assert_eq!(
            validate_existing_validated(&snap, sibling_file.to_str().unwrap()).unwrap_err()["reason"],
            "outside_managed_roots"
        );
        // Neither is the shared parent that only contains the proven root.
        assert_eq!(
            validate_existing_validated(&snap, parent.to_str().unwrap()).unwrap_err()["reason"],
            "outside_managed_roots"
        );
        // A declared workspace root without an exact live cwd is not proof.
        let declared = json!({
            "workspaces": [{
                "workspace_id": "w1",
                "worktree": {"checkout_path": root.to_string_lossy()}
            }],
            "panes": [{
                "pane_id": "w1:p1",
                "workspace_id": "w1",
                "cwd": parent.join("elsewhere").to_string_lossy()
            }],
            "agents": []
        });
        assert_eq!(
            validate_existing_validated(&declared, root.join("artifact.md").to_str().unwrap())
                .unwrap_err()["reason"],
            "outside_managed_roots"
        );
        fs::remove_dir_all(parent).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn tcc_delegated_documents_root_is_proven_by_metadata_and_still_fails_closed() {
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is set on this host"));
        // Never touch user data: the directory deliberately does not exist, so
        // this exercises exactly the runtime's TCC-delegated case (the
        // rotating runtime cannot resolve Documents paths by design).
        let root = home
            .join("Documents")
            .join("herdr-mcp-operational-root-not-present");
        let snap = snapshot(&root);
        let topology = projects::derive_routing(&snap);
        assert!(is_operational_root(&topology, &root));
        assert!(
            validate_exact_validated_root_with_topology(&topology, root.to_str().unwrap()).is_ok(),
            "the protected exec preflight is metadata-only"
        );

        // Reads still fail closed: existence/symlink verification belongs to
        // the TCC broker, never to an inferred directory.
        let refused = validate_existing_validated(&snap, root.to_str().unwrap()).unwrap_err();
        assert_ne!(refused["ok"], true, "{refused}");
        assert!(
            matches!(
                refused["reason"].as_str(),
                Some("not_found") | Some("macos_tcc_access_blocked")
            ),
            "{refused}"
        );

        // HOME itself under the same hierarchical prefix is still refused.
        assert_eq!(
            validate_existing_validated(&snapshot(&home), home.to_str().unwrap()).unwrap_err()["reason"],
            "outside_managed_roots"
        );
    }

    /// A `ProjectInfo` for a vcs-less cwd, for guard-level unit tests that need
    /// an injected HOME instead of the host's real one.
    #[cfg_attr(not(unix), allow(dead_code))]
    fn vcs_less_project(root: &Path) -> crate::projects::ProjectInfo {
        crate::projects::ProjectInfo {
            root: root.to_path_buf(),
            vcs: None,
            managed: false,
            dirty: false,
            changed_files: 0,
            git_status_observed: false,
            git_status_source: None,
            pane_ids: vec!["w1:p1".to_owned()],
            cwds: vec![root.to_path_buf()],
        }
    }

    #[test]
    fn fs_validated_path_keeps_the_herdr_worktree_special_case() {
        let worktrees_root = plain_parent("worktree-special", &[]);
        let root = worktrees_root.join("repo").join("feature");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join(".git"),
            "gitdir: /elsewhere/repo/.git/worktrees/feature\n",
        )
        .unwrap();
        let file = root.join("src/lib.rs");
        fs::write(&file, "fn main() {}\n").unwrap();

        // A linked worktree with no declared managed root is proven only by
        // the live cwd / checked-out workspace.
        let idle = json!({"panes": [], "agents": []});
        let live = json!({
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": root}],
            "agents": []
        });
        let declared = json!({
            "workspaces": [{"workspace_id": "w1", "worktree": {"checkout_path": root}}],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": "/tmp/elsewhere"}],
            "agents": []
        });
        let path = file.to_str().unwrap();

        for snapshot in [&idle, &live, &declared] {
            let expected = if snapshot == &idle {
                "outside_managed_roots"
            } else {
                ""
            };
            if expected.is_empty() {
                let validated = validate_existing_validated_with_worktrees_root(
                    snapshot,
                    path,
                    Some(worktrees_root.clone()),
                )
                .expect("live-proven worktree stays readable through the fs path");
                assert_eq!(validated.root, root);
                // The Git-only entry point keeps the same special case.
                let git_only =
                    validate_existing_scoped(snapshot, path, &[], Some(worktrees_root.as_path()))
                        .expect("git-only entry keeps the worktree special case");
                assert_eq!(git_only.root, root);
            } else {
                assert_eq!(
                    validate_existing_validated_with_worktrees_root(
                        snapshot,
                        path,
                        Some(worktrees_root.clone())
                    )
                    .unwrap_err()["reason"],
                    expected
                );
            }
        }
        // Without the worktree special case the declared-only root really is
        // unmanaged (no pane cwd inside it), so the positive assertion above is
        // not vacuous for that snapshot.
        let declared_topology = projects::derive_routing(&declared);
        assert!(!validated_roots_from(&declared_topology).contains(&root));
        assert!(!managed_roots_from(&declared_topology).contains(&root));
        fs::remove_dir_all(worktrees_root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn delegated_protected_root_uses_metadata_when_canonicalize_is_unavailable() {
        use std::os::unix::fs::PermissionsExt;

        let parent = plain_parent("delegated", &["elsewhere"]);
        let home = parent.join("home");
        let documents = home.join("Documents");
        let project = documents.join("feishu");
        let outside = parent.join("elsewhere/project");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(project.join("notes.md"), "artifact\n").unwrap();

        // Real canonicalization failure for a directory that exists: the
        // process cannot traverse the protected parent.
        fs::set_permissions(&documents, fs::Permissions::from_mode(0o000)).unwrap();
        fs::set_permissions(outside.parent().unwrap(), fs::Permissions::from_mode(0o000)).unwrap();
        let privileged_runner = std::fs::canonicalize(&project).is_ok();
        if !privileged_runner {
            assert!(std::fs::canonicalize(&project).is_err());
            assert!(std::fs::metadata(&project).is_err());
            assert!(
                operational_root_eligible(&vcs_less_project(&project), Some(&home)),
                "an exact protected operational cwd is proven from live metadata alone"
            );
            // The delegation is scoped to the protected folders: the identical
            // canonicalize failure outside them is still refused instead of
            // being treated as an allow.
            assert!(!operational_root_eligible(
                &vcs_less_project(&outside),
                Some(&home)
            ));
            // The guard layers still apply while canonicalization is down:
            // HOME itself is refused from metadata alone.
            assert!(!operational_root_eligible(
                &vcs_less_project(&home),
                Some(&home)
            ));
        }

        fs::set_permissions(&documents, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(outside.parent().unwrap(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            !privileged_runner,
            "a privileged runner cannot express permission-denied; skipping"
        );
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn firmlink_and_alternate_home_spellings_are_rejected() {
        // Pure lexical layer: deterministic on every platform. On macOS the
        // Data-volume firmlink makes these the same directory as `/Users/...`
        // while canonicalize does not collapse the spelling.
        for candidate in [
            "/Users/example",
            "/Users",
            "/",
            "/System/Volumes/Data/Users/example",
            "/System/Volumes/Data/Users",
            "/System/Volumes/Data",
        ] {
            let guard = HomeGuard::new(Path::new("/Users/example"));
            assert!(
                guard.rejects(Path::new(candidate)),
                "{candidate} must never be an operational root"
            );
        }
        // A descendant of HOME keeps working under either spelling.
        for candidate in [
            "/Users/example/Documents/feishu",
            "/System/Volumes/Data/Users/example/Documents/feishu",
        ] {
            let guard = HomeGuard::new(Path::new("/Users/example"));
            assert!(!guard.rejects(Path::new(candidate)), "{candidate}");
        }
        assert_eq!(
            firmlink_primary_spelling(Path::new("/System/Volumes/Data/Users")),
            Some(PathBuf::from("/Users"))
        );
        assert_eq!(firmlink_primary_spelling(Path::new("/Users")), None);
    }

    #[cfg(unix)]
    #[test]
    fn alternate_home_spelling_by_identity_is_rejected() {
        use std::os::unix::fs::symlink;
        let parent = plain_parent("identity", &["home", "other"]);
        let home = parent.join("home");
        let alias = parent.join("home-alias");
        symlink(&home, &alias).unwrap();

        // Same object, different spelling: only device+inode sees it.
        assert_eq!(path_identity(&home), path_identity(&alias));
        assert_ne!(path_identity(&home), path_identity(&parent));
        let guard = HomeGuard::new(&home);
        assert!(guard.rejects(&alias));
        // The lexical layer still catches the ancestor, and an unrelated
        // sibling stays available.
        assert!(guard.rejects(&parent));
        assert!(!guard.rejects(&parent.join("other")));

        // A guarded cwd never becomes an operational root, while a real
        // descendant and an unrelated sibling still do.
        assert!(!operational_root_eligible(
            &vcs_less_project(&alias),
            Some(&home)
        ));
        let child = home.join("child");
        fs::create_dir_all(&child).unwrap();
        assert!(operational_root_eligible(
            &vcs_less_project(&child),
            Some(&home)
        ));
        fs::remove_dir_all(parent).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn real_firmlink_home_ancestors_are_rejected() {
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is set on this host"));
        let Some(name) = home.file_name() else {
            return;
        };
        let firmlink_home = PathBuf::from("/System/Volumes/Data/Users").join(name);
        if path_identity(&firmlink_home).is_none() {
            // This host has no Data-volume spelling for HOME; the portable
            // identity and lexical regressions still cover the guard.
            return;
        }
        assert_eq!(
            path_identity(&home),
            path_identity(&firmlink_home),
            "the Data-volume spelling must be the same object as HOME"
        );
        let guard = HomeGuard::new(&home);
        for candidate in [
            firmlink_home.clone(),
            PathBuf::from("/System/Volumes/Data/Users"),
            PathBuf::from("/System/Volumes/Data"),
        ] {
            assert!(guard.rejects(&candidate), "{}", candidate.display());
        }
        // The same spelling never becomes an operational root through the
        // snapshot either.
        let snap = snapshot(&firmlink_home);
        assert_eq!(
            validate_existing_validated(&snap, firmlink_home.to_str().unwrap()).unwrap_err()["reason"],
            "outside_managed_roots"
        );
    }

    #[test]
    fn home_and_its_ancestors_are_never_operational_roots() {
        let home = PathBuf::from(
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .expect("HOME or USERPROFILE is set on this host"),
        );
        let mut candidates = vec![home.clone()];
        let mut ancestor = home.as_path();
        while let Some(parent) = ancestor.parent() {
            candidates.push(parent.to_path_buf());
            ancestor = parent;
        }
        for candidate in candidates {
            let snap = snapshot(&candidate);
            assert_eq!(
                validate_existing_validated(&snap, candidate.to_str().unwrap()).unwrap_err()["reason"],
                "outside_managed_roots",
                "{} must never be an operational root",
                candidate.display()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_to_home_is_not_an_operational_root() {
        use std::os::unix::fs::symlink;
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is set on this host"));
        let parent = plain_parent("symlink-home", &[]);
        let link = parent.join("innocent");
        symlink(&home, &link).unwrap();
        let snap = snapshot(&link);
        assert_eq!(
            validate_existing_validated(&snap, link.to_str().unwrap()).unwrap_err()["reason"],
            "outside_managed_roots"
        );
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn secret_like_roots_and_targets_are_rejected() {
        let parent = plain_parent("denied", &["work", "api-secrets", "credentials-store"]);
        for child in ["api-secrets", "credentials-store"] {
            let root = parent.join(child);
            let snap = snapshot(&root);
            assert_eq!(
                validate_existing_validated(&snap, root.to_str().unwrap()).unwrap_err()["reason"],
                "outside_managed_roots",
                "{child} must not become an operational root"
            );
        }

        let root = parent.join("work");
        let env_file = root.join(".env");
        fs::write(&env_file, "TOKEN=1\n").unwrap();
        let snap = snapshot(&root);
        assert_eq!(
            validate_existing_validated(&snap, env_file.to_str().unwrap()).unwrap_err()["reason"],
            "secret_path_denied"
        );
        assert!(validate_existing_validated(&snap, root.to_str().unwrap()).is_ok());
        fs::remove_dir_all(parent).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_inside_an_operational_root_is_rejected() {
        use std::os::unix::fs::symlink;
        let parent = plain_parent("escape", &["project"]);
        let root = parent.join("project");
        let outside = parent.join("outside.txt");
        fs::write(&outside, "outside\n").unwrap();
        let link = root.join("escape.txt");
        symlink(&outside, &link).unwrap();
        let snap = snapshot(&root);
        assert_eq!(
            validate_existing_validated(&snap, link.to_str().unwrap()).unwrap_err()["reason"],
            "symlink_escape"
        );
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn git_root_behavior_is_unchanged_by_the_operational_surface() {
        let root = repo();
        let file = root.join("src.txt");
        fs::write(&file, "hello").unwrap();
        let snap = snapshot(&root);
        let topology = projects::derive_routing(&snap);

        assert!(managed_roots_from(&topology).contains(&root));
        assert!(!is_operational_root(&topology, &root));
        assert!(reject_operational_root_mutation(&topology, &root).is_none());
        let git_only = validate_existing(&snap, file.to_str().unwrap()).unwrap();
        let validated = validate_existing_validated(&snap, file.to_str().unwrap()).unwrap();
        assert_eq!(git_only.root, validated.root);
        assert_eq!(git_only.real, validated.real);
        assert_eq!(
            validate_exact_project_root_with_topology(&topology, root.to_str().unwrap())
                .unwrap()
                .root,
            root
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn operational_roots_fail_closed_for_git_dirty_confirmation() {
        let parent = plain_parent("mutation", &["project"]);
        let root = parent.join("project");
        let snap = snapshot(&root);
        let topology = projects::derive_routing(&snap);
        let denied = reject_operational_root_mutation(&topology, &root)
            .expect("operational roots must fail closed for Git-dirty gates");
        assert_eq!(denied["ok"], false);
        assert_eq!(denied["reason"], "operational_root_mutation_unsupported");
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn managed_roots_from_matches_snapshot_derive() {
        let root = repo();
        let snap = snapshot(&root);
        let topology = projects::derive_routing(&snap);
        assert_eq!(managed_roots(&snap), managed_roots_from(&topology));
        let file = root.join("src.txt");
        fs::write(&file, "hello").unwrap();
        let via_topology =
            validate_existing_validated_with_topology(&topology, file.to_str().unwrap()).unwrap();
        let via_snapshot = validate_existing(&snap, file.to_str().unwrap()).unwrap();
        assert_eq!(via_topology.root, via_snapshot.root);
        assert_eq!(via_topology.real, via_snapshot.real);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn exact_project_root_validation_is_metadata_only() {
        #[cfg(unix)]
        let root = PathBuf::from("/Users/example/Documents/not-present-on-test-host");
        #[cfg(windows)]
        let root = PathBuf::from(r"C:\Users\example\Documents\not-present-on-test-host");
        let mut project_map = std::collections::BTreeMap::new();
        project_map.insert(
            root.clone(),
            crate::projects::ProjectInfo {
                root: root.clone(),
                vcs: Some("git"),
                managed: true,
                dirty: false,
                changed_files: 0,
                git_status_observed: false,
                git_status_source: None,
                pane_ids: vec!["w1:p1".to_owned()],
                cwds: vec![root.clone()],
            },
        );
        let topology = ProjectTopology {
            projects: project_map,
            pane_to_workspace: [("w1:p1".to_owned(), "w1".to_owned())]
                .into_iter()
                .collect(),
        };

        let managed = validate_exact_project_root_with_topology(
            &topology,
            root.to_str().expect("utf8 test path"),
        )
        .expect("declared root should not need to exist on disk");
        assert_eq!(managed.root, root);
        assert_eq!(managed.real, managed.root);

        let nested = managed.root.join("nested");
        let error = validate_exact_project_root_with_topology(
            &topology,
            nested.to_str().expect("utf8 test path"),
        )
        .expect_err("descendant is not an exact command project root");
        assert_eq!(error["reason"], "root_not_project_root");
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn accepts_existing_file_inside_managed_git_root() {
        let root = repo();
        let file = root.join("src.txt");
        fs::write(&file, "hello").unwrap();
        let validated = validate_existing(&snapshot(&root), file.to_str().unwrap()).unwrap();
        assert_eq!(validated.root, root);
        assert_eq!(validated.real, fs::canonicalize(&file).unwrap());
        fs::remove_dir_all(validated.root).unwrap();
    }

    #[test]
    fn target_scoped_worktree_root_requires_live_snapshot_ownership() {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let worktrees_root = std::env::temp_dir().join(format!(
            "herdr-mcp-worktree-scope-{}-{timestamp}",
            std::process::id()
        ));
        let root = worktrees_root.join("rc");
        let file = root.join("src/lib.rs");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            root.join(".git"),
            "gitdir: /protected/repo/.git/worktrees/rc\n",
        )
        .unwrap();
        fs::write(&file, "hello\n").unwrap();

        let live = json!({
            "panes": [
                {"pane_id": "w1:p1", "workspace_id": "w1", "cwd": root},
                {"pane_id": "w2:p1", "workspace_id": "w2", "cwd": "/Users/example/Documents/unrelated"}
            ],
            "agents": []
        });
        assert_eq!(
            target_scoped_worktree_root_under(&live, &file, &worktrees_root),
            TargetScopedWorktree::Verified(root.clone())
        );

        let declared = json!({
            "workspaces": [{"workspace_id": "w1", "worktree": {"checkout_path": root}}],
            "panes": [{"pane_id": "w2:p1", "workspace_id": "w2", "cwd": "/tmp/unrelated"}],
            "agents": []
        });
        assert_eq!(
            target_scoped_worktree_root_under(&declared, &file, &worktrees_root),
            TargetScopedWorktree::Verified(root.clone())
        );

        let unrelated = json!({
            "panes": [{"pane_id": "w2:p1", "workspace_id": "w2", "cwd": "/tmp/unrelated"}],
            "agents": []
        });
        assert_eq!(
            target_scoped_worktree_root_under(&unrelated, &file, &worktrees_root),
            TargetScopedWorktree::NotAWorktree
        );
        fs::remove_dir_all(worktrees_root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn accepts_new_target_only_when_parent_is_managed_and_real() {
        let root = repo();
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        let target = src.join("new.rs");
        let topology = projects::derive_routing(&snapshot(&root));
        let validated =
            validate_target_validated_with_topology(&topology, target.to_str().unwrap()).unwrap();
        assert_eq!(validated.root, root);
        assert_eq!(
            validated.real,
            fs::canonicalize(&src).unwrap().join("new.rs")
        );

        let missing_parent = root.join("missing/new.rs");
        let error =
            validate_target_validated_with_topology(&topology, missing_parent.to_str().unwrap())
                .unwrap_err();
        assert_eq!(error["reason"], "parent_not_found");
        fs::remove_dir_all(validated.root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn rejects_secret_paths_and_outside_roots() {
        let root = repo();
        let secret = root.join(".env.production");
        fs::write(&secret, "secret").unwrap();
        let result = validate_existing(&snapshot(&root), secret.to_str().unwrap()).unwrap_err();
        assert_eq!(result["reason"], "secret_path_denied");

        let outside = std::env::temp_dir().join("herdr-mcp-outside.txt");
        fs::write(&outside, "outside").unwrap();
        let result = validate_existing(&snapshot(&root), outside.to_str().unwrap()).unwrap_err();
        assert_eq!(result["reason"], "outside_managed_roots");
        let _ = fs::remove_file(outside);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape() {
        use std::os::unix::fs::symlink;
        let root = repo();
        let outside =
            std::env::temp_dir().join(format!("herdr-mcp-outside-{}.txt", std::process::id()));
        fs::write(&outside, "outside").unwrap();
        let link = root.join("escape.txt");
        symlink(&outside, &link).unwrap();
        let result = validate_existing(&snapshot(&root), link.to_str().unwrap()).unwrap_err();
        assert_eq!(result["reason"], "symlink_escape");
        let _ = fs::remove_file(outside);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn secret_matcher_covers_current_denied_classes() {
        for path in [
            "/repo/.env",
            "/repo/.env.local",
            "/repo/key.pem",
            "/repo/private.key",
            "/repo/id_ed25519",
            "/repo/api-token.txt",
            "/repo/client_credentials.json",
            "/repo/.git/config",
        ] {
            assert!(denied_secret_path(Path::new(path)), "{path}");
        }
        assert!(!denied_secret_path(Path::new("/repo/src/config.ts")));
    }

    #[test]
    fn credential_directories_are_denied_for_every_caller_spelling() {
        // Credential *directories*: every descendant is off limits for the file
        // tools and the text transfer surface alike, whether it appears in HOME,
        // nested inside an allowed root, or after `..` spelling. Case variants
        // are denied lexically before any filesystem lookup, so the check is
        // deterministic on case-insensitive and case-sensitive hosts.
        for path in [
            "/Users/example/.ssh",
            "/Users/example/.ssh/config",
            "/Users/example/.ssh/known_hosts",
            "/Users/example/.aws/config",
            "/Users/example/.aws/credentials",
            "/Users/example/.gnupg/trustdb.gpg",
            "/Users/example/.kube/config",
            "/Users/example/.docker/config.json",
            "/Users/example/.azure/msal_token_cache.json",
            "/Users/example/.password-store/work/mail.gpg",
            "/Users/example/.config/gcloud/application_default_credentials.json",
            "/Users/example/.config/gh/hosts.yml",
            "/home/example/project/.ssh/config",
            "/Users/example/project/data/../.aws/config",
            "/Users/EXAMPLE/.SSH/config",
            "/Users/example/.Config/GH/hosts.yml",
        ] {
            assert!(denied_secret_path(Path::new(path)), "{path}");
            assert!(denied_home_credential_path(Path::new(path)), "{path}");
        }
        for path in [
            "/Users/example/project/src/config.ts",
            "/Users/example/.ssh_config_notes.md",
            "/Users/example/work/.awsome-report.md",
            "/Users/example/.config/herdr-mcp/config.json",
            "/Users/example/.config/herdr/config.json",
        ] {
            assert!(!denied_secret_path(Path::new(path)), "{path}");
            assert!(!denied_home_credential_path(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn empty_managed_roots_hint_is_actionable_without_a_coding_agent() {
        // When the live snapshot exposes no managed Git roots, the
        // hint must explicitly direct the user to open/create a Herdr workspace
        // or pane inside the intended Git repository, keep it available, then
        // retry — and must not imply a coding agent is required.
        let hint = outside_managed_roots_hint().to_ascii_lowercase();
        assert!(hint.contains("herdr workspace"), "{hint}");
        assert!(hint.contains("pane"), "{hint}");
        assert!(hint.contains("cwd"));
        assert!(hint.contains("git repository"));
        assert!(hint.contains("keep it available"));
        assert!(hint.contains("retry"));
        assert!(hint.contains("coding agent"));
        assert!(hint.contains("no coding agent required"));
    }

    #[cfg(unix)]
    #[test]
    fn outside_existing_file_carries_the_actionable_hint() {
        let root = repo();
        let outside =
            std::env::temp_dir().join(format!("herdr-mcp-hint-{}.txt", std::process::id()));
        fs::write(&outside, "outside").unwrap();
        let result = validate_existing(&snapshot(&root), outside.to_str().unwrap()).unwrap_err();
        assert_eq!(result["reason"], "outside_managed_roots");
        let hint = result["hint"].as_str().unwrap();
        assert!(hint.contains("Herdr workspace/pane"));
        assert!(hint.contains("keep it available"));
        let _ = fs::remove_file(outside);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn outside_root_symlink_pointing_into_tui_root_is_rejected() {
        use std::os::unix::fs::symlink;

        let root = repo();
        let inside = root.join("inside.txt");
        fs::write(&inside, "secret-inside\n").unwrap();

        let outside = plain_parent("outside-symlink", &[]);
        let link_file = outside.join("link-to-inside.txt");
        let link_dir = outside.join("link-to-root");
        symlink(&inside, &link_file).unwrap();
        symlink(&root, &link_dir).unwrap();

        let snap = snapshot(&root);
        let topology = projects::derive_routing(&snap);

        let err_existing = validate_existing(&snap, link_file.to_str().unwrap()).unwrap_err();
        assert_eq!(err_existing["reason"], "outside_managed_roots");

        let err_validated =
            validate_existing_validated_with_topology(&topology, link_file.to_str().unwrap())
                .unwrap_err();
        assert_eq!(err_validated["reason"], "outside_managed_roots");

        let err_target = validate_target_validated_with_topology(
            &topology,
            link_dir.join("new.txt").to_str().unwrap(),
        )
        .unwrap_err();
        assert_eq!(err_target["reason"], "outside_managed_roots");

        fs::remove_dir_all(outside).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    /// A resolution fault is thread-local test state; every test clears it
    /// before and after so a failing assertion cannot leak into the next one.
    fn with_resolution_faults(assertions: impl FnOnce()) {
        clear_resolution_faults();
        assertions();
        clear_resolution_faults();
    }

    #[cfg(unix)]
    #[test]
    fn user_home_identity_timeout_refuses_an_operational_root() {
        // Given a vcs-less project proven exactly by its live cwd, under an
        // injected HOME, with every guard layer currently resolving.
        let parent = plain_parent("identity", &["home", "project"]);
        let home = parent.join("home");
        let root = parent.join("project");
        let project = vcs_less_project(&root);
        assert!(
            operational_root_eligible(&project, Some(&home)),
            "the root is eligible while identity resolution works"
        );

        with_resolution_faults(|| {
            // When the candidate's identity cannot be resolved, then the root
            // is refused instead of being treated as a different directory.
            inject_resolution_fault(&root, 0, ResolvedPath::TimedOut);
            assert!(
                !operational_root_eligible(&project, Some(&home)),
                "an undecided candidate identity must not widen a root"
            );
        });

        with_resolution_faults(|| {
            // A timeout still refuses the root. Only macOS distinguishes it
            // from a proven rejection to prevent fallback to a parent scope.
            inject_resolution_fault(&home, 0, ResolvedPath::TimedOut);
            assert!(
                !operational_root_eligible(&project, Some(&home)),
                "an incomplete HOME identity set must fail closed"
            );
            assert_eq!(
                operational_root_status(&project, Some(&home)),
                if cfg!(target_os = "macos") {
                    ProjectRootValidation::Indeterminate
                } else {
                    ProjectRootValidation::Unvalidated
                }
            );
            inject_resolution_fault(&parent, 0, ResolvedPath::Denied);
            assert_eq!(
                operational_root_status(&project, Some(&home)),
                ProjectRootValidation::Unvalidated
            );
        });
        fs::remove_dir_all(parent).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn user_home_ancestor_timeout_preserves_only_inaccessible_root_delegation() {
        // Given a known HOME alias and a real project under Documents.
        let parent = plain_parent("ancestor-timeout", &["home/Documents/project"]);
        let home = parent.join("home");
        let alias = parent.join("alias");
        let project = vcs_less_project(&home.join("Documents/project"));
        std::os::unix::fs::symlink(&home, &alias).unwrap();
        with_resolution_faults(|| {
            // When an ancestor times out, the verified project remains indeterminate.
            inject_resolution_fault(&parent, 0, ResolvedPath::TimedOut);
            // Then neither a known alias nor a missing root can be delegated.
            for root in [alias, home.join("Documents/missing")] {
                assert_eq!(
                    operational_root_status(&vcs_less_project(&root), Some(&home)),
                    ProjectRootValidation::Unvalidated
                );
            }
            assert_eq!(
                operational_root_status(&project, Some(&home)),
                ProjectRootValidation::Indeterminate
            );
            // The first realpath proved a HOME alias before the metadata budget expired.
            let protected_alias = home.join("Documents/alias");
            inject_resolution_fault(&protected_alias, 0, ResolvedPath::Verified(home.clone()));
            crate::macos_permissions::with_probe_deadline(std::time::Instant::now(), || {
                assert_eq!(
                    operational_root_status(&vcs_less_project(&protected_alias), Some(&home)),
                    ProjectRootValidation::Unvalidated
                );
            });
            assert_eq!(resolution_count(&protected_alias), 1);
            // When only the broker can resolve the project, then delegation survives
            // a timeout but never a definite ancestor denial.
            inject_resolution_fault(&project.root, 0, ResolvedPath::Denied);
            assert!(operational_root_eligible(&project, Some(&home)));
            inject_resolution_fault(&parent, 0, ResolvedPath::Denied);
            assert_eq!(
                operational_root_status(&project, Some(&home)),
                ProjectRootValidation::Unvalidated
            );
        });
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn user_worktree_git_probe_timeout_refuses_instead_of_parent_root() {
        // Given a checked-out linked worktree under the target-scoped root with
        // a live pane cwd proving it.
        let worktrees_root = plain_parent("worktree-timeout", &[]);
        let root = worktrees_root.join("repo").join("feature");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join(".git"),
            "gitdir: /elsewhere/repo/.git/worktrees/feature\n",
        )
        .unwrap();
        let file = root.join("src/lib.rs");
        fs::write(&file, "fn main() {}\n").unwrap();
        let live = json!({
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": root}],
            "agents": []
        });
        let path = file.to_str().unwrap();
        assert_eq!(
            validate_existing_validated_with_worktrees_root(
                &live,
                path,
                Some(worktrees_root.clone())
            )
            .expect("the worktree special case resolves while probes answer")
            .root,
            root
        );

        with_resolution_faults(|| {
            // When the `.git` probe is denied or times out, then "worktree
            // unknown" is not read as "not a worktree": the request is refused
            // instead of falling back to ordinary root validation.
            // Inject on both spellings: Windows probes the canonical
            // (`\\?\`, long-name) form of the worktree directory.
            inject_resolution_fault(&root.join(".git"), 0, ResolvedPath::TimedOut);
            inject_resolution_fault(
                &fs::canonicalize(&root).unwrap().join(".git"),
                0,
                ResolvedPath::TimedOut,
            );
            let refused = validate_existing_validated_with_worktrees_root(
                &live,
                path,
                Some(worktrees_root.clone()),
            )
            .expect_err("an undecided worktree probe must fail closed");
            assert_eq!(refused["reason"], "path_resolution_uncertain");
        });
        fs::remove_dir_all(worktrees_root).unwrap();
    }

    #[test]
    fn user_operational_root_write_reuses_the_verified_kind() {
        // Given an operational root proven by its exact live cwd.
        let parent = plain_parent("write-kind", &["project"]);
        let root = parent.join("project");
        let snap = snapshot(&root);
        let topology = projects::derive_routing(&snap);
        let target = root.join("artifact.md");
        let path = target.to_str().unwrap();

        // When the target is validated, then the write path refuses with the
        // operational-root reason without probing the root a second time.
        clear_resolution_faults();
        let validated = validate_target_validated_with_topology(&topology, path).unwrap();
        assert_eq!(validated.root_kind, Some(RootKind::Operational));
        let probes_for_validation = resolution_count(&root);

        clear_resolution_faults();
        let refused = crate::fs_mutation::write_bytes(&snap, path, b"content", true, true, true);
        assert_eq!(refused["reason"], "operational_root_mutation_unsupported");
        assert_eq!(
            resolution_count(&root),
            probes_for_validation,
            "a write must reuse the verified root kind, not re-probe the root"
        );
        clear_resolution_faults();
        fs::remove_dir_all(parent).unwrap();
    }

    /// user keeps operational roots working with symlinked HOME while protected probe is parked |
    /// Given a parked protected probe slot and HOME symlinked to `sub/home-real` |
    /// When `operational_root_eligible` evaluates an ordinary project, `home-real`, `sub`, and a
    /// HOME symlink pointing to `Documents` | Then the ordinary project is accepted while
    /// canonical HOME, its ancestor, and a Documents-aliased HOME are rejected.
    #[cfg(target_os = "macos")]
    #[test]
    fn user_operational_root_handles_symlinked_home_while_protected_probe_is_parked() {
        use std::os::unix::fs::symlink;

        const CHILD: &str = "HERDR_TEST_OP_ROOT_SYMLINK_HOME_PARKED";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        let _guard = crate::test_env::lock();
        let parent = plain_parent("op-root-symlink-home", &[])
            .canonicalize()
            .unwrap();
        let sub_dir = parent.join("sub");
        let home_real = sub_dir.join("home-real");
        let ordinary_proj = parent.join("ordinary-proj");
        let docs_dir = parent.join("Documents");
        let home_link = parent.join("home-link");
        let docs_home_link = parent.join("docs-home-link");
        fs::create_dir_all(&home_real).unwrap();
        fs::create_dir_all(&ordinary_proj).unwrap();
        fs::create_dir_all(&docs_dir).unwrap();
        symlink(&home_real, &home_link).unwrap();
        symlink(&docs_dir, &docs_home_link).unwrap();

        let _release = crate::macos_permissions::park_path_probe();
        // Given realpath already succeeded, When the slot is parked,
        // Then external HOME metadata must time out without touching the volume.
        for external in ["/Volumes", "/Network", "/System/Volumes/Data/Volumes"] {
            let home = Path::new(external);
            assert_eq!(
                identity_from_resolved(ResolvedPath::Verified(home.to_owned()), Some(home)).0,
                BoundedIdentity::TimedOut
            );
        }
        assert!(operational_root_eligible(
            &vcs_less_project(&ordinary_proj),
            Some(&home_link)
        ));
        assert!(!operational_root_eligible(
            &vcs_less_project(&home_real),
            Some(&home_link)
        ));
        assert!(!operational_root_eligible(
            &vcs_less_project(&sub_dir),
            Some(&home_link)
        ));
        assert_eq!(
            operational_root_status(&vcs_less_project(&ordinary_proj), Some(&docs_home_link)),
            ProjectRootValidation::Indeterminate
        );

        fs::remove_dir_all(parent).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn user_validated_roots_cache_rejects_operational_root_swapped_for_home_symlink_with_outside_managed_roots()
     {
        let _env_guard = crate::test_env::lock();
        projects::clear_routing_cache_for_tests();
        clear_validated_roots_cache_for_tests();

        let parent = plain_parent("op-swap-home", &["home", "project"]);
        let home = parent.join("home");
        let root = parent.join("project");
        let note = root.join("note.txt");
        fs::write(&note, "hello\n").unwrap();

        let prev_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }
        struct RestoreHome(Option<std::ffi::OsString>);
        impl Drop for RestoreHome {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var("HOME", v),
                        None => std::env::remove_var("HOME"),
                    }
                }
            }
        }
        let _restore = RestoreHome(prev_home);

        let snap = snapshot(&root);
        let initial_roots = validated_roots_cached(&snap);
        assert_eq!(initial_roots.as_slice(), std::slice::from_ref(&root));
        let initial_read = crate::fs_tools::read(&snap, &json!({"path": note}));
        assert_eq!(initial_read["ok"], true, "initial_read: {initial_read}");

        fs::remove_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(&home, &root).unwrap();

        let read_after = crate::fs_tools::read(&snap, &json!({"path": note}));
        assert_eq!(read_after["reason"], "outside_managed_roots");

        let patch_text = format!(
            "*** Begin Patch\n*** Update File: {}\n@@\n-hello\n+world\n*** End Patch",
            note.display()
        );
        let patch_after = crate::fs_patch::apply(
            &snap,
            &json!({"root": root, "patch": patch_text, "confirm_dirty": true}),
        );
        assert_eq!(patch_after["reason"], "outside_managed_roots");

        let write_after = crate::fs_mutation::write(
            &snap,
            &json!({"path": note, "content": "world\n", "overwrite": true, "confirm_dirty": true}),
        );
        assert_eq!(write_after["reason"], "outside_managed_roots");

        let state_dir = parent.join("exec-state");
        fs::create_dir_all(&state_dir).unwrap();
        let registry = crate::exec_sessions::ExecRegistry::new(state_dir).unwrap();
        let exec_after = crate::exec_tools::start_core(
            &snap,
            &registry,
            &json!({"root": root, "command": "echo hi"}),
        );
        assert_eq!(exec_after["reason"], "outside_managed_roots");

        fs::remove_dir_all(&parent).unwrap();
    }
}
