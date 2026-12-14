//! Project roots contributed by the single admitted local Core endpoint.
//!
//! Each file/exec request re-reads `terminal.list`. A terminal contributes a
//! directory only when it is live, positively local, and both `cwd` fields
//! canonicalize to the same real directory. For `herdr_exec`, public
//! workspace membership comes exclusively from the Core-bound `herdr-app`
//! layout document (`doc.get { name: "herdr-app" }`) fetched on the same
//! admitted endpoint and intersected with eligible local terminals; labels
//! (`herdr.space`), space names, folders, focus, and recent lists are never
//! consulted.

use crate::exec_evidence;
use crate::projects;
use crate::prompt::PromptRegistry;
use crate::runtime_adapter::HerdrCoreClient;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

const MAX_LAYOUT_DEPTH: usize = 64;
const MAX_LAYOUT_NODES: usize = 4096;

/// A spawn whose receipt never came back. New terminals whose proven cwd is
/// inside `cwd` and whose `created_ms` is not strictly older than `since_ms`
/// do not contribute a root. Older terminals and other directories still do.
#[derive(Debug, Clone)]
pub(crate) struct SpawnGap {
    pub cwd: PathBuf,
    pub since_ms: u64,
}

/// Snapshot the file tools and the TCC broker already know how to validate.
///
/// Failure to list terminals or to read creation receipts refuses the request.
/// An empty eligible set is a successful snapshot with no roots.
pub fn fs_snapshot(client: &HerdrCoreClient, prompt: &PromptRegistry) -> Result<Value, Value> {
    fs_snapshot_from_ownership(client, prompt.runtime_core_terminal_ownership())
}

/// Result of building a workspace-scoped Core snapshot for `herdr_exec`.
pub(crate) enum ExecSnapshotOutcome {
    Snapshot(Value),
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Refused(Value),
    TopologyError(Value),
}

/// Snapshot for Core `herdr_exec` with layout-verified workspace membership.
///
/// Reads `terminal.list` and `doc.get { name: "herdr-app" }` on one negotiated
/// session to the single admitted Core endpoint, then intersects local layout
/// space members with C0-eligible local terminals. Terminal labels, space
/// names, folders, focus, and recent lists never decide membership.
#[cfg(all(test, unix))]
pub fn exec_snapshot(client: &HerdrCoreClient, prompt: &PromptRegistry) -> Result<Value, Value> {
    let (listed, layout_doc) = client.list_terminals_and_workspace_layout()?;
    let (excluded, gaps) = prompt
        .runtime_core_terminal_ownership()
        .map_err(core_topology_unproven_exec_error)?;
    proven_workspace_snapshot(&listed, &layout_doc, &excluded, &gaps)
}

/// Workspace-scoped variant of `exec_snapshot`: reads `terminal.list` and
/// `doc.get { name: "herdr-app" }` once, renews managed-host TCC only if the
/// named `target_workspace` itself has a live protected member, and reuses the
/// same listing and layout evidence to build the snapshot.
pub(crate) fn exec_snapshot_for_workspace(
    client: &HerdrCoreClient,
    prompt: &PromptRegistry,
    target_workspace: Option<&str>,
    command: &str,
) -> ExecSnapshotOutcome {
    let (listed, layout_doc) = match client.list_terminals_and_workspace_layout() {
        Ok(pair) => pair,
        Err(error) => return ExecSnapshotOutcome::TopologyError(error),
    };
    let (excluded, gaps) = match prompt.runtime_core_terminal_ownership() {
        Ok(pair) => pair,
        Err(message) => {
            return ExecSnapshotOutcome::TopologyError(core_topology_unproven_exec_error(message));
        }
    };
    proven_workspace_snapshot_for_workspace(
        &listed,
        &layout_doc,
        &excluded,
        &gaps,
        target_workspace,
        command,
    )
}

/// Read-only `StateStore` variant of `exec_snapshot` for short-lived CLI
/// callers (`hm exec`) that must not instantiate a `PromptRegistry` or trigger
/// background task reconciliation. Reuses `prompt::runtime_core_terminal_ownership_from_store`.
pub(crate) fn exec_snapshot_with_store(
    client: &HerdrCoreClient,
    store: &crate::state_store::StateStore,
) -> Result<Value, Value> {
    let (listed, layout_doc) = client.list_terminals_and_workspace_layout()?;
    let (excluded, gaps) = crate::prompt::runtime_core_terminal_ownership_from_store(store)
        .map_err(core_topology_unproven_exec_error)?;
    proven_workspace_snapshot(&listed, &layout_doc, &excluded, &gaps)
}

/// Read-only `StateStore` variant of `fs_snapshot` for short-lived CLI callers (`hm file`).
pub(crate) fn fs_snapshot_with_store(
    client: &HerdrCoreClient,
    store: &crate::state_store::StateStore,
) -> Result<Value, Value> {
    fs_snapshot_from_ownership(
        client,
        crate::prompt::runtime_core_terminal_ownership_from_store(store),
    )
}

fn fs_snapshot_from_ownership(
    client: &HerdrCoreClient,
    ownership: Result<(BTreeSet<String>, Vec<SpawnGap>), String>,
) -> Result<Value, Value> {
    let listed = client.list_terminals_for_topology()?;
    let (excluded, gaps) = ownership.map_err(|message| {
        json!({
            "ok": false,
            "code": "core_topology_unproven",
            "operation": "terminal.list",
            "runtime_backend": "herdr-core",
            "fallback_allowed": false,
            "retryable": false,
            "delivery_state": "not_delivered",
            "message": message,
        })
    })?;
    let (cwds, agents) = proven_local_topology(&listed, &excluded, &gaps)
        .map_err(|_| busy_agent_scope_unproven_error("terminal.list"))?;
    Ok(projects::proven_cwd_broker_snapshot_with_agents(
        &cwds, &agents,
    ))
}

/// Fail-closed refusal when a working terminal's root scope could not be proven.
///
/// Busy-agent evidence is never dropped to keep the request going: the write
/// path that observes it would otherwise treat an occupied root as idle.
fn busy_agent_scope_unproven_error(operation: &str) -> Value {
    let mut result = json!({
        "ok": false,
        "code": "core_topology_unproven",
        "operation": operation,
        "runtime_backend": "herdr-core",
        "fallback_allowed": false,
        "retryable": true,
        "delivery_state": "not_delivered",
        "message": "a working terminal's directory could not be resolved against the proven roots (macOS TCC resolution timed out or was denied); busy-agent evidence was not discarded and this request is refused until it can be verified",
    });
    if operation == "herdr_exec"
        && let Some(object) = result.as_object_mut()
    {
        exec_evidence::insert_control_plane_rejection(object);
    }
    result
}

fn core_topology_unproven_exec_error(message: String) -> Value {
    let mut result = json!({
        "ok": false,
        "code": "core_topology_unproven",
        "operation": "herdr_exec",
        "runtime_backend": "herdr-core",
        "fallback_allowed": false,
        "retryable": false,
        "delivery_state": "not_delivered",
        "message": message,
    });
    if let Some(object) = result.as_object_mut() {
        exec_evidence::insert_control_plane_rejection(object);
    }
    result
}

fn proven_workspace_snapshot(
    list_result: &Value,
    layout_doc: &Value,
    excluded_addresses: &BTreeSet<String>,
    gaps: &[SpawnGap],
) -> Result<Value, Value> {
    match proven_workspace_snapshot_for_workspace(
        list_result,
        layout_doc,
        excluded_addresses,
        gaps,
        None,
        "",
    ) {
        ExecSnapshotOutcome::Snapshot(snapshot) => Ok(snapshot),
        ExecSnapshotOutcome::Refused(error) | ExecSnapshotOutcome::TopologyError(error) => {
            Err(error)
        }
    }
}

fn proven_workspace_snapshot_for_workspace(
    list_result: &Value,
    layout_doc: &Value,
    excluded_addresses: &BTreeSet<String>,
    gaps: &[SpawnGap],
    target_workspace: Option<&str>,
    command: &str,
) -> ExecSnapshotOutcome {
    let spaces = match parse_workspace_layout(layout_doc) {
        Ok(spaces) => spaces,
        Err(error) => return ExecSnapshotOutcome::TopologyError(error),
    };
    let terminals = list_result
        .get("terminals")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    // Identify lexically protected live terminals before topology resolution so
    // an expired macOS TCC cache can be renewed solely when the requested
    // workspace owns a protected member—never because another workspace does.
    let protected_live_addrs: BTreeSet<&str> = terminals
        .iter()
        .filter_map(|terminal| {
            let addr = local_live_address(terminal)?;
            if excluded_addresses.contains(addr) {
                return None;
            }
            if terminal
                .get("parent")
                .and_then(Value::as_str)
                .is_some_and(|parent| excluded_addresses.contains(parent))
            {
                return None;
            }
            if !foreground_pid_is_local(terminal) {
                return None;
            }
            let terminal_cwd = terminal.get("cwd").and_then(Value::as_str);
            let foreground_cwd = terminal.pointer("/foreground/cwd").and_then(Value::as_str);
            let protected = terminal_cwd.is_some_and(|path| {
                crate::macos_permissions::is_protected_user_path_lexical(Path::new(path))
            }) || foreground_cwd.is_some_and(|path| {
                crate::macos_permissions::is_protected_user_path_lexical(Path::new(path))
            });
            protected.then_some(addr)
        })
        .collect();

    if let Some(refusal) = maybe_renew_workspace_protected_tcc(
        &spaces,
        &protected_live_addrs,
        target_workspace,
        command,
    ) {
        return ExecSnapshotOutcome::Refused(refusal);
    }

    let (cwds, agents) = match proven_local_topology(list_result, excluded_addresses, gaps) {
        Ok(pair) => pair,
        Err(_) => {
            return ExecSnapshotOutcome::TopologyError(busy_agent_scope_unproven_error(
                "herdr_exec",
            ));
        }
    };

    // Map each layout terminal address to its unique local space ID. If a
    // corrupt layout places one address in two spaces, leave it unbound
    // (None) rather than guessing membership.
    let mut terminal_to_space: HashMap<&str, Option<&str>> = HashMap::new();
    for (space_id, members) in &spaces {
        for addr in members {
            terminal_to_space
                .entry(addr.as_str())
                .and_modify(|existing| {
                    if *existing != Some(space_id.as_str()) {
                        *existing = None;
                    }
                })
                .or_insert(Some(space_id.as_str()));
        }
    }

    let eligible_addrs: BTreeSet<&str> =
        eligible_local_terminals(terminals, excluded_addresses, gaps)
            .into_iter()
            .filter_map(|(pane_id, _, _, _)| {
                pane_id.strip_prefix("core:").and_then(|addr| {
                    terminals
                        .iter()
                        .find_map(|t| local_live_address(t).filter(|live| *live == addr))
                })
            })
            .collect();

    let panes: Vec<(String, Option<String>, PathBuf)> = cwds
        .into_iter()
        .map(|(pane_id, cwd)| {
            let workspace_id = pane_id
                .strip_prefix("core:")
                .filter(|addr| eligible_addrs.contains(addr))
                .and_then(|addr| terminal_to_space.get(addr).copied().flatten())
                .map(str::to_owned);
            (pane_id, workspace_id, cwd)
        })
        .collect();

    let workspaces: Vec<Value> = spaces
        .iter()
        .map(|(space_id, members)| {
            let protected_member_present = members
                .iter()
                .any(|addr| protected_live_addrs.contains(addr.as_str()));
            let unresolved_protected_member_present = members.iter().any(|addr| {
                protected_live_addrs.contains(addr.as_str())
                    && !eligible_addrs.contains(addr.as_str())
            });
            json!({
                "workspace_id": space_id,
                "protected_member_present": protected_member_present,
                "unresolved_protected_member_present": unresolved_protected_member_present,
            })
        })
        .collect();

    ExecSnapshotOutcome::Snapshot(projects::proven_cwd_broker_snapshot_with_workspaces(
        &panes,
        &agents,
        &workspaces,
    ))
}

#[cfg(target_os = "macos")]
fn maybe_renew_workspace_protected_tcc(
    spaces: &[(String, BTreeSet<String>)],
    protected_live_addrs: &BTreeSet<&str>,
    target_workspace: Option<&str>,
    command: &str,
) -> Option<Value> {
    let target = target_workspace?;
    if crate::tcc_broker::is_broker_child_process()
        || !crate::tcc_auth::is_managed_host_tcc_active()
    {
        return None;
    }
    let target_has_protected_member = spaces.iter().any(|(space_id, members)| {
        space_id == target
            && members
                .iter()
                .any(|addr| protected_live_addrs.contains(addr.as_str()))
    });
    if !target_has_protected_member {
        return None;
    }
    crate::tcc_auth::verify_managed_host_protected_root_exec(
        "herdr_exec",
        Some(target),
        Path::new(""),
        command,
    )
    .err()
}

#[cfg(not(target_os = "macos"))]
fn maybe_renew_workspace_protected_tcc(
    spaces: &[(String, BTreeSet<String>)],
    protected_live_addrs: &BTreeSet<&str>,
    target_workspace: Option<&str>,
    command: &str,
) -> Option<Value> {
    let _ = (spaces, protected_live_addrs, target_workspace, command);
    None
}

fn parse_workspace_layout(layout_doc: &Value) -> Result<Vec<(String, BTreeSet<String>)>, Value> {
    let version = layout_doc
        .get("version")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let Some(raw_spaces) = layout_doc
        .pointer("/value/spaces")
        .and_then(Value::as_array)
    else {
        return Err(core_workspace_layout_unavailable(
            "herdr-core has no verified herdr-app layout document; public workspace membership cannot be proven without falling back to labels or machine-wide roots",
        ));
    };
    if version == 0 {
        return Err(core_workspace_layout_unavailable(
            "herdr-core herdr-app layout document is uninitialized (version 0); public workspace membership cannot be proven",
        ));
    }

    let mut spaces = Vec::with_capacity(raw_spaces.len());
    let mut seen_space_ids = BTreeSet::new();
    for space in raw_spaces {
        let Some(object) = space.as_object() else {
            continue;
        };
        if object.get("machine").is_some_and(|value| !value.is_null()) {
            continue;
        }
        let Some(space_id) = object
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        if !seen_space_ids.insert(space_id.to_owned()) {
            continue;
        }
        let mut members = BTreeSet::new();
        let mut remaining_nodes = MAX_LAYOUT_NODES;
        if let Some(tabs) = object.get("tabs").and_then(Value::as_array) {
            for tab in tabs {
                if let Some(root) = tab.get("root") {
                    collect_layout_terminals(root, 0, &mut remaining_nodes, &mut members);
                }
            }
        }
        spaces.push((space_id.to_owned(), members));
    }
    Ok(spaces)
}

fn collect_layout_terminals(
    node: &Value,
    depth: usize,
    remaining_nodes: &mut usize,
    members: &mut BTreeSet<String>,
) {
    if depth >= MAX_LAYOUT_DEPTH || *remaining_nodes == 0 {
        return;
    }
    *remaining_nodes -= 1;
    let Some(object) = node.as_object() else {
        return;
    };
    if object.get("type").and_then(Value::as_str) == Some("block")
        && let Some(addr) = node.pointer("/content/terminal").and_then(Value::as_str)
        && unscoped_address(addr)
    {
        members.insert(addr.to_owned());
    }
    if let Some(children) = object.get("children").and_then(Value::as_array) {
        for child in children {
            collect_layout_terminals(child, depth + 1, remaining_nodes, members);
        }
    }
}

fn core_workspace_layout_unavailable(message: &str) -> Value {
    let mut result = json!({
        "ok": false,
        "code": "core_workspace_layout_unavailable",
        "operation": "herdr_exec",
        "runtime_backend": "herdr-core",
        "fallback_allowed": false,
        "retryable": false,
        "delivery_state": "not_delivered",
        "message": message,
    });
    if let Some(object) = result.as_object_mut() {
        exec_evidence::insert_control_plane_rejection(object);
    }
    result
}

/// Directories a Core `terminal.list` result may contribute.
///
/// `excluded_addresses` come from runtime creation receipts (and their
/// recorded children via `parent`). Labels are ignored, including a managed
/// label on a terminal this runtime did not create.
#[cfg(test)]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn proven_local_cwds(
    list_result: &Value,
    excluded_addresses: &BTreeSet<String>,
    gaps: &[SpawnGap],
) -> Vec<(String, PathBuf)> {
    let Some(terminals) = list_result.get("terminals").and_then(Value::as_array) else {
        return Vec::new();
    };
    eligible_local_terminals(terminals, excluded_addresses, gaps)
        .into_iter()
        .map(|(pane_id, cwd, _real, _working)| (pane_id, cwd))
        .collect()
}

/// A working terminal whose directory could not be compared with the proven
/// roots.
///
/// Its busy-agent row must not silently vanish: a write that needs
/// `confirm_busy` would then proceed as if no agent were working. The snapshot
/// is refused instead, and a later request answers once resolution works again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BusyAgentScopeUnproven;

/// Proven pane cwd rows plus the busy-agent rows discovered alongside them.
type ProvenLocalTopology = (Vec<(String, PathBuf)>, Vec<Value>);

fn proven_local_topology(
    list_result: &Value,
    excluded_addresses: &BTreeSet<String>,
    gaps: &[SpawnGap],
) -> Result<ProvenLocalTopology, BusyAgentScopeUnproven> {
    let Some(terminals) = list_result.get("terminals").and_then(Value::as_array) else {
        return Ok((Vec::new(), Vec::new()));
    };
    let eligible = eligible_local_terminals(terminals, excluded_addresses, gaps);
    let mut eligible_addrs = BTreeSet::new();
    let mut cwds = Vec::with_capacity(eligible.len());
    let mut agents = Vec::new();
    for (pane_id, cwd, _real, working_agent) in &eligible {
        if let Some(addr) = pane_id.strip_prefix("core:") {
            eligible_addrs.insert(addr.to_owned());
        }
        cwds.push((pane_id.clone(), cwd.clone()));
        if let Some(agent_row) = working_agent {
            agents.push(agent_row.clone());
        }
    }
    if eligible.is_empty() {
        return Ok((cwds, agents));
    }
    // A runtime-owned or spawn-gap terminal never contributes a new root, but
    // when it is actively working inside a root already proven by an eligible
    // terminal, surface it to `mutation::check_with_topology` so writes still
    // see the busy agent. Binding it to the eligible terminal's own cwd keeps
    // the derived root set byte-for-byte identical.
    let mut unproven_busy_agent = false;
    for terminal in terminals {
        let Some(address) = local_live_address(terminal) else {
            continue;
        };
        if eligible_addrs.contains(address) || !core_terminal_is_working(terminal) {
            continue;
        }
        if !foreground_pid_is_local(terminal) {
            continue;
        }
        let Some(terminal_cwd) = terminal.get("cwd").and_then(Value::as_str) else {
            continue;
        };
        let Some(foreground_cwd) = terminal.pointer("/foreground/cwd").and_then(Value::as_str)
        else {
            continue;
        };
        let Some(real) = same_real_directory(Path::new(terminal_cwd), Path::new(foreground_cwd))
        else {
            continue;
        };
        let mut matched = None;
        let mut comparison_unknown = false;
        for (_, eligible_cwd, eligible_real, _) in &eligible {
            match same_root_scope(&real, eligible_real) {
                RootScope::Same => {
                    matched = Some(eligible_cwd);
                    break;
                }
                RootScope::Different => {}
                RootScope::Unknown => comparison_unknown = true,
            }
        }
        let Some(eligible_cwd) = matched else {
            // An undecided comparison may hide "this agent works inside a
            // proven root", so the evidence is refused, not dropped.
            unproven_busy_agent |= comparison_unknown;
            continue;
        };
        let pane_id = format!("core:{address}");
        cwds.push((pane_id.clone(), eligible_cwd.clone()));
        agents.push(working_agent_row(&pane_id, terminal));
    }
    if unproven_busy_agent {
        return Err(BusyAgentScopeUnproven);
    }
    Ok((cwds, agents))
}

fn eligible_local_terminals(
    terminals: &[Value],
    excluded_addresses: &BTreeSet<String>,
    gaps: &[SpawnGap],
) -> Vec<(String, PathBuf, PathBuf, Option<Value>)> {
    let mut eligible = Vec::new();
    for terminal in terminals {
        let Some(address) = local_live_address(terminal) else {
            continue;
        };
        if excluded_addresses.contains(address) {
            continue;
        }
        if terminal
            .get("parent")
            .and_then(Value::as_str)
            .is_some_and(|parent| excluded_addresses.contains(parent))
        {
            continue;
        }
        if !foreground_pid_is_local(terminal) {
            continue;
        }
        let Some(terminal_cwd) = terminal.get("cwd").and_then(Value::as_str) else {
            continue;
        };
        let Some(foreground_cwd) = terminal.pointer("/foreground/cwd").and_then(Value::as_str)
        else {
            continue;
        };
        let Some(real) = same_real_directory(Path::new(terminal_cwd), Path::new(foreground_cwd))
        else {
            continue;
        };
        if gaps.iter().any(|gap| gap_distrusts(gap, terminal, &real)) {
            continue;
        }
        // Keep the terminal's own spelling. `fs_security` matches a root by
        // lexical prefix before it canonicalizes, and macOS `/var` is
        // `/private/var`. Substituting the canonical path would reject the
        // path the terminal itself reported.
        let pane_id = format!("core:{address}");
        let working =
            core_terminal_is_working(terminal).then(|| working_agent_row(&pane_id, terminal));
        eligible.push((pane_id, PathBuf::from(terminal_cwd), real, working));
    }
    eligible
}

fn core_terminal_is_working(terminal: &Value) -> bool {
    if terminal.get("reported").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    terminal
        .pointer("/status/state")
        .and_then(Value::as_str)
        .or_else(|| terminal.get("status").and_then(Value::as_str))
        == Some("working")
}

fn working_agent_row(pane_id: &str, terminal: &Value) -> Value {
    let agent = terminal
        .pointer("/status/app")
        .and_then(Value::as_str)
        .or_else(|| terminal.get("template").and_then(Value::as_str))
        .or_else(|| terminal.pointer("/foreground/name").and_then(Value::as_str))
        .map(|name| json!(name))
        .unwrap_or(Value::Null);
    json!({
        "pane_id": pane_id,
        "agent": agent,
        "agent_status": "working",
    })
}

fn same_root_scope(worker_real: &Path, eligible_real: &Path) -> RootScope {
    if worker_real == eligible_real {
        return RootScope::Same;
    }
    match (
        unprotected_git_toplevel(worker_real),
        unprotected_git_toplevel(eligible_real),
    ) {
        (GitToplevel::Repo(left), GitToplevel::Repo(right)) => {
            if left == right {
                RootScope::Same
            } else {
                RootScope::Different
            }
        }
        // An undecided walk may still hide a shared toplevel, so it is never
        // reported as "different".
        (GitToplevel::Unknown, _) | (_, GitToplevel::Unknown) => RootScope::Unknown,
        _ => RootScope::Different,
    }
}

/// Whether two directories belong to the same proven root scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootScope {
    Same,
    Different,
    /// A `.git` walk was denied or timed out, so neither answer is proven.
    Unknown,
}

/// Outcome of walking ancestors for a `.git` entry.
#[derive(Debug, Clone)]
enum GitToplevel {
    Repo(PathBuf),
    /// The whole ancestor chain was inspected and holds no `.git`.
    NoRepo,
    /// A component could not be probed (protected, denied, or timed out).
    Unknown,
}

fn unprotected_git_toplevel(dir: &Path) -> GitToplevel {
    let mut current = dir.to_path_buf();
    loop {
        if crate::macos_permissions::runtime_must_not_probe(&current) {
            return GitToplevel::Unknown;
        }
        match crate::fs_security::resolve_bounded(&current.join(".git")) {
            crate::fs_security::ResolvedPath::Verified(_) => return GitToplevel::Repo(current),
            crate::fs_security::ResolvedPath::NotFound => {}
            crate::fs_security::ResolvedPath::Denied
            | crate::fs_security::ResolvedPath::TimedOut => return GitToplevel::Unknown,
        }
        if !current.pop() {
            return GitToplevel::NoRepo;
        }
    }
}

fn local_live_address(terminal: &Value) -> Option<&str> {
    if terminal.get("state").and_then(Value::as_str) != Some("live") {
        return None;
    }
    if terminal.get("on").is_some_and(|value| !value.is_null()) {
        return None;
    }
    let address = terminal.get("address").and_then(Value::as_str)?;
    if !unscoped_address(address) {
        return None;
    }
    Some(address)
}

/// A remote Core address is `machine/t7`. Absence of that prefix is not
/// itself proof of locality; the caller still requires a live local pid and
/// two cwds that resolve together.
fn unscoped_address(address: &str) -> bool {
    !address.is_empty()
        && address.len() <= 128
        && !address.contains('/')
        && !address.contains('\\')
        && address
            .chars()
            .all(|ch| !ch.is_whitespace() && !ch.is_control())
}

fn foreground_pid_is_local(terminal: &Value) -> bool {
    let Some(pid) = foreground_pid(terminal) else {
        return false;
    };
    local_process_exists(pid)
}

fn foreground_pid(terminal: &Value) -> Option<i32> {
    let value = terminal.pointer("/foreground/pid")?;
    let pid = value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|number| i64::try_from(number).ok()))?;
    i32::try_from(pid).ok().filter(|pid| *pid > 0)
}

#[cfg(unix)]
fn local_process_exists(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn local_process_exists(_pid: i32) -> bool {
    false
}

/// Both cwds must resolve here to one real directory. A protected path is
/// not probed by this process, and an undecided resolution is not proof of
/// anything: without that proof the terminal contributes nothing, and the
/// request does not fall back to the TUI snapshot.
fn same_real_directory(left: &Path, right: &Path) -> Option<PathBuf> {
    if !left.is_absolute() || !right.is_absolute() {
        return None;
    }
    if crate::macos_permissions::runtime_must_not_probe(left)
        || crate::macos_permissions::runtime_must_not_probe(right)
    {
        return None;
    }
    let crate::fs_security::ResolvedPath::Verified(left) =
        crate::fs_security::resolve_bounded(left)
    else {
        return None;
    };
    let crate::fs_security::ResolvedPath::Verified(right) =
        crate::fs_security::resolve_bounded(right)
    else {
        return None;
    };
    if !left.is_dir() || !right.is_dir() {
        return None;
    }
    if left == right || same_directory_identity(&left, &right) {
        Some(left)
    } else {
        None
    }
}

#[cfg(unix)]
fn same_directory_identity(left: &Path, right: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(left) = std::fs::metadata(left) else {
        return false;
    };
    let Ok(right) = std::fs::metadata(right) else {
        return false;
    };
    left.is_dir() && right.is_dir() && left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(not(unix))]
fn same_directory_identity(left: &Path, right: &Path) -> bool {
    left == right
}

/// Whether a spawn gap covers this terminal's proven real directory.
///
/// The gap's own directory is resolved through the bounded slot: a gap that can
/// no longer be proven (denied or timed out) keeps distrusting the terminal, so
/// an unresolvable gap can never drop the exclusion and let the terminal
/// contribute a root.
fn gap_distrusts(gap: &SpawnGap, terminal: &Value, real: &Path) -> bool {
    match gap_scope(&gap.cwd) {
        GapScope::Verified(scope) => {
            if real != scope && !real.starts_with(&scope) {
                return false;
            }
            !created_before(&gap.since_ms, terminal)
        }
        // A directory that no longer exists covers no existing directory.
        GapScope::Absent => false,
        // The scope cannot be compared, so only a receipt proving the terminal
        // predates the gap keeps it: dropping the exclusion here would let the
        // unproven spawn contribute a root.
        GapScope::Unknown => !created_before(&gap.since_ms, terminal),
    }
}

/// Whether the terminal's creation receipt proves it predates the spawn.
fn created_before(since_ms: &u64, terminal: &Value) -> bool {
    matches!(
        terminal.get("created_ms").and_then(Value::as_u64),
        Some(created_ms) if created_ms < *since_ms
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GapScope {
    Verified(PathBuf),
    /// The gap directory is proven not to exist.
    Absent,
    /// The gap directory could not be probed (protected, denied, or timed out).
    Unknown,
}

fn gap_scope(cwd: &Path) -> GapScope {
    if !cwd.is_absolute() || crate::macos_permissions::runtime_must_not_probe(cwd) {
        return GapScope::Unknown;
    }
    match crate::fs_security::resolve_bounded(cwd) {
        crate::fs_security::ResolvedPath::Verified(scope) if scope.is_dir() => {
            GapScope::Verified(scope)
        }
        crate::fs_security::ResolvedPath::Verified(_) => GapScope::Absent,
        crate::fs_security::ResolvedPath::NotFound => GapScope::Absent,
        crate::fs_security::ResolvedPath::Denied | crate::fs_security::ResolvedPath::TimedOut => {
            GapScope::Unknown
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[cfg_attr(not(unix), allow(dead_code))]
    fn unique_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "herdr-core-topo-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A resolution fault is thread-local test state; every test clears it
    /// before and after so a failing assertion cannot leak into the next one.
    #[cfg(unix)]
    fn with_resolution_faults(assertions: impl FnOnce()) {
        crate::fs_security::clear_resolution_faults();
        assertions();
        crate::fs_security::clear_resolution_faults();
    }

    #[cfg(unix)]
    #[test]
    fn user_symlink_timeout_keeps_the_spawn_gap_and_does_not_widen_a_root() {
        // Given a spawn gap whose directory is a symlink into an unrelated
        // directory, so the gap does not cover the live terminal.
        let dir = unique_dir("gap");
        let other = unique_dir("other");
        let alias = dir.join("alias");
        std::os::unix::fs::symlink(&other, &alias).unwrap();
        let listed = json!({"terminals": [{
            "address":"t1", "state":"live", "cwd":dir,
            "foreground":{"pid":std::process::id(), "cwd":dir}
        }]});
        let gaps = [SpawnGap {
            cwd: alias.clone(),
            since_ms: 1,
        }];
        assert_eq!(
            proven_local_cwds(&listed, &BTreeSet::new(), &gaps).len(),
            1,
            "a gap that covers another directory must not exclude this terminal"
        );

        with_resolution_faults(|| {
            // When the gap's own directory cannot be resolved (a pending macOS
            // consent prompt), only a receipt proving the terminal predates the
            // spawn may keep it.
            crate::fs_security::inject_resolution_fault(
                &alias,
                0,
                crate::fs_security::ResolvedPath::TimedOut,
            );
            assert!(
                proven_local_cwds(&listed, &BTreeSet::new(), &gaps).is_empty(),
                "an unresolvable spawn gap must exclude, never contribute"
            );

            // Then an unverified directory identity cannot widen a root: the
            // alias stays out of the validated root set.
            let snapshot = json!({
                "panes": [{"pane_id":"p1","cwd":dir},{"pane_id":"p2","cwd":alias}],
                "agents": []
            });
            let topology = projects::derive_routing(&snapshot);
            assert_eq!(
                crate::fs_security::validated_roots_from(&topology),
                vec![dir.clone()],
                "a timed-out identity must not add the alias root"
            );

            // The very same snapshot does prove the alias once resolution
            // works, so the assertion above is not vacuous.
            crate::fs_security::clear_resolution_faults();
            let proven = crate::fs_security::validated_roots_from(&topology);
            assert!(
                proven.contains(&alias),
                "the alias is a proven operational root without the fault: {proven:?}"
            );
        });
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(other).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn user_busy_agent_scope_timeout_refuses_the_snapshot() {
        // Given an eligible terminal at a root and a working runtime-owned
        // terminal in a subdirectory of it.
        let dir = unique_dir("busy-scope");
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let pid = std::process::id();
        let listed = json!({"terminals": [
            {
                "address": "t1",
                "state": "live",
                "cwd": dir,
                "foreground": {"pid": pid, "cwd": dir}
            },
            {
                "address": "t4",
                "state": "live",
                "cwd": sub,
                "foreground": {"pid": pid, "cwd": sub},
                "status": {"state": "working", "app": "pi"}
            }
        ]});
        let layout = json!({
            "version": 7,
            "value": {"spaces": [{
                "id": "spA",
                "tabs": [{"id": "tbA", "root": {
                    "type": "block", "id": "p1", "content": {"terminal": "t1"}
                }}]
            }]}
        });
        let mut excluded = BTreeSet::new();
        excluded.insert("t4".to_owned());

        // The shared toplevel walk only happens for the excluded worker, so
        // this snapshot is fine while `.git` probes answer.
        assert!(
            proven_workspace_snapshot(&listed, &layout, &excluded, &[]).is_ok(),
            "an ordinary snapshot without a pending prompt still resolves"
        );

        with_resolution_faults(|| {
            // When the `.git` walk is denied or times out, then the busy-agent
            // evidence is refused instead of being silently discarded.
            // The walk probes the resolved directory, and macOS spells the temp
            // dir through symlinks (`/tmp` -> `/private/tmp`), so the fault is
            // keyed on the resolved spelling rather than on `dir` itself.
            crate::fs_security::inject_resolution_fault(
                &std::fs::canonicalize(&dir).unwrap().join(".git"),
                0,
                crate::fs_security::ResolvedPath::TimedOut,
            );
            let refused = proven_workspace_snapshot(&listed, &layout, &excluded, &[])
                .expect_err("unverifiable busy-agent evidence must not be dropped");
            assert_eq!(refused["code"], "core_topology_unproven");
            assert_eq!(refused["operation"], "herdr_exec");
            assert_eq!(refused["delivery_state"], "not_delivered");
            assert_eq!(refused["fallback_allowed"], false);
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn workspace_snapshot_uses_layout_members_only_and_ignores_labels_and_remotes() {
        let dir_a = unique_dir("space-a");
        let dir_b = unique_dir("space-b");
        let dir_free = unique_dir("free");
        let pid = std::process::id();

        let listed = json!({
            "terminals": [
                {
                    "address": "t1",
                    "state": "live",
                    "cwd": dir_a,
                    "foreground": {"pid": pid, "cwd": dir_a},
                    "labels": {}
                },
                {
                    "address": "t2",
                    "state": "live",
                    "cwd": dir_b,
                    "foreground": {"pid": pid, "cwd": dir_b},
                    "labels": {"herdr.space": "spA", "herdr.tab": "tbA"}
                },
                {
                    "address": "t3",
                    "state": "live",
                    "cwd": dir_free,
                    "foreground": {"pid": pid, "cwd": dir_free},
                    "labels": {"herdr.space": "spA"}
                },
                {
                    "address": "t4",
                    "state": "live",
                    "cwd": dir_a,
                    "foreground": {"pid": pid, "cwd": dir_a},
                    "status": {"state": "working", "app": "pi"}
                },
                {
                    "address": "vps/t9",
                    "state": "live",
                    "on": "vps",
                    "cwd": dir_a,
                    "foreground": {"pid": pid, "cwd": dir_a}
                }
            ]
        });

        let layout = json!({
            "version": 7,
            "value": {
                "spaces": [
                    {
                        "id": "spA",
                        "name": "space-alpha",
                        "folder": dir_b,
                        "tabs": [{
                            "id": "tbA",
                            "root": {
                                "type": "row",
                                "children": [
                                    {"type": "block", "id": "p1", "content": {"terminal": "t1"}},
                                    {"type": "block", "id": "p2", "content": {"terminal": "vps/t9"}},
                                    {"type": "block", "id": "p3", "content": {"mod": "files"}}
                                ]
                            }
                        }]
                    },
                    {
                        "id": "spB",
                        "name": "space-beta",
                        "tabs": [{
                            "id": "tbB",
                            "root": {"type": "block", "id": "p4", "content": {"terminal": "t2"}}
                        }]
                    },
                    {
                        "id": "spRemote",
                        "name": "remote",
                        "machine": "vps",
                        "tabs": [{
                            "id": "tbR",
                            "root": {"type": "block", "id": "p5", "content": {"terminal": "t1"}}
                        }]
                    }
                ]
            }
        });

        let mut excluded = BTreeSet::new();
        excluded.insert("t4".to_owned());

        let snapshot = proven_workspace_snapshot(&listed, &layout, &excluded, &[]).unwrap();
        let topology = projects::derive_routing(&snapshot);

        // Space A gets only dir_a (t1); relabeled t2 and t3 never leak into spA.
        let a_roots: Vec<PathBuf> = projects::projects_for_workspace(&topology, "spA")
            .into_iter()
            .map(|p| p.root)
            .collect();
        assert_eq!(a_roots, vec![dir_a.clone()]);

        // Space B keeps dir_b (t2) despite its spoofed herdr.space=spA label.
        let b_roots: Vec<PathBuf> = projects::projects_for_workspace(&topology, "spB")
            .into_iter()
            .map(|p| p.root)
            .collect();
        assert_eq!(b_roots, vec![dir_b.clone()]);

        // Remote space is excluded, and space names are never emitted as workspace labels.
        let ws = snapshot["workspaces"].as_array().unwrap();
        assert_eq!(ws.len(), 2);
        assert!(
            ws.iter()
                .all(|w| w.get("label").is_none() && w.get("name").is_none())
        );

        // Working runtime-owned terminal t4 inside dir_a still surfaces as a busy agent.
        let working = crate::mutation::working_agents_from(&topology, &snapshot, &dir_a);
        assert_eq!(working.len(), 1);
        assert_eq!(working[0]["pane"], json!("core:t4"));

        // Uninitialized layout (version 0) fails closed without falling back to labels.
        let missing = proven_workspace_snapshot(
            &listed,
            &json!({"version": 0, "value": null}),
            &excluded,
            &[],
        )
        .unwrap_err();
        assert_eq!(missing["code"], "core_workspace_layout_unavailable");
        assert_eq!(missing["delivery_state"], "not_delivered");
        assert_eq!(missing["fallback_allowed"], false);

        std::fs::remove_dir_all(&dir_a).ok();
        std::fs::remove_dir_all(&dir_b).ok();
        std::fs::remove_dir_all(&dir_free).ok();
    }

    #[cfg(unix)]
    #[test]
    fn fs_snapshot_and_exec_snapshot_preserve_distinct_ownership_failure_shapes() {
        use crate::state_store::{OperationLedgerInput, StateStore};
        use std::io::{BufRead, BufReader, ErrorKind, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        use std::thread;
        use std::time::Duration;

        let dir = unique_dir("own-fail");
        // The socket keeps a short base: `env::temp_dir()` on macOS spends 49 of
        // the 100 bytes `SUN_LEN` allows before the fixture name even starts,
        // while `dir` stays the descriptive root for the state it holds.
        let sock_path = crate::test_env::short_socket_base()
            .join(format!("hct-own-fail-{}", std::process::id()));
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_bg = Arc::clone(&shutdown);
        let handle = thread::spawn(move || {
            while !shutdown_bg.load(Ordering::SeqCst) {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = stream.set_nonblocking(false);
                let Ok(cloned) = stream.try_clone() else {
                    continue;
                };
                let mut reader = BufReader::new(cloned);
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let Ok(req) = serde_json::from_str::<Value>(line.trim()) else {
                        break;
                    };
                    let id = req.get("id").cloned().unwrap_or(json!(1));
                    let method = req
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let reply = match method {
                        "hello" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "generation": crate::runtime_adapter::HERDR_CORE_PROTOCOL_GENERATION,
                                "version": "0.1.25",
                                "framed": false,
                                "core": { "id": "core-topo-fail", "name": "fake" },
                                "methods": ["terminal.list", "doc.get"],
                                "features": [],
                            }
                        }),
                        "terminal.list" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "terminals": [], "hidden_finished": 0, "machines": [] }
                        }),
                        "doc.get" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "version": 1, "value": { "spaces": [] } }
                        }),
                        _ => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": "not found" }
                        }),
                    };
                    if writeln!(stream, "{reply}").is_err() || stream.flush().is_err() {
                        break;
                    }
                }
            }
        });

        let mut store = StateStore::open_in_dir(&dir, "state").unwrap();
        store
            .put_operation_ledger(OperationLedgerInput {
                op_id: "corrupt-task-1",
                kind: "herdr_prompt_task",
                idempotency_key: None,
                request_hash: None,
                phase: "active",
                state: "running",
                result_json: "{not-valid-json",
                now_ms: 1_700_000_000_000,
                expires_at: None,
            })
            .unwrap();
        let store_arc = Arc::new(Mutex::new(store));
        let prompt = PromptRegistry::with_store_only(Arc::clone(&store_arc));
        let client = HerdrCoreClient::new(&sock_path);

        // `fs_snapshot` keeps exact origin/main failure shape (`operation: "terminal.list"`).
        let fs_err = fs_snapshot(&client, &prompt).unwrap_err();
        assert_eq!(fs_err["ok"], json!(false));
        assert_eq!(fs_err["code"], json!("core_topology_unproven"));
        assert_eq!(fs_err["operation"], json!("terminal.list"));
        assert_eq!(fs_err["runtime_backend"], json!("herdr-core"));
        assert_eq!(fs_err["fallback_allowed"], json!(false));
        assert_eq!(fs_err["retryable"], json!(false));
        assert_eq!(fs_err["delivery_state"], json!("not_delivered"));
        assert!(fs_err.get("execution").is_none(), "{fs_err}");
        assert!(fs_err.get("failure_origin").is_none(), "{fs_err}");

        // Both `exec_snapshot` and `exec_snapshot_with_store` use the `herdr_exec` helper.
        let exec_err = exec_snapshot(&client, &prompt).unwrap_err();
        let exec_store_err = {
            let guard = store_arc.lock().unwrap();
            exec_snapshot_with_store(&client, &guard).unwrap_err()
        };
        for err in [&exec_err, &exec_store_err] {
            assert_eq!(err["ok"], json!(false));
            assert_eq!(err["code"], json!("core_topology_unproven"));
            assert_eq!(err["operation"], json!("herdr_exec"));
            assert_eq!(err["runtime_backend"], json!("herdr-core"));
            assert_eq!(err["fallback_allowed"], json!(false));
            assert_eq!(err["delivery_state"], json!("not_delivered"));
            assert_eq!(err["execution"]["started"], json!(false));
            assert_eq!(err["failure_origin"], json!("herdr_control_plane"));
        }

        shutdown.store(true, Ordering::SeqCst);
        let _ = handle.join();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// user builds workspace-scoped Core exec snapshots across TCC expiry |
    /// Given ordinary, protected, and mixed workspaces in one Core layout and
    /// an active `HostTccController` | When `proven_workspace_snapshot_for_workspace`
    /// runs for `spOrdinary`, then for expired `spProtected` (`Granted`), then
    /// for expired `spMixed` (`Granted`), and finally for expired `spProtected`
    /// (`Denied`) | Then ordinary workspaces trigger zero probes while other
    /// workspaces remain marked `unresolved_protected_member_present`, expired
    /// protected and mixed workspaces recover in one probe reusing the same
    /// listing and layout evidence, and `Denied` refuses before topology
    /// resolution.
    #[cfg(target_os = "macos")]
    #[test]
    fn user_workspace_snapshot_renews_only_for_target_workspace_and_reuses_listing() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

        let _env_guard = crate::test_env::lock();
        let root = std::fs::canonicalize(unique_dir("ws-renew")).unwrap();
        let home = root.join("home");
        let config_dir = root.join("config");
        let ord_dir = home.join("work/ord");
        let prot_dir = home.join("Documents/prot");
        let mix_ord = home.join("work/mix-ord");
        let mix_prot = home.join("Documents/mix-prot");
        for dir in [&config_dir, &ord_dir, &prot_dir, &mix_ord, &mix_prot] {
            std::fs::create_dir_all(dir).unwrap();
        }
        struct HomeEnvGuard(Option<std::ffi::OsString>);
        impl Drop for HomeEnvGuard {
            fn drop(&mut self) {
                unsafe {
                    match self.0.take() {
                        Some(v) => std::env::set_var("HOME", v),
                        None => std::env::remove_var("HOME"),
                    }
                }
            }
        }
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let probes = Arc::new(AtomicUsize::new(0));
        let allow_probe = Arc::new(AtomicBool::new(true));
        let now_ms = Arc::new(AtomicU64::new(1_700_000_000_000));
        let probes_c = probes.clone();
        let allow_c = allow_probe.clone();
        let now_c = now_ms.clone();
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
                probes_c.fetch_add(1, Ordering::SeqCst);
                if allow_c.load(Ordering::SeqCst) {
                    crate::tcc_auth::BoundedProbeOutcome::Granted
                } else {
                    crate::tcc_auth::BoundedProbeOutcome::Denied
                }
            }),
            Arc::new(move || now_c.load(Ordering::Relaxed)),
        ));
        let _host_guard = crate::tcc_auth::HostTccActiveGuard::activate(controller);
        let _tcc_guard = crate::tcc_broker::InProcessTccGuard::activate();

        let pid = std::process::id();
        let listed = json!({
            "terminals": [
                {"address": "t_ord", "state": "live", "cwd": ord_dir, "foreground": {"pid": pid, "cwd": ord_dir}},
                {"address": "t_prot", "state": "live", "cwd": prot_dir, "foreground": {"pid": pid, "cwd": prot_dir}},
                {"address": "t_mix_o", "state": "live", "cwd": mix_ord, "foreground": {"pid": pid, "cwd": mix_ord}},
                {"address": "t_mix_p", "state": "live", "cwd": mix_prot, "foreground": {"pid": pid, "cwd": mix_prot}},
            ]
        });
        let layout = json!({
            "version": 7,
            "value": {
                "spaces": [
                    {
                        "id": "spOrdinary",
                        "tabs": [{"id": "tbO", "root": {"type": "block", "id": "po", "content": {"terminal": "t_ord"}}}]
                    },
                    {
                        "id": "spProtected",
                        "tabs": [{"id": "tbP", "root": {"type": "block", "id": "pp", "content": {"terminal": "t_prot"}}}]
                    },
                    {
                        "id": "spMixed",
                        "tabs": [{"id": "tbM", "root": {"type": "row", "children": [
                            {"type": "block", "id": "pmo", "content": {"terminal": "t_mix_o"}},
                            {"type": "block", "id": "pmp", "content": {"terminal": "t_mix_p"}}
                        ]}}]
                    }
                ]
            }
        });
        let excluded = BTreeSet::new();

        // 1. Ordinary workspace: zero probes, even though spProtected/spMixed have protected members.
        let ExecSnapshotOutcome::Snapshot(ord_snap) = proven_workspace_snapshot_for_workspace(
            &listed,
            &layout,
            &excluded,
            &[],
            Some("spOrdinary"),
            "pwd",
        ) else {
            panic!("expected ordinary workspace snapshot");
        };
        assert_eq!(probes.load(Ordering::SeqCst), 0);
        let ord_topo = projects::derive_routing(&ord_snap);
        assert_eq!(
            projects::projects_for_workspace(&ord_topo, "spOrdinary")
                .into_iter()
                .map(|p| p.root)
                .collect::<Vec<_>>(),
            vec![std::fs::canonicalize(&ord_dir).unwrap()]
        );
        let ws_rows = ord_snap["workspaces"].as_array().unwrap();
        let ws_flag = |id: &str, field: &str| {
            ws_rows
                .iter()
                .find(|row| row["workspace_id"] == id)
                .unwrap()[field]
                .as_bool()
                .unwrap()
        };
        assert!(!ws_flag("spOrdinary", "protected_member_present"));
        assert!(!ws_flag(
            "spOrdinary",
            "unresolved_protected_member_present"
        ));
        assert!(ws_flag("spProtected", "protected_member_present"));
        assert!(ws_flag(
            "spProtected",
            "unresolved_protected_member_present"
        ));
        assert!(ws_flag("spMixed", "protected_member_present"));
        assert!(ws_flag("spMixed", "unresolved_protected_member_present"));

        // 2. Single expired protected root recovers in one probe reusing the same listing & layout.
        let ExecSnapshotOutcome::Snapshot(prot_snap) = proven_workspace_snapshot_for_workspace(
            &listed,
            &layout,
            &excluded,
            &[],
            Some("spProtected"),
            "pwd",
        ) else {
            panic!("expected protected workspace snapshot after renewal");
        };
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        let prot_topo = projects::derive_routing(&prot_snap);
        assert_eq!(
            projects::projects_for_workspace(&prot_topo, "spProtected")
                .into_iter()
                .map(|p| p.root)
                .collect::<Vec<_>>(),
            vec![std::fs::canonicalize(&prot_dir).unwrap()]
        );
        assert!(
            !prot_snap["workspaces"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["workspace_id"] == "spProtected")
                .unwrap()["unresolved_protected_member_present"]
                .as_bool()
                .unwrap()
        );

        // 3. Re-expired mixed workspace renews and resolves both ordinary and protected roots.
        now_ms.fetch_add(6_000, Ordering::Relaxed);
        assert!(!crate::tcc_auth::managed_host_protected_roots_ready_cached());
        let ExecSnapshotOutcome::Snapshot(mix_snap) = proven_workspace_snapshot_for_workspace(
            &listed,
            &layout,
            &excluded,
            &[],
            Some("spMixed"),
            "pwd",
        ) else {
            panic!("expected mixed workspace snapshot after renewal");
        };
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        let mix_topo = projects::derive_routing(&mix_snap);
        let mix_roots = projects::projects_for_workspace(&mix_topo, "spMixed")
            .into_iter()
            .map(|p| p.root)
            .collect::<BTreeSet<_>>();
        assert_eq!(
            mix_roots,
            BTreeSet::from([
                std::fs::canonicalize(&mix_ord).unwrap(),
                std::fs::canonicalize(&mix_prot).unwrap(),
            ])
        );

        // 4. Re-expired protected workspace with Denied probe refuses immediately.
        now_ms.fetch_add(6_000, Ordering::Relaxed);
        allow_probe.store(false, Ordering::SeqCst);
        let ExecSnapshotOutcome::Refused(refusal) = proven_workspace_snapshot_for_workspace(
            &listed,
            &layout,
            &excluded,
            &[],
            Some("spProtected"),
            "pwd",
        ) else {
            panic!("expected Denied refusal for spProtected");
        };
        assert_eq!(probes.load(Ordering::SeqCst), 3);
        assert_eq!(
            refusal["code"],
            crate::tcc_auth::PROTECTED_ROOT_EXEC_AUTH_REQUIRED_CODE
        );
        assert_eq!(refusal["delivery_state"], "not_delivered");
        assert_eq!(refusal["execution"]["started"], false);

        drop(_tcc_guard);
        drop(_host_guard);
        drop(_home_guard);
        std::fs::remove_dir_all(&root).ok();
    }
}
