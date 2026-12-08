use crate::agent_visibility::AgentVisibility;
use crate::capability_inventory::{AgentCapabilityRecord, CapabilityInventoryStore};
use crate::capability_resolver::{WorkerCapability, project_capabilities_with_inventory};
use crate::local_skills::{self, LocalSkillFile, parse_frontmatter, read_file_bounded};
use crate::paths::RuntimePaths;
use crate::skill_dispatch::{DispatchAdvice, TaskProfile, advise_dispatch};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

// Canonical wire names for herdr-mcp private/local methods; this block is the
// single owner of each name. The MCP router (`crate::mcp`), the local-agent CLI
// (`crate::local_agent_cli`) and the discoverability schema below reference
// these constants instead of maintaining independent copies of the wire names.
pub const LOCAL_LIST_METHOD: &str = "herdr_mcp.skill.list";
pub const LOCAL_DESCRIBE_METHOD: &str = "herdr_mcp.skill.describe";
pub const LOCAL_LOAD_METHOD: &str = "herdr_mcp.skill.load";
pub const PLANNING_ADVISE_METHOD: &str = "herdr_mcp.planning.advise";
pub const GITHUB_STATUS_METHOD: &str = "herdr_mcp.github.status";
pub const CLEANUP_PREVIEW_METHOD: &str = "herdr_mcp.cleanup.preview";
pub const EXEC_WAIT_METHOD: &str = "herdr_mcp.exec.wait";
pub const TEXT_READ_METHOD: &str = "herdr_mcp.text.read";
pub const TEXT_WRITE_METHOD: &str = "herdr_mcp.text.write";
pub const WORK_MEMORY_BIND_METHOD: &str = "work_memory.bind";
pub const WORK_MEMORY_APPEND_TURN_METHOD: &str = "work_memory.append_turn";
pub const WORK_MEMORY_APPEND_EVIDENCE_METHOD: &str = "work_memory.append_evidence";
pub const WORK_MEMORY_CHECKPOINT_PUT_METHOD: &str = "work_memory.checkpoint.put";
pub const WORK_MEMORY_RESUME_METHOD: &str = "work_memory.resume";
pub const WORK_MEMORY_SEARCH_METHOD: &str = "work_memory.search";
pub const WORK_PICKUP_METHOD: &str = "work.pickup";
pub const BROWSER_ENDPOINT_LIST_METHOD: &str = "herdr_mcp.browser_endpoint.list";
pub const BROWSER_ENDPOINT_INSPECT_METHOD: &str = "herdr_mcp.browser_endpoint.inspect";
pub const BROWSER_RESOURCE_LIST_METHOD: &str = "herdr_mcp.browser_resource.list";
pub const BROWSER_RESOURCE_INSPECT_METHOD: &str = "herdr_mcp.browser_resource.inspect";
pub const BROWSER_RESOURCE_RESOLVE_METHOD: &str = "herdr_mcp.browser_resource.resolve";
pub const BROWSER_HANDOFF_PREPARE_METHOD: &str = "herdr_mcp.browser_handoff.prepare";
pub const BROWSER_SOURCE_RESOLVE_METHOD: &str = "herdr_mcp.browser_source.resolve";
pub const BROWSER_SPACE_CREATE_METHOD: &str = "herdr_mcp.browser_space.create";
pub const BROWSER_SPACE_OPEN_METHOD: &str = "herdr_mcp.browser_space.open";
pub const BROWSER_SPACE_INSPECT_METHOD: &str = "herdr_mcp.browser_space.inspect";
pub const BROWSER_SESSION_CREATE_METHOD: &str = "herdr_mcp.browser_session.create";
pub const BROWSER_SESSION_OPEN_METHOD: &str = "herdr_mcp.browser_session.open";
pub const BROWSER_SESSION_ARCHIVE_METHOD: &str = "herdr_mcp.browser_session.archive";
pub const BROWSER_SESSION_ARCHIVE_STATUS_METHOD: &str = "herdr_mcp.browser_session.archive_status";
pub const BROWSER_SESSION_INSPECT_METHOD: &str = "herdr_mcp.browser_session.inspect";
pub const BROWSER_MESSAGE_APPEND_METHOD: &str = "herdr_mcp.browser_message.append";
pub const BROWSER_COMPOSER_SET_REASONING_METHOD: &str = "herdr_mcp.browser_composer.set_reasoning";
pub const BROWSER_COMPOSER_SET_APPS_METHOD: &str = "herdr_mcp.browser_composer.set_apps";
pub const BROWSER_DISPATCH_SUBMIT_METHOD: &str = "herdr_mcp.browser_dispatch.submit";
pub const BROWSER_DISPATCH_STATUS_METHOD: &str = "herdr_mcp.browser_dispatch.status";
pub const BROWSER_DISPATCH_STOP_METHOD: &str = "herdr_mcp.browser_dispatch.stop";
pub const BROWSER_PAGE_LIFECYCLE_METHOD: &str = "herdr_mcp.browser_page.lifecycle";
pub const BROWSER_PAGE_ACTION_METHOD: &str = "herdr_mcp.browser_page.action";
pub const BILIBILI_VIDEO_TRANSCRIPT_METHOD: &str = "herdr_mcp.bilibili.video.transcript";
pub const X_SEARCH_POSTS_METHOD: &str = "herdr_mcp.x.search.posts";
pub const X_THREAD_READ_METHOD: &str = "herdr_mcp.x.thread.read";
pub const DOUBAO_IMAGE_GENERATE_METHOD: &str = "herdr_mcp.doubao.image.generate";
pub const DOUBAO_IMAGE_STATUS_METHOD: &str = "herdr_mcp.doubao.image.status";
pub const WORKSTATION_PREFLIGHT_METHOD: &str = "herdr_mcp.workstation.preflight";
pub const REQUEST_STATUS_METHOD: &str = "herdr_mcp.request.status";
pub const ORCHESTRATION_LEASE_ACQUIRE_METHOD: &str = "herdr_mcp.orchestration.lease.acquire";
pub const ORCHESTRATION_LEASE_RENEW_METHOD: &str = "herdr_mcp.orchestration.lease.renew";
pub const ORCHESTRATION_LEASE_RELEASE_METHOD: &str = "herdr_mcp.orchestration.lease.release";
pub const ORCHESTRATION_LEASE_LIST_METHOD: &str = "herdr_mcp.orchestration.lease.list";
pub const CORE_STATUS_METHOD: &str = "herdr_mcp.core.status";
pub const CORE_TERMINALS_LIST_METHOD: &str = "herdr_mcp.core.terminals.list";
pub const CORE_TERMINALS_GET_METHOD: &str = "herdr_mcp.core.terminals.get";
pub const CORE_TERMINALS_READ_METHOD: &str = "herdr_mcp.core.terminals.read";
pub const CORE_TERMINALS_SEND_METHOD: &str = "herdr_mcp.core.terminals.send";
pub const TERMINAL_LIST_METHOD: &str = "herdr_mcp.terminal.list";
pub const TERMINAL_GET_METHOD: &str = "herdr_mcp.terminal.get";
pub const TERMINAL_READ_METHOD: &str = "herdr_mcp.terminal.read";
pub const TERMINAL_SEARCH_METHOD: &str = "herdr_mcp.terminal.search";
pub const TERMINAL_WAIT_METHOD: &str = "herdr_mcp.terminal.wait";
pub const TERMINAL_EVENTS_METHOD: &str = "herdr_mcp.terminal.events";
pub const TERMINAL_RUN_METHOD: &str = "herdr_mcp.terminal.run";
pub const TERMINAL_SEND_METHOD: &str = "herdr_mcp.terminal.send";
pub const TERMINAL_KEYS_METHOD: &str = "herdr_mcp.terminal.keys";
pub const TERMINAL_KILL_METHOD: &str = "herdr_mcp.terminal.kill";
pub const TERMINAL_RM_METHOD: &str = "herdr_mcp.terminal.rm";
pub const TERMINAL_LABEL_METHOD: &str = "herdr_mcp.terminal.label";
pub const TERMINAL_PUT_METHOD: &str = "herdr_mcp.terminal.put";
pub const TERMINAL_EXEC_METHOD: &str = "herdr_mcp.terminal.exec";
pub const TERMINAL_DISPATCH_AGENT_METHOD: &str = "herdr_mcp.terminal.dispatch_agent";

/// Read-only terminal methods. Their admission is local-loopback only, and
/// that admission runs before any request-ledger replay so a relayed caller
/// can never read back a settled local result.
pub fn is_terminal_readonly_method(method: &str) -> bool {
    matches!(
        method,
        TERMINAL_LIST_METHOD
            | TERMINAL_GET_METHOD
            | TERMINAL_READ_METHOD
            | TERMINAL_SEARCH_METHOD
            | TERMINAL_WAIT_METHOD
            | TERMINAL_EVENTS_METHOD
    )
}

/// Controlled write verbs opened in the `herdr_mcp.terminal.*` namespace
/// (Core `run`/`send`/`keys`/`kill`/`rm`; Rex `run`/`send`/`keys`/`kill`;
/// tmux `run`/`send`/`keys`/`kill`; BuiltinPTY `run`/`send`/`keys`/`kill`/`label`/`rm`).
/// Unsupported backends and every other write-shaped verb in this namespace
/// continue to fail closed with `write_refused`.
pub fn is_terminal_write_method(method: &str) -> bool {
    matches!(
        method,
        TERMINAL_RUN_METHOD
            | TERMINAL_SEND_METHOD
            | TERMINAL_KEYS_METHOD
            | TERMINAL_KILL_METHOD
            | TERMINAL_RM_METHOD
            | TERMINAL_LABEL_METHOD
            | TERMINAL_PUT_METHOD
            | TERMINAL_EXEC_METHOD
            | TERMINAL_DISPATCH_AGENT_METHOD
    )
}

/// Subset of `herdr_mcp.terminal.*` write verbs admitted from Edge/relay
/// callers into B4 receipt-gated `terminal_write_call` (H1-6 Option A).
/// `terminal.kill`, other writes, and unknown verbs stay loopback-only.
pub fn is_terminal_relay_write_method(method: &str) -> bool {
    matches!(
        method,
        TERMINAL_RUN_METHOD | TERMINAL_SEND_METHOD | TERMINAL_KEYS_METHOD
    )
}

/// The explicit `herdr_mcp.core.*` observation reads that remote
/// `hm status|ls|get|read` send (H1-6 Option B). Exactly these four are
/// read-only; `herdr_mcp.core.terminals.send` and every other `core.*` verb
/// stay outside this set.
pub fn is_core_observation_read_method(method: &str) -> bool {
    matches!(
        method,
        CORE_STATUS_METHOD
            | CORE_TERMINALS_LIST_METHOD
            | CORE_TERMINALS_GET_METHOD
            | CORE_TERMINALS_READ_METHOD
    )
}

/// Any method inside the `herdr_mcp.terminal.*` namespace, including write
/// verbs and unknown verbs. The loopback admission gate covers the whole
/// namespace identically before any ledger lookup or backend interaction.
pub fn is_terminal_namespace_method(method: &str) -> bool {
    method.starts_with("herdr_mcp.terminal.")
}

mod schemas;
pub use schemas::local_method_schemas;

const BUILTIN_SOURCE_IDENTITY: &str = "herdr-mcp:builtin";
const GLOBAL_POLICY_URI: &str = "skill://herdr-mcp/AGENTS.md";
const GLOBAL_AGENTS: &str = include_str!("../../../assets/herdr/AGENTS.md");
const MAX_PLANNING_WORKERS: usize = 12;
/// Byte budget for one protected `fs_read` window. The existing `fs_read` wire
/// operation caps a response at 256 KiB (`fs_tools::READ_MAX_BYTES`); a larger
/// request is rejected, so protected Skill reads page within this budget.
#[cfg(target_os = "macos")]
const PROTECTED_SKILL_WINDOW_BYTES: usize = 256 * 1024;
/// Upper bound on `fs_read` windows for one protected Skill file. A 512 KiB
/// Local Skill needs at most three 256 KiB windows; the extra headroom keeps the
/// loop provably terminating even for adversarially shaped content.
#[cfg(target_os = "macos")]
const PROTECTED_SKILL_MAX_WINDOWS: usize = 8;

const WORKSTATION_CONTROL: &str =
    include_str!("../../../assets/herdr/skills/workstation-control/SKILL.md");
const FILES_SEARCH: &str = include_str!("../../../assets/herdr/skills/files-search/SKILL.md");
const FILES_MUTATION: &str = include_str!("../../../assets/herdr/skills/files-mutation/SKILL.md");
const GIT_REPOSITORY: &str = include_str!("../../../assets/herdr/skills/git-repository/SKILL.md");
const EXECUTION: &str = include_str!("../../../assets/herdr/skills/execution/SKILL.md");
const AGENT_DISPATCH: &str = include_str!("../../../assets/herdr/skills/agent-dispatch/SKILL.md");
const DEVELOPMENT_ORCHESTRATION: &str =
    include_str!("../../../assets/herdr/skills/development-orchestration/SKILL.md");
const ENGINEERING_ROBUSTNESS: &str =
    include_str!("../../../assets/herdr/skills/engineering-robustness/SKILL.md");
const REQUIREMENTS_GRILLING: &str =
    include_str!("../../../assets/herdr/skills/requirements-grilling/SKILL.md");
const BROWSER_ADAPTER_AUTHOR: &str =
    include_str!("../../../assets/herdr/skills/browser-adapter-author/SKILL.md");

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct Digest(String);

impl Digest {
    pub fn from_content(content: &str) -> Self {
        let value = Sha256::digest(content.as_bytes());
        Self(format!("sha256:{value:x}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Digest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct SkillIdentity {
    pub source_identity: String,
    pub uri: String,
    pub digest: Digest,
    pub version: Option<String>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SkillDescriptor {
    pub id: String,
    pub name: String,
    pub description: String,
    pub identity: SkillIdentity,
    pub size: usize,
    pub triggers: Vec<String>,
    pub requires_capabilities: Vec<String>,
    pub related_skills: Vec<String>,
    pub risk_domains: Vec<String>,
    pub owned_tools: Vec<String>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct LoadEvidence {
    pub id: String,
    pub identity: SkillIdentity,
    pub bytes: usize,
    pub cache_hit: bool,
    pub loaded_at: String,
}

#[derive(Debug, Clone, Copy)]
struct BuiltinSkillSpec {
    id: &'static str,
    description: &'static str,
    content: &'static str,
    triggers: &'static [&'static str],
    requires_capabilities: &'static [&'static str],
    related_skills: &'static [&'static str],
    risk_domains: &'static [&'static str],
    owned_tools: &'static [&'static str],
}

const BUILTIN_SKILLS: [BuiltinSkillSpec; 10] = [
    BuiltinSkillSpec {
        id: "workstation-control",
        description: "Control live Herdr workspaces, panes, agents, incremental state, and native methods.",
        content: WORKSTATION_CONTROL,
        triggers: &[
            "workspace",
            "pane",
            "agent state",
            "native method",
            "reconnect",
            "continue prior work",
            "resume conversation",
            "handoff",
            "continuity",
        ],
        requires_capabilities: &["herdr socket"],
        related_skills: &["agent-dispatch", "development-orchestration"],
        risk_domains: &["control-target"],
        owned_tools: &[
            "herdr_methods",
            "herdr_inspect",
            "herdr_call",
            "herdr_since",
        ],
    },
    BuiltinSkillSpec {
        id: "files-search",
        description: "READ ONLY: read, list, search, and inspect images inside managed project roots. Use herdr_fs_read for source reads; this skill owns no file-creation tool.",
        content: FILES_SEARCH,
        triggers: &["read file", "list files", "search", "grep", "image"],
        requires_capabilities: &["managed project root"],
        related_skills: &["files-mutation", "git-repository"],
        risk_domains: &[],
        owned_tools: &[
            "herdr_fs_read",
            "herdr_fs_list",
            "herdr_fs_grep",
            "herdr_fs_image",
        ],
    },
    BuiltinSkillSpec {
        id: "files-mutation",
        description: "Edit managed project files with exact replacements, full rewrites, or bounded patches. Prefer exact replacement for a known local change and keep each mutation scoped to one coherent change.",
        content: FILES_MUTATION,
        triggers: &["edit", "write", "patch", "modify files"],
        requires_capabilities: &["managed project root", "mutation gate"],
        related_skills: &[
            "files-search",
            "git-repository",
            "development-orchestration",
        ],
        risk_domains: &["filesystem-mutation"],
        owned_tools: &["herdr_fs_edit", "herdr_fs_write", "herdr_fs_patch"],
    },
    BuiltinSkillSpec {
        id: "git-repository",
        description: "Read deterministic Git facts and manage branch/worktree lifecycle evidence.",
        content: GIT_REPOSITORY,
        triggers: &[
            "git", "diff", "status", "branch", "worktree", "rebase", "merge",
        ],
        requires_capabilities: &["git repository"],
        related_skills: &["development-orchestration"],
        risk_domains: &["repository-mutation"],
        owned_tools: &["herdr_git"],
    },
    BuiltinSkillSpec {
        id: "execution",
        description: "Run bounded commands and start/resume/stop durable execution sessions.",
        content: EXECUTION,
        triggers: &[
            "command",
            "test",
            "build",
            "process",
            "long task",
            "session",
        ],
        requires_capabilities: &["shell execution"],
        related_skills: &["development-orchestration"],
        risk_domains: &["process-mutation"],
        owned_tools: &[
            "herdr_exec",
            "herdr_exec_start",
            "herdr_exec_read",
            "herdr_exec_kill",
        ],
    },
    BuiltinSkillSpec {
        id: "agent-dispatch",
        description: "Submit concise local-agent tasks from live capability facts with explicit ownership, idempotency, and result verification.",
        content: AGENT_DISPATCH,
        triggers: &[
            "delegate",
            "coding agent",
            "review",
            "parallel implementation",
            "audit",
        ],
        requires_capabilities: &["live agent state"],
        related_skills: &["workstation-control", "development-orchestration"],
        risk_domains: &["agent-mutation"],
        owned_tools: &["herdr_prompt"],
    },
    BuiltinSkillSpec {
        id: "development-orchestration",
        description: "Compose serial and parallel development lanes with explicit ownership and validation.",
        content: DEVELOPMENT_ORCHESTRATION,
        triggers: &[
            "multi-line development",
            "parallel development",
            "worktree lane",
            "orchestration",
        ],
        requires_capabilities: &[],
        related_skills: &[
            "workstation-control",
            "files-mutation",
            "git-repository",
            "execution",
            "agent-dispatch",
            "engineering-robustness",
        ],
        risk_domains: &["cross-lane-mutation"],
        owned_tools: &[],
    },
    BuiltinSkillSpec {
        id: "engineering-robustness",
        description: "Design and verify maintainable AI-generated code with regression-first bug fixes, silent-wrongness tests, layered delivery evidence, and minimal product state.",
        content: ENGINEERING_ROBUSTNESS,
        triggers: &[
            "bug fix",
            "regression",
            "robustness",
            "reliability",
            "self-test",
            "refactor",
            "release",
            "race",
            "stale state",
        ],
        requires_capabilities: &[],
        related_skills: &["development-orchestration", "execution", "git-repository"],
        risk_domains: &[],
        owned_tools: &[],
    },
    BuiltinSkillSpec {
        id: "requirements-grilling",
        description: "Interrogate material unresolved requirements one decision at a time, after grounding device/workspace/history and independently retrieving discoverable facts.",
        content: REQUIREMENTS_GRILLING,
        triggers: &[
            "unclear requirements",
            "ambiguous scope",
            "design decision",
            "requirements interview",
            "requirements grill",
            "stress-test plan",
        ],
        requires_capabilities: &[],
        related_skills: &["workstation-control", "development-orchestration"],
        risk_domains: &[],
        owned_tools: &[],
    },
    BuiltinSkillSpec {
        id: "browser-adapter-author",
        description: "Teach Herdr a website by exploring it with BrowserPage and persisting the verified workflow as an ordinary project-local Skill.",
        content: BROWSER_ADAPTER_AUTHOR,
        triggers: &[
            "generic web",
            "teach herdr this website",
            "browser adapter",
            "site adapter",
            "site automation",
            "browserpage",
            "adapter drift",
        ],
        requires_capabilities: &["consented browser endpoint", "live origin permission"],
        related_skills: &["workstation-control", "files-mutation"],
        risk_domains: &["browser-mutation"],
        owned_tools: &[],
    },
];

#[derive(Debug, Clone)]
struct CachedSkill {
    content: Arc<str>,
}

#[derive(Debug, Default)]
pub struct ProgressiveSkillService {
    cache: Mutex<HashMap<SkillIdentity, CachedSkill>>,
}

impl ProgressiveSkillService {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enabled_from_env() -> bool {
        std::env::var("HERDR_MCP_PROGRESSIVE_SKILLS")
            .ok()
            .is_some_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "on" | "progressive"
                )
            })
    }

    pub fn catalog(&self) -> Vec<SkillDescriptor> {
        BUILTIN_SKILLS.iter().map(descriptor).collect()
    }

    /// Resolve precedence-merged builtin + local entries (metadata only), with
    /// an optional live snapshot used to route a protected project scope.
    ///
    /// Project-local discovery touches the project checkout. On macOS a project
    /// root under Documents/Desktop/Downloads is privacy-protected, and the
    /// rotating runtime must not become the TCC responsible client for it. When
    /// a live snapshot is supplied and the project root needs the protected
    /// transport, the project scope is enumerated and read through the existing
    /// stable TCC broker. Every other case keeps the direct filesystem path:
    /// non-macOS targets, unprotected roots, and the user-global scope.
    ///
    /// Precedence stays builtin > project > user, and canonical/symlink
    /// confinement plus the byte/count bounds are enforced by the broker's own
    /// `fs_list`/`fs_read` gates.
    fn effective_entries_with_snapshot(
        &self,
        project_root: Option<&Path>,
        snapshot: Option<&Value>,
    ) -> Vec<LocalEntry> {
        let mut entries = Vec::with_capacity(BUILTIN_SKILLS.len() + 8);
        let mut seen = BTreeSet::new();
        for spec in BUILTIN_SKILLS.iter() {
            seen.insert(spec.id.to_owned());
            entries.push(LocalEntry::from_builtin(spec));
        }

        // Project scope next, so it wins over a same-id user skill.
        let home = local_skills::home_dir().unwrap_or_default();
        if let Some(root) = project_root {
            // Decide transport from the raw lexical root FIRST. On macOS this
            // is a pure lexical check for a root already under
            // Documents/Desktop/Downloads, so it never becomes a protected
            // filesystem touch and cannot hang. A protected root must not be
            // canonicalized, listed or read directly at all.
            let protected = project_needs_stable_broker(root);
            let project_entries = if protected {
                // Fail closed: only the stable broker may serve a protected
                // root, and a broker failure yields no project scope rather
                // than a TCC hang or a direct fallback.
                snapshot
                    .and_then(|snapshot| Self::protected_project_entries(root, snapshot))
                    .unwrap_or_default()
            } else {
                std::fs::canonicalize(root)
                    .ok()
                    .map(|canon| local_skills::LocalSkillRegistry::discover_project(&canon))
                    .unwrap_or_default()
                    .iter()
                    .filter_map(Self::entry_from_file)
                    .collect()
            };
            for entry in project_entries {
                if seen.insert(entry.descriptor.id.clone()) {
                    entries.push(entry);
                }
            }
        }

        // User scope last; it never overrides builtin or project ids.
        let discovery = local_skills::LocalSkillRegistry::discover(None, &home);
        for file in discovery.user {
            if !seen.insert(file.id.clone()) {
                continue;
            }
            if let Some(entry) = Self::entry_from_file(&file) {
                entries.push(entry);
            }
        }
        entries
    }

    /// Enumerate `<project_root>/.agents/skills/*/SKILL.md` through the existing
    /// stable TCC broker, returning full entries so the content is read through
    /// the broker too.
    ///
    /// Returns `None` when the broker cannot prove or serve the protected path,
    /// so the caller fails closed instead of reading it directly. The scope is
    /// only accepted when the broker reports that its managed root governs the
    /// requested skills base exactly, and the reported root — not the caller's
    /// raw string — becomes the `project:<root>` source identity.
    #[cfg(target_os = "macos")]
    fn protected_project_entries(project_root: &Path, snapshot: &Value) -> Option<Vec<LocalEntry>> {
        let requested_base = project_root.join(".agents/skills");
        // The broker validates this exact path against its managed roots and
        // canonical/symlink confinement. An absent base, a non-directory, an
        // unmanaged root, or a truncated listing fails closed.
        let listed = crate::tcc_broker::fs_list_via_stable_broker(
            snapshot,
            &requested_base,
            // Enumerate every entry the wire allows; accepted skills are capped
            // separately below, so irrelevant files in the directory cannot
            // fail the scope closed.
            crate::fs_tools::LIST_MAX_ENTRIES,
        )
        .ok()?;
        if listed.get("ok").and_then(Value::as_bool) != Some(true)
            || listed.get("truncated").and_then(Value::as_bool) == Some(true)
        {
            return None;
        }
        // The broker reports the managed root it validated against and the
        // resolved path it served. Require the served path to be exactly the
        // requested skills base directly under that root, so validation against
        // any other managed root (or a different depth of this one) cannot
        // authorize the scope.
        let scope_root = listed.get("root").and_then(Value::as_str)?;
        let served_base = listed.get("path").and_then(Value::as_str)?;
        if !same_path(served_base, Path::new(scope_root).join(".agents/skills")) {
            return None;
        }
        // Identity follows the broker's authoritative root.
        let identity = format!("project:{scope_root}");
        let base = PathBuf::from(served_base);
        let mut out = Vec::new();
        for entry in listed.get("entries").and_then(Value::as_array)? {
            if out.len() >= local_skills::MAX_LOCAL_SKILLS_PER_SCOPE {
                break;
            }
            // Directory and symlink entries are both candidates: a legitimate
            // in-scope symlinked skill directory must stay supported, and the
            // `fs_read` below is authoritative for canonical confinement.
            let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
            if kind != "dir" && kind != "symlink" {
                continue;
            }
            let Some(id) = entry.get("name").and_then(Value::as_str) else {
                continue;
            };
            if id.is_empty() {
                continue;
            }
            for candidate in ["SKILL.md", "skill.md"] {
                let skill_path = base.join(id).join(candidate);
                let Some(content) = Self::read_protected_skill(snapshot, &skill_path, scope_root)
                else {
                    continue;
                };
                if let Some(entry) = Self::entry_from_content(id, &identity, &content) {
                    out.push(entry);
                }
                break;
            }
        }
        Some(out)
    }

    #[cfg(not(target_os = "macos"))]
    fn protected_project_entries(
        _project_root: &Path,
        _snapshot: &Value,
    ) -> Option<Vec<LocalEntry>> {
        None
    }

    /// Read one protected `SKILL.md` exactly, or not at all.
    ///
    /// `fs_read` is line-windowed with a fixed byte budget, so normal
    /// multi-line Skill files are reconstructed with bounded pagination using
    /// `next_start_line`. Any window that fails, is truncated without advancing,
    /// reports a different managed root, or would exceed the Local Skill byte
    /// ceiling yields `None` — a partial or empty body is never returned and
    /// never digested.
    #[cfg(target_os = "macos")]
    fn read_protected_skill(snapshot: &Value, path: &Path, scope_root: &str) -> Option<String> {
        // Bound the number of windows so a pathological file cannot loop.
        let mut windows = 0usize;
        let mut start_line = 1usize;
        let mut content = String::new();
        loop {
            windows += 1;
            if windows > PROTECTED_SKILL_MAX_WINDOWS {
                return None;
            }
            // Each request must be a valid inclusive line window, so the end
            // line follows the current start instead of being pinned at a
            // constant that would become < start_line after 100k lines.
            let end_line = start_line.saturating_add(ProtectedWindow::WINDOW_LINES - 1);
            let window = crate::tcc_broker::fs_read_window_via_stable_broker(
                snapshot,
                path,
                start_line,
                end_line,
                PROTECTED_SKILL_WINDOW_BYTES,
            )
            .ok()?;
            match ProtectedWindow::accept(&window, scope_root, start_line, &mut content) {
                // The final window's own text is already folded in above.
                ProtectedWindowOutcome::Complete => return Some(content),
                // A window that fails, is served from another managed root, is
                // truncated without advancing, or overflows the Skill ceiling
                // fails closed: partial or empty content is never returned.
                ProtectedWindowOutcome::Reject => return None,
                ProtectedWindowOutcome::More { next_start_line } => {
                    start_line = next_start_line;
                }
            }
        }
    }

    fn entry_from_file(file: &LocalSkillFile) -> Option<LocalEntry> {
        let content = read_file_bounded(&file.path)?;
        Self::entry_from_content(&file.id, &file.scope_identity, &content)
    }

    /// Build one local entry from already-obtained complete content. Shared by
    /// the direct file path and the stable-broker protected path so identity,
    /// digest, size and frontmatter handling stay byte-for-byte identical.
    fn entry_from_content(id: &str, scope_identity: &str, content: &str) -> Option<LocalEntry> {
        if content.len() > local_skills::MAX_LOCAL_SKILL_BYTES {
            return None;
        }
        let fm = parse_frontmatter(content);
        // Digest the exact raw bytes that load() will verify, mirroring the
        // builtin trim-for-metadata convention but kept internally consistent.
        let body = content.trim();
        let digest = Digest::from_content(body);
        let size = body.len();
        let name = fm.name.clone().unwrap_or_else(|| id.to_owned());
        let description = fm.description.clone().unwrap_or_default();
        let version = fm.version;
        let descriptor = SkillDescriptor {
            id: id.to_owned(),
            name,
            description,
            identity: SkillIdentity {
                source_identity: scope_identity.to_owned(),
                uri: format!("skill://local/{id}"),
                digest,
                version,
            },
            size,
            triggers: Vec::new(),
            requires_capabilities: Vec::new(),
            related_skills: Vec::new(),
            risk_domains: Vec::new(),
            owned_tools: Vec::new(),
        };
        // load_verified() digests the exact trimmed bytes it receives, so the
        // cached body is the same trimmed slice used for the identity digest.
        let content = Arc::from(body);
        Some(LocalEntry {
            descriptor,
            content,
        })
    }

    pub fn bootstrap(&self, snapshot: &Value) -> Value {
        let inventory = RuntimePaths::discover()
            .ok()
            .and_then(|paths| CapabilityInventoryStore::load_existing(&paths.config_dir).ok())
            .unwrap_or_default();
        self.bootstrap_with_inventory(snapshot, &inventory)
    }

    fn bootstrap_with_inventory(
        &self,
        snapshot: &Value,
        inventory: &[AgentCapabilityRecord],
    ) -> Value {
        let global_content = GLOBAL_AGENTS.trim();
        let global_digest = Digest::from_content(global_content);
        let catalog = self.catalog();
        let content = format!(
            "{}\n\n## Progressive load contract\n\nUse the compact `catalog` field to select policy modules. Load all required domains in one call:\n\n```text\nherdr_call(method=\"{}\", params={{\"ids\":[\"files-search\",\"git-repository\"]}})\n```\n\nFor non-trivial task planning, `herdr_call(method=\"{}\", ...)` returns evidence-backed direct/delegation/parallelism advice without choosing or starting an Agent. Loaded text is sticky in the current context while source identity and digest are unchanged. A new user turn does not reload it. Revalidate sticky ids with `expected_digests` plus `omit_unchanged: true` so unchanged bodies are not returned again. Refresh live worker/pane/runtime facts through inspect/since.",
            global_content, LOCAL_LOAD_METHOD, PLANNING_ADVISE_METHOD
        );
        json!({
            "ok": true,
            "mode": "progressive",
            "content": content,
            "global_policy": {
                "logical_name": "AGENTS.md",
                "source_identity": BUILTIN_SOURCE_IDENTITY,
                "uri": GLOBAL_POLICY_URI,
                "digest": global_digest.as_str(),
                "bytes": global_content.len(),
            },
            "catalog": catalog.iter().map(bootstrap_descriptor_json).collect::<Vec<_>>(),
            "load": {
                "method": LOCAL_LOAD_METHOD,
                "params": {
                    "ids": "required array<string>, batched, first-request order preserved",
                    "expected_digests": "optional object keyed by skill id; mismatch fails closed",
                    "omit_unchanged": "optional boolean; default false; a matching expected_digests entry returns unchanged=true without content",
                    "project_root": "optional string; enables deterministic project-local .agents/skills resolution"
                },
                "sticky": "conversation/task-context until source identity or digest changes, new capability domain, handoff, or explicit refresh",
                "authorization": "none"
            },
            "planning_advice": {
                "method": PLANNING_ADVISE_METHOD,
                "decision_owner": "web_planner",
                "effect": "read_only_advice",
                "params": {
                    "deterministic_tool": "optional non-empty string",
                    "project_root": "optional non-empty string",
                    "explicit_target": "optional non-empty agent id/kind/pane id",
                    "requires_code_edit": "optional boolean",
                    "requires_shell": "optional boolean",
                    "requires_vision": "optional boolean",
                    "minimum_reasoning_tier": "optional integer 0..255",
                    "destructive_production_mutation": "optional boolean",
                    "delegates_other_workers": "optional boolean",
                    "supervisor": "optional boolean; true only when the planner designates this task's agent as the one supervisor allowed to re-dispatch workers (workers never re-dispatch; dispatch depth and self-loop limits are enforced by the runtime guards)",
                    "independent_units": "optional integer 1..64; omitted means task independence is unknown",
                    "ownership_isolated": "optional boolean",
                    "shared_runtime_state": "optional boolean"
                }
            },
            "orchestration_consumption": parent_orchestration_consumption(),
            "github_status": {
                "method": GITHUB_STATUS_METHOD,
                "effect": "read_only_fresh_status",
                "source": "local authenticated gh API; bypasses connector cache",
                "params": {
                    "project_root": "required managed git project/worktree root",
                    "pr_number": "optional positive integer; omit for repository Auto-merge state only",
                    "previous_fingerprint": "optional fingerprint from the prior call; unchanged state returns a compact changed=false response",
                    "wait_ms": "optional 1..20000; requires previous_fingerprint and combines planner waiting plus one fresh GitHub status probe into a single bounded call"
                }
            },
            "cleanup_preview": {
                "method": CLEANUP_PREVIEW_METHOD,
                "effect": "read_only_fail_closed_reclaim_preview",
                "source": "local Git + live Herdr resource snapshot + local authenticated GitHub API",
                "params": {
                    "project_root": "required managed git project/worktree root",
                    "target_ref": "optional integration target; defaults to origin/main"
                },
                "safety": "never fetches, prunes, closes, deletes, or mutates; safe_to_delete requires fresh target/GitHub evidence, clean/reachable Git state, no open PR reference, and no live Herdr resource blockers"
            },
            "request_budget": {
                "goal": "minimize Edge/Worker round trips without weakening mutation safety or verification",
                "default_strategy": "coalesce logical work into the fewest high-value supported calls",
                "planning_gate": "before the first remote call, derive the next dependency-aware call wave from facts already known",
                "call_admission": [
                    "obtain evidence that can change the next decision",
                    "execute work whose arguments and safety boundary are already known",
                    "verify a falsifiable acceptance boundary"
                ],
                "default_shape": "baseline -> independent read wave -> execution bundle -> verification wave -> event/delta follow-up only when change is expected",
                "rules": [
                    "treat herdr_inspect as an aggregate baseline for runtime, workspace, pane, Agent, project-root, and dirty-state facts; do not immediately rebuild those same views with separate list/status calls",
                    "load herdr_skill only when detailed operating policy or Agent control is needed; unless native Herdr CLI semantics matter, request include_native_reference=false",
                    "group independent reads into one dependency-aware wave instead of serial call/replan loops",
                    "when deterministic shell/Git arguments are already known and share one safety boundary, execute them in one bounded herdr_exec and perform intermediate local checks inside that call instead of returning to the model after every command",
                    "load multiple required Skill ids in one herdr_mcp.skill.load call and keep unchanged Skill content sticky",
                    "reuse github.status previous_fingerprint and exec_read next_offset; unchanged state and already-read output are not fetched again",
                    "for active GitHub CI monitoring, prefer github.status with previous_fingerprint plus wait_ms=20000 over a separate planner sleep followed by a status call or gh run watch; after the bounded local wait it performs one fresh probe and unchanged state returns compact changed=false",
                    "prefer summary private methods such as cleanup.preview over rebuilding the same view with many MCP calls",
                    "start long work once and read only deltas when completion or actionable progress could plausibly have changed; do not poll idle state or emit planner heartbeats",
                    "re-plan only when a result changes later arguments or safety, a human action is required, or mutation delivery is uncertain",
                    "use protocol/server-side batching only when live capabilities advertise it; never simulate unsafe mutation batching"
                ],
                "capability_source": "live runtime context is authoritative for JSON-RPC batch, multi-operation arguments, and concurrency"
            },
            "capability_snapshot": capability_summary_with_inventory(snapshot, inventory),
            "planning_context": planning_context_with_inventory(snapshot, inventory),
            "bytes": content.len(),
        })
    }

    pub fn local_call(&self, method: &str, params: &Value, snapshot: &Value) -> Option<Value> {
        if !method.starts_with("herdr_mcp.") {
            return None;
        }
        Some(match method {
            LOCAL_LIST_METHOD => self.list_method(params, snapshot),
            LOCAL_DESCRIBE_METHOD => self.describe_method(params, snapshot),
            LOCAL_LOAD_METHOD => self.load_method(params, snapshot),
            PLANNING_ADVISE_METHOD => self.planning_advise_method(params, snapshot),
            GITHUB_STATUS_METHOD => crate::github_status::status(params, snapshot),
            CLEANUP_PREVIEW_METHOD => crate::cleanup_preview::preview(params, snapshot),
            TEXT_READ_METHOD => crate::text_transfer::read(params),
            TEXT_WRITE_METHOD => crate::text_transfer::fenced_route_required(),
            _ => json!({
                "ok": false,
                "code": "unknown_local_method",
                "method": method,
                "message": "unknown herdr-mcp local method; request was not forwarded to the Herdr socket",
            }),
        })
    }

    fn planning_advise_method(&self, params: &Value, snapshot: &Value) -> Value {
        let inventory = RuntimePaths::discover()
            .ok()
            .and_then(|paths| CapabilityInventoryStore::load_existing(&paths.config_dir).ok())
            .unwrap_or_default();
        self.planning_advise_method_with_inventory(params, snapshot, &inventory)
    }

    fn planning_advise_method_with_inventory(
        &self,
        params: &Value,
        snapshot: &Value,
        inventory: &[AgentCapabilityRecord],
    ) -> Value {
        const KEYS: &[&str] = &[
            "deterministic_tool",
            "project_root",
            "explicit_target",
            "requires_code_edit",
            "requires_shell",
            "requires_vision",
            "minimum_reasoning_tier",
            "destructive_production_mutation",
            "delegates_other_workers",
            "supervisor",
            "independent_units",
            "ownership_isolated",
            "shared_runtime_state",
        ];
        if let Err(error) = validate_object_keys(params, KEYS) {
            return error;
        }
        let task = match task_profile_from_params(params) {
            Ok(task) => task,
            Err(error) => return error,
        };
        let visibility = AgentVisibility::from_env();
        let capabilities = project_capabilities_with_inventory(snapshot, &visibility, inventory);
        let advice = advise_dispatch(&task, &capabilities);
        let startable_candidates =
            startable_candidates_json(inventory, &visibility, snapshot, &task);
        let agent_lifecycle = agent_lifecycle_json(&advice, &startable_candidates);
        let planner_supplied_requirements = [
            "requires_code_edit",
            "requires_shell",
            "requires_vision",
            "destructive_production_mutation",
            "delegates_other_workers",
            "shared_runtime_state",
        ]
        .into_iter()
        .filter(|key| params.get(*key).is_some_and(|value| !value.is_null()))
        .map(|key| json!(key))
        .collect::<Vec<_>>();
        let determinism = json!({
            "advice_basis": "planner_supplied_requirements",
            "planner_supplied_requirements": planner_supplied_requirements,
            "zero_candidates_blocks_execution": false,
            "authority": "deterministic gates remain authoritative",
            "note": "planning advice and zero compatible candidates never block direct execution or create a human boundary"
        });
        json!({
            "ok": true,
            "decision_owner": "web_planner",
            "planning_policy": {
                "read_only": true,
                "advisory_only": true,
            },
            "advice": dispatch_advice_json(&advice),
            "context_resolution": {
                "level": "required_before_prior_or_ambiguous_project_discussion",
                "order": ["device", "project_workspace", "continuity_history", "live_git_runtime", "requirements_planning"],
                "detail_skill": "workstation-control"
            },
            "orchestration_policy": {
                "detail_skill": "development-orchestration",
                "levels": {
                    "minimum_entities": "required",
                    "parallelism": "advisory",
                    "progress_control": "required_when_delegated_or_long_running",
                    "cross_audit": "required_for_multi_lane_mutation; conditional_for_single_lane",
                    "verification": "required_for_mutation",
                    "reclamation": "required_for_planner_created_resources"
                },
                "parallelism": {
                    "worth_considering": advice.parallelism.worth_considering,
                    "max_useful_lanes": advice.parallelism.max_useful_lanes
                },
                "consumption": parent_orchestration_consumption()
            },
            "requirements_resolution": {
                "level": "conditional_on_material_ambiguity",
                "detail_skill": "requirements-grilling",
                "question_mode": "one_at_a_time"
            },
            "startable_candidates": startable_candidates,
            "agent_lifecycle": agent_lifecycle,
            "determinism": determinism,
            "resource_context": resource_context_json(snapshot),
            "refresh": {
                "live": "herdr_inspect/herdr_since",
                "capabilities": "herdr-mcp scan --probe",
            },
        })
    }

    fn list_method(&self, params: &Value, snapshot: &Value) -> Value {
        if let Err(error) = validate_object_keys(params, &["project_root"]) {
            return error;
        }
        let project_root = match optional_project_root(params) {
            Ok(value) => value,
            Err(error) => return error,
        };
        let catalog = self
            .effective_entries_with_snapshot(project_root.as_deref(), Some(snapshot))
            .into_iter()
            .map(|entry| entry.descriptor)
            .collect::<Vec<_>>();
        json!({
            "ok": true,
            "skills": catalog.iter().map(descriptor_json).collect::<Vec<_>>(),
            "count": catalog.len(),
            "loaded": false,
        })
    }

    fn describe_method(&self, params: &Value, snapshot: &Value) -> Value {
        if let Err(error) = validate_object_keys(params, &["id", "project_root"]) {
            return error;
        }
        let Some(id) = params.get("id").and_then(Value::as_str) else {
            return invalid_params("id must be a non-empty string");
        };
        if id.trim().is_empty() {
            return invalid_params("id must be a non-empty string");
        }
        let project_root = match optional_project_root(params) {
            Ok(value) => value,
            Err(error) => return error,
        };
        match self
            .effective_entries_with_snapshot(project_root.as_deref(), Some(snapshot))
            .into_iter()
            .map(|entry| entry.descriptor)
            .find(|item| item.id == id)
        {
            Some(item) => json!({"ok": true, "skill": descriptor_json(&item), "loaded": false}),
            None => json!({"ok": false, "code": "unknown_skill", "id": id}),
        }
    }

    fn load_method(&self, params: &Value, snapshot: &Value) -> Value {
        if let Err(error) = validate_object_keys(
            params,
            &["ids", "expected_digests", "project_root", "omit_unchanged"],
        ) {
            return error;
        }
        let Some(ids) = params.get("ids").and_then(Value::as_array) else {
            return invalid_params("ids must be a non-empty array of skill ids");
        };
        if ids.is_empty() || ids.len() > 16 {
            return invalid_params("ids must contain between 1 and 16 skill ids");
        }
        let expected = match params.get("expected_digests") {
            None | Some(Value::Null) => None,
            Some(Value::Object(value)) => Some(value),
            Some(_) => return invalid_params("expected_digests must be an object when provided"),
        };
        let omit_unchanged = match params.get("omit_unchanged") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => return invalid_params("omit_unchanged must be a boolean when provided"),
        };
        let project_root = match optional_project_root(params) {
            Ok(value) => value,
            Err(error) => return error,
        };

        let mut requested = Vec::new();
        let mut seen = BTreeSet::new();
        for value in ids {
            let Some(id) = value.as_str() else {
                return invalid_params("every ids entry must be a string");
            };
            if id.trim().is_empty() {
                return invalid_params("every ids entry must be non-empty");
            }
            if seen.insert(id.to_owned()) {
                requested.push(id.to_owned());
            }
        }

        let entries = self.effective_entries_with_snapshot(project_root.as_deref(), Some(snapshot));
        let mut loaded = Vec::with_capacity(requested.len());
        for id in requested {
            let Some(entry) = entries.iter().find(|entry| entry.descriptor.id == id) else {
                return json!({"ok": false, "code": "unknown_skill", "id": id});
            };
            let descriptor = &entry.descriptor;
            let expected_digest = expected
                .and_then(|map| map.get(&id))
                .and_then(Value::as_str);
            if let Some(expected_digest) = expected_digest
                && expected_digest != descriptor.identity.digest.as_str()
            {
                return json!({
                    "ok": false,
                    "code": "skill_digest_mismatch",
                    "id": id,
                    "expected_digest": expected_digest,
                    "actual_digest": descriptor.identity.digest.as_str(),
                });
            }
            let unchanged = omit_unchanged && expected_digest.is_some();
            let content = entry.content.clone();
            let (content, cache_hit) = match self.load_verified(&descriptor.identity, &content) {
                Ok(value) => value,
                Err(message) => {
                    return json!({
                        "ok": false,
                        "code": "skill_digest_mismatch",
                        "id": id,
                        "message": message,
                    });
                }
            };
            let evidence = LoadEvidence {
                id: descriptor.id.clone(),
                identity: descriptor.identity.clone(),
                bytes: content.len(),
                cache_hit,
                loaded_at: now_rfc3339(),
            };
            let mut item = load_evidence_json(&evidence);
            let object = item
                .as_object_mut()
                .expect("load evidence must be an object");
            if unchanged {
                object.insert("unchanged".to_owned(), json!(true));
            } else {
                object.insert("content".to_owned(), json!(content.as_ref()));
            }
            loaded.push(item);
        }
        json!({
            "ok": true,
            "skills": loaded,
            "count": loaded.len(),
            "authorization": "none",
            "loaded_at": now_rfc3339(),
        })
    }

    fn load_verified(
        &self,
        identity: &SkillIdentity,
        content: &str,
    ) -> Result<(Arc<str>, bool), String> {
        let actual = Digest::from_content(content);
        if actual != identity.digest {
            return Err(format!(
                "digest mismatch for {}: expected {} actual {}",
                identity.uri, identity.digest, actual
            ));
        }
        let mut cache = self
            .cache
            .lock()
            .map_err(|_| "skill cache lock poisoned".to_owned())?;
        if let Some(cached) = cache.get(identity) {
            return Ok((Arc::clone(&cached.content), true));
        }
        let content: Arc<str> = Arc::from(content);
        cache.insert(
            identity.clone(),
            CachedSkill {
                content: Arc::clone(&content),
            },
        );
        Ok((content, false))
    }

    #[cfg(test)]
    fn cache_len(&self) -> usize {
        self.cache.lock().map(|cache| cache.len()).unwrap_or(0)
    }
}

/// `builtin_content` is the frozen spec body; `file` entries carry the body
/// captured at discovery so discovery stays metadata-only while `load` is a
/// cheap in-memory read of the SAME bounded file bytes (digest-verified).
#[derive(Debug, Clone)]
struct LocalEntry {
    descriptor: SkillDescriptor,
    content: Arc<str>,
}

impl LocalEntry {
    fn from_builtin(spec: &BuiltinSkillSpec) -> Self {
        Self {
            descriptor: descriptor(spec),
            content: Arc::from(spec.content.trim()),
        }
    }
}

fn descriptor(spec: &BuiltinSkillSpec) -> SkillDescriptor {
    let content = spec.content.trim();
    SkillDescriptor {
        id: spec.id.to_owned(),
        name: spec.id.to_owned(),
        description: spec.description.to_owned(),
        identity: SkillIdentity {
            source_identity: BUILTIN_SOURCE_IDENTITY.to_owned(),
            uri: format!("skill://herdr-mcp/{}", spec.id),
            digest: Digest::from_content(content),
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        },
        size: content.len(),
        triggers: strings(spec.triggers),
        requires_capabilities: strings(spec.requires_capabilities),
        related_skills: strings(spec.related_skills),
        risk_domains: strings(spec.risk_domains),
        owned_tools: strings(spec.owned_tools),
    }
}

/// Whether project-local discovery/load must be served by the stable TCC broker
/// instead of direct filesystem access for this project root.
///
/// This is evaluated on the caller's raw root. For a lexical path already under
/// macOS Documents/Desktop/Downloads the underlying check is purely lexical, so
/// deciding transport never itself becomes a protected filesystem touch. It is
/// a no-op (always `false`) off macOS.
fn project_needs_stable_broker(project_root: &Path) -> bool {
    crate::macos_permissions::project_path_needs_protected_transport(project_root)
}

/// Whether two path spellings denote the same location, compared lexically over
/// components after dropping a trailing separator. Never touches the filesystem.
#[cfg(target_os = "macos")]
fn same_path(left: &str, right: PathBuf) -> bool {
    let left = PathBuf::from(left);
    let normalize = |path: &Path| -> Vec<std::ffi::OsString> {
        path.components()
            .filter(|component| !matches!(component, std::path::Component::CurDir))
            .map(|component| component.as_os_str().to_owned())
            .collect()
    };
    normalize(&left) == normalize(&right)
}

/// Decision for one `fs_read` window of a protected Skill file.
#[cfg(target_os = "macos")]
enum ProtectedWindowOutcome {
    /// The file ended: the accumulated content is now complete and exact.
    Complete,
    /// Another window is required at `next_start_line`.
    More { next_start_line: usize },
    /// The window cannot be used; callers must fail closed.
    Reject,
}

#[cfg(target_os = "macos")]
struct ProtectedWindow;

#[cfg(target_os = "macos")]
impl ProtectedWindow {
    /// Line window size requested per broker call (1-based, inclusive).
    const WINDOW_LINES: usize = 100_000;

    /// Fold one `fs_read` result into `content`, keeping only decisive facts.
    ///
    /// The wire reports the managed `root` it validated against; a window from
    /// any other root, a failed window, missing content, or a truncation that
    /// cannot advance (`delivered == 0`, as when one line exceeds the byte
    /// budget) is rejected. The window's own text is always appended before
    /// completing, and the accumulated body is refused once it exceeds the
    /// Local Skill ceiling, so partial or empty content is never surfaced.
    fn accept(
        window: &Value,
        scope_root: &str,
        current_start_line: usize,
        content: &mut String,
    ) -> ProtectedWindowOutcome {
        if window.get("ok").and_then(Value::as_bool) != Some(true) {
            return ProtectedWindowOutcome::Reject;
        }
        if window.get("root").and_then(Value::as_str) != Some(scope_root) {
            return ProtectedWindowOutcome::Reject;
        }
        let Some(part) = window.get("content").and_then(Value::as_str) else {
            return ProtectedWindowOutcome::Reject;
        };
        if !content.is_empty() && !part.is_empty() {
            content.push('\n');
        }
        content.push_str(part);
        if content.len() > local_skills::MAX_LOCAL_SKILL_BYTES {
            return ProtectedWindowOutcome::Reject;
        }
        // The wire contract requires `truncated` and `next_start_line` to agree.
        // Only a non-truncated window with no continuation is complete, and only
        // a truncated window with a strictly advancing continuation may
        // continue; any other combination is inconsistent and fails closed
        // rather than digesting a partial body as complete.
        let truncated = window.get("truncated").and_then(Value::as_bool);
        let next = window.get("next_start_line").and_then(Value::as_u64);
        match (truncated, next) {
            (Some(false), None) => ProtectedWindowOutcome::Complete,
            (Some(true), Some(next)) => match usize::try_from(next) {
                // A window that cannot advance past the current start line would
                // loop forever (for example a single line larger than the wire
                // byte budget, where `delivered == 0`). The existing wire cannot
                // express that file, so fail closed instead of looping.
                Ok(next) if next > current_start_line => ProtectedWindowOutcome::More {
                    next_start_line: next,
                },
                _ => ProtectedWindowOutcome::Reject,
            },
            _ => ProtectedWindowOutcome::Reject,
        }
    }
}

fn optional_project_root(params: &Value) -> Result<Option<PathBuf>, Value> {
    match params.get("project_root") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.trim().is_empty() => {
            Ok(Some(PathBuf::from(value.trim())))
        }
        Some(Value::String(_)) => Ok(None),
        Some(_) => Err(invalid_params(
            "project_root must be a string when provided",
        )),
    }
}

fn descriptor_json(item: &SkillDescriptor) -> Value {
    json!({
        "id": item.id,
        "name": item.name,
        "description": item.description,
        "source_identity": item.identity.source_identity,
        "uri": item.identity.uri,
        "digest": item.identity.digest.as_str(),
        "version": item.identity.version,
        "size": item.size,
        "triggers": item.triggers,
        "requires_capabilities": item.requires_capabilities,
        "related_skills": item.related_skills,
        "risk_domains": item.risk_domains,
        "owned_tools": item.owned_tools,
    })
}

fn bootstrap_descriptor_json(item: &SkillDescriptor) -> Value {
    json!({
        "id": item.id,
        "description": item.description,
        "source_identity": item.identity.source_identity,
        "uri": item.identity.uri,
        "digest": item.identity.digest.as_str(),
        "bytes": item.size,
        "owned_tools": item.owned_tools,
    })
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn load_evidence_json(evidence: &LoadEvidence) -> Value {
    json!({
        "id": evidence.id,
        "source_identity": evidence.identity.source_identity,
        "uri": evidence.identity.uri,
        "digest": evidence.identity.digest.as_str(),
        "version": evidence.identity.version,
        "bytes": evidence.bytes,
        "cache_hit": evidence.cache_hit,
        "loaded_at": evidence.loaded_at,
    })
}

fn capability_summary_with_inventory(
    snapshot: &Value,
    inventory: &[AgentCapabilityRecord],
) -> Value {
    let visibility = AgentVisibility::from_env();
    let snapshot = project_capabilities_with_inventory(snapshot, &visibility, inventory);
    let mut status_counts = Map::new();
    for worker in &snapshot.workers {
        let count = status_counts
            .get(&worker.current_status)
            .and_then(Value::as_u64)
            .unwrap_or(0);
        status_counts.insert(worker.current_status.clone(), json!(count + 1));
    }
    let verified = json!({
        "provider_known": snapshot.workers.iter().filter(|worker| worker.provider.is_some()).count(),
        "model_known": snapshot.workers.iter().filter(|worker| worker.model.is_some()).count(),
        "code_edit": snapshot.workers.iter().filter(|worker| worker.supports_code_edit == Some(true)).count(),
        "shell": snapshot.workers.iter().filter(|worker| worker.supports_shell == Some(true)).count(),
        "vision": snapshot.workers.iter().filter(|worker| worker.supports_vision == Some(true)).count(),
        "headless": snapshot.workers.iter().filter(|worker| worker.can_run_headless == Some(true)).count(),
    });
    json!({
        "source": snapshot.source,
        "revision": snapshot.revision,
        "worker_count": snapshot.workers.len(),
        "hidden_workers": snapshot.hidden_workers,
        "status_counts": status_counts,
        "verified_capabilities": verified,
        "detail_refresh": "herdr_inspect/herdr_since",
        "capability_refresh": "herdr-mcp scan --probe",
        "unverified_traits": "unknown; never inferred",
    })
}

fn planning_context_with_inventory(
    raw_snapshot: &Value,
    inventory: &[AgentCapabilityRecord],
) -> Value {
    let visibility = AgentVisibility::from_env();
    let snapshot = project_capabilities_with_inventory(raw_snapshot, &visibility, inventory);
    let shown = snapshot
        .workers
        .iter()
        .take(MAX_PLANNING_WORKERS)
        .map(planning_worker_json)
        .collect::<Vec<_>>();

    json!({
        "decision_owner": "web_planner",
        "delegation": "optional",
        "parallelism": "advisory",
        "workers": {
            "total": snapshot.workers.len(),
            "shown": shown.len(),
            "truncated": snapshot.workers.len() > shown.len(),
            "candidates": shown,
            "unknown_traits": "remain unknown; never infer role, quality, cost, or latency from agent name/kind",
        },
        "resources": resource_context_json(raw_snapshot),
        "refresh": {
            "live": "herdr_inspect/herdr_since",
            "capabilities": "herdr-mcp scan --probe",
        },
    })
}

fn planning_worker_json(worker: &WorkerCapability) -> Value {
    json!({
        "agent_id": worker.agent_id,
        "control_target": worker.pane_id.as_deref().unwrap_or(worker.agent_id.as_str()),
        "kind": worker.kind,
        "provider": worker.provider,
        "provider_source": worker.provider_source,
        "model": worker.model,
        "model_source": worker.model_source,
        "status": worker.current_status,
        "project": worker.current_project,
        "verified": {
            "code_edit": worker.supports_code_edit,
            "shell": worker.supports_shell,
            "vision": worker.supports_vision,
            "headless": worker.can_run_headless,
        },
        "observed_traits": {
            "reasoning_tier": worker.reasoning_tier,
            "latency_tier": worker.latency_tier,
            "cost_tier": worker.cost_tier,
            "context_tier": worker.context_tier,
        },
    })
}

fn task_profile_from_params(params: &Value) -> Result<TaskProfile, Value> {
    Ok(TaskProfile {
        deterministic_tool: optional_nonempty_string(params, "deterministic_tool")?,
        project_root: optional_nonempty_string(params, "project_root")?,
        explicit_target: optional_nonempty_string(params, "explicit_target")?,
        requires_code_edit: optional_bool(params, "requires_code_edit")?,
        requires_shell: optional_bool(params, "requires_shell")?,
        requires_vision: optional_bool(params, "requires_vision")?,
        minimum_reasoning_tier: optional_u8(params, "minimum_reasoning_tier")?,
        destructive_production_mutation: optional_bool(params, "destructive_production_mutation")?,
        delegates_other_workers: optional_bool(params, "delegates_other_workers")?,
        supervisor: optional_bool(params, "supervisor")?,
        independent_units: optional_independent_units(params)?,
        ownership_isolated: optional_bool(params, "ownership_isolated")?,
        shared_runtime_state: optional_bool(params, "shared_runtime_state")?,
    })
}

fn optional_nonempty_string(params: &Value, key: &str) -> Result<Option<String>, Value> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(Some(value.trim().to_owned())),
        Some(Value::String(_)) => Err(invalid_params(&format!(
            "{key} must be non-empty when provided"
        ))),
        Some(_) => Err(invalid_params(&format!(
            "{key} must be a string when provided"
        ))),
    }
}

fn optional_bool(params: &Value, key: &str) -> Result<bool, Value> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(invalid_params(&format!(
            "{key} must be a boolean when provided"
        ))),
    }
}

fn optional_u8(params: &Value, key: &str) -> Result<Option<u8>, Value> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|value| u8::try_from(value).ok())
            .map(Some)
            .ok_or_else(|| invalid_params(&format!("{key} must be an integer from 0 to 255"))),
    }
}

fn optional_independent_units(params: &Value) -> Result<Option<usize>, Value> {
    match params.get("independent_units") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|value| (1..=64).contains(value))
            .map(|value| Some(value as usize))
            .ok_or_else(|| invalid_params("independent_units must be an integer from 1 to 64")),
    }
}

fn dispatch_advice_json(advice: &DispatchAdvice) -> Value {
    let candidates = advice
        .candidates
        .iter()
        .take(MAX_PLANNING_WORKERS)
        .map(|candidate| {
            json!({
                "agent_id": candidate.agent_id,
                "control_target": candidate.control_target,
                "kind": candidate.kind,
                "provider": candidate.provider,
                "provider_source": candidate.provider_source,
                "model": candidate.model,
                "model_source": candidate.model_source,
                "status": candidate.current_status,
                "project": candidate.current_project,
                "workspace_id": candidate.workspace_id,
                "observed_traits": {
                    "reasoning_tier": candidate.reasoning_tier,
                    "latency_tier": candidate.latency_tier,
                    "cost_tier": candidate.cost_tier,
                },
            })
        })
        .collect::<Vec<_>>();
    let rejected = advice
        .rejected
        .iter()
        .take(MAX_PLANNING_WORKERS)
        .map(|rejection| {
            json!({
                "agent_id": rejection.agent_id,
                "reason": rejection.reason,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "direct_tool": advice.direct_tool,
        "explicit_target": advice.explicit_target,
        "delegation_allowed": advice.delegation_allowed,
        "reason": advice.reason,
        "candidate_count": advice.candidates.len(),
        "candidates_shown": candidates.len(),
        "candidates_truncated": advice.candidates.len() > candidates.len(),
        "candidates": candidates,
        "rejection_count": advice.rejected.len(),
        "rejections_shown": rejected.len(),
        "rejections_truncated": advice.rejected.len() > rejected.len(),
        "rejected": rejected,
        "parallelism": {
            "worth_considering": advice.parallelism.worth_considering,
            "max_useful_lanes": advice.parallelism.max_useful_lanes,
            "reason": advice.parallelism.reason,
        },
    })
}

fn startable_candidates_json(
    inventory: &[AgentCapabilityRecord],
    visibility: &AgentVisibility,
    snapshot: &Value,
    task: &TaskProfile,
) -> Value {
    let live_kinds = snapshot
        .get("agents")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|agent| {
            agent
                .get("agent")
                .or_else(|| agent.get("kind"))
                .and_then(Value::as_str)
        })
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    let available = inventory
        .iter()
        .filter(|record| {
            record.available_for_start.as_ref().map(|value| value.value) == Some(true)
                && visibility.is_visible(Some(record.agent.as_str()), Some(record.agent.as_str()))
                && !live_kinds.contains(&record.agent)
        })
        .collect::<Vec<_>>();
    let mut candidates = Vec::new();
    let mut rejected = Vec::new();
    let mut evidence_gap = Vec::new();
    for record in available {
        if let Some(reason) = inactive_candidate_reject_reason(record, task) {
            if reason.ends_with("_not_verified") {
                evidence_gap.push(json!({
                    "kind": record.agent,
                    "reason": reason,
                }));
            }
            rejected.push(json!({"kind": record.agent, "reason": reason}));
        } else {
            candidates.push(record);
        }
    }
    let shown = candidates
        .iter()
        .take(MAX_PLANNING_WORKERS)
        .map(|record| {
            json!({
                "kind": record.agent,
                "status": "not_running",
                "start_kind": record.agent,
                "binary_version": record.binary_version.as_ref().map(|value| value.value.as_str()),
                "provider": record.provider.as_ref().map(|value| value.value.as_str()),
                "model": record.model.as_ref().map(|value| value.value.as_str()),
                "verified": {
                    "code_edit": record.supports_code_edit.as_ref().map(|value| value.value),
                    "shell": record.supports_shell.as_ref().map(|value| value.value),
                    "vision": record.supports_vision.as_ref().map(|value| value.value),
                    "headless": record.can_run_headless.as_ref().map(|value| value.value),
                },
                "observed_traits": {
                    "reasoning_tier": record.reasoning_tier.as_ref().map(|value| value.value),
                    "latency_tier": record.latency_tier.as_ref().map(|value| value.value),
                    "cost_tier": record.cost_tier.as_ref().map(|value| value.value),
                    "context_tier": record.context_tier.as_ref().map(|value| value.value),
                },
                "evidence": {
                    "available_for_start": true,
                    "source": record.available_for_start.as_ref().map(|value| value.source.as_str()),
                    "observed_at_ms": record.observed_at_ms,
                },
            })
        })
        .collect::<Vec<_>>();
    let rejected_total = rejected.len();
    let rejected_shown = rejected
        .into_iter()
        .take(MAX_PLANNING_WORKERS)
        .collect::<Vec<_>>();
    let evidence_gap_shown = evidence_gap
        .iter()
        .take(MAX_PLANNING_WORKERS)
        .cloned()
        .collect::<Vec<_>>();
    json!({
        "available_total": candidates.len() + rejected_total,
        "compatible_total": candidates.len(),
        "shown": shown.len(),
        "truncated": candidates.len() > shown.len(),
        "candidates": shown,
        "rejected_total": rejected_total,
        "rejected_shown": rejected_shown.len(),
        "rejected_truncated": rejected_total > rejected_shown.len(),
        "rejected": rejected_shown,
        "evidence_gap": {
            "present": !evidence_gap.is_empty(),
            "count": evidence_gap.len(),
            "shown": evidence_gap_shown.len(),
            "truncated": evidence_gap.len() > evidence_gap_shown.len(),
            "items": evidence_gap_shown,
            "action": if evidence_gap.is_empty() { Value::Null } else { json!("refresh_capability_evidence") },
            "command": if evidence_gap.is_empty() { Value::Null } else { json!("herdr-mcp scan --probe") },
            "meaning": "unverified capability evidence is not proof that an installed/startable Agent is unavailable"
        },
        "meaning": "installed/startable evidence only; planner decides whether creating a new Agent lane is worth the resource cost",
    })
}

fn agent_lifecycle_json(advice: &DispatchAdvice, startable_candidates: &Value) -> Value {
    if advice.direct_tool.is_some() {
        return json!({
            "state": "direct_tool_available",
            "can_proceed": true,
            "requires_human": false,
            "action": "use_direct_tool",
            "authority": "deterministic"
        });
    }
    if advice.delegation_allowed && !advice.candidates.is_empty() {
        return json!({
            "state": "live_agent_available",
            "can_proceed": true,
            "requires_human": false,
            "action": "dispatch_existing_agent",
            "authority": "deterministic",
            "ownership": "do_not_reclaim_foreign_or_user_owned_panes"
        });
    }
    if startable_candidates
        .get("compatible_total")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        > 0
    {
        return json!({
            "state": "startable_agent_available",
            "can_proceed": true,
            "requires_human": false,
            "action": "start_agent_then_dispatch",
            "authority": "deterministic",
            // One call replaces the manual chain: the runtime creates the
            // pane, starts the agent, waits for readiness and prompts it.
            "preferred": {
                "method": "herdr_mcp.agent.task.dispatch",
                "params": {
                    "spawn": {"kind": "<agent kind>", "workspace_id": "<workspace id or label>"},
                    "text": "<task card>",
                    "idempotency_key": "<new key>"
                }
            },
            "sequence": ["pane.split", "agent.start", "agent.prompt_or_task_dispatch"],
            "pane_policy": "reuse only a verified task-owned free shell pane; otherwise create a planner-owned pane",
            "ownership": "agent:null is not ownership evidence",
            "reclaim": "planner_created_pane_only_after_terminal_and_captured_evidence"
        });
    }
    if startable_candidates
        .pointer("/evidence_gap/present")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return json!({
            "state": "capability_evidence_missing",
            "can_proceed": true,
            "requires_human": false,
            "action": "refresh_capability_evidence",
            "command": "herdr-mcp scan --probe",
            "then": "re-run planning advice; continue direct work instead of treating the Agent surface as unavailable",
            "authority": "deterministic"
        });
    }
    json!({
        "state": "no_compatible_agent",
        "can_proceed": true,
        "requires_human": false,
        "action": "continue_without_agent",
        "authority": "deterministic",
        "meaning": "delegation is optional; absence of a live/startable Agent is not a tool-channel or human boundary"
    })
}

fn inactive_candidate_reject_reason(
    record: &AgentCapabilityRecord,
    task: &TaskProfile,
) -> Option<&'static str> {
    if task.deterministic_tool.is_some() {
        return Some("deterministic_native_tool_available");
    }
    if task.destructive_production_mutation {
        return Some("destructive_production_mutation_not_auto_delegated");
    }
    if task.delegates_other_workers && !task.supervisor {
        return Some("middle_manager_delegation_forbidden");
    }
    if let Some(target) = task.explicit_target.as_deref()
        && record.agent != target
    {
        return Some("explicit_target_mismatch");
    }
    if task.requires_code_edit
        && record.supports_code_edit.as_ref().map(|value| value.value) != Some(true)
    {
        return Some("code_edit_capability_not_verified");
    }
    if task.requires_shell && record.supports_shell.as_ref().map(|value| value.value) != Some(true)
    {
        return Some("shell_capability_not_verified");
    }
    if task.requires_vision
        && record.supports_vision.as_ref().map(|value| value.value) != Some(true)
    {
        return Some("vision_capability_not_verified");
    }
    if let Some(minimum) = task.minimum_reasoning_tier {
        match record.reasoning_tier.as_ref().map(|value| value.value) {
            Some(actual) if actual >= minimum => {}
            Some(_) => return Some("reasoning_tier_below_requirement"),
            None => return Some("reasoning_tier_not_verified"),
        }
    }
    None
}

fn parent_orchestration_consumption() -> Value {
    json!({
        "authority": {
            "facts": "deterministic runtime and repository evidence",
            "mutations": "deterministic tools and lifecycle gates"
        },
        "durable_task_source": "prefer herdr_mcp.agent.task.inbox: deterministic task facts remain authoritative; when unavailable, keep the existing inspect/since plus deterministic task/process evidence path and do not create a second task ledger",
        "boundaries": {
            "plan": {
                "method": PLANNING_ADVISE_METHOD,
                "when": "non-trivial routing or delegation choice",
                "fallback": "existing deterministic direct-tool and capability-filtered planning"
            },
            "attention": {
                "preferred_entry": "herdr_mcp.agent.task.inbox",
                "when": "a durable inbox batch contains new unacknowledged terminal facts",
                "states": {
                    "continue_unobserved": "continue independent parent work; do not wait or poll solely for progress",
                    "verify_completion": "collect deterministic diff/status/change evidence, then enter validation",
                    "needs_human": "surface the deterministic human boundary; do not invent input or continue mutation",
                    "blocked_external": "preserve deterministic blocker evidence and continue only independent work",
                    "investigate_drift": "use read-only inspect/read evidence before any correction",
                    "unclear": "use the existing deterministic observation path"
                },
                "fallback": "existing deterministic observation path"
            },
            "cleanup": {
                "method": CLEANUP_PREVIEW_METHOD,
                "when": "task-owned resources are eligible for closeout review",
                "effect": "deterministic cleanup inspection; safe_to_delete and reasons remain authoritative"
            }
        }
    })
}

fn resource_context_json(raw_snapshot: &Value) -> Value {
    let panes = raw_snapshot
        .get("panes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let workspaces = raw_snapshot
        .get("workspaces")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let agents = raw_snapshot
        .get("agents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut utility_by_workspace = HashMap::<String, usize>::new();
    for pane in &panes {
        if pane.get("label").and_then(Value::as_str) != Some("herdr-mcp:utility") {
            continue;
        }
        let workspace = pane
            .get("workspace_id")
            .or_else(|| pane.get("workspace"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        *utility_by_workspace.entry(workspace).or_default() += 1;
    }
    let utility_panes = utility_by_workspace.values().copied().sum::<usize>();
    let duplicate_utility_panes = utility_by_workspace
        .values()
        .map(|count| count.saturating_sub(1))
        .sum::<usize>();
    let working_agents = agents
        .iter()
        .filter(|agent| {
            agent
                .get("agent_status")
                .or_else(|| agent.get("status"))
                .and_then(Value::as_str)
                == Some("working")
        })
        .count();
    let reusable_agents = agents
        .iter()
        .filter(|agent| {
            matches!(
                agent
                    .get("agent_status")
                    .or_else(|| agent.get("status"))
                    .and_then(Value::as_str),
                Some("idle" | "done")
            )
        })
        .count();
    let worktree_paths = workspaces
        .iter()
        .filter_map(|workspace| {
            workspace
                .get("worktree")
                .and_then(|worktree| worktree.get("checkout_path"))
                .and_then(Value::as_str)
        })
        .collect::<BTreeSet<_>>();
    json!({
        "workspace_count": workspaces.len(),
        "pane_count": panes.len(),
        "known_worktree_count": worktree_paths.len(),
        "utility_panes": utility_panes,
        "duplicate_utility_panes": duplicate_utility_panes,
        "working_agents": working_agents,
        "reusable_idle_or_done_agents": reusable_agents,
        "reuse_preferred": true,
        "new_lane_requires_task_value": true,
        "cleanup": "planner-owned; no autonomous cleanup daemon",
    })
}

fn validate_object_keys(params: &Value, allowed: &[&str]) -> Result<(), Value> {
    let Some(object) = params.as_object() else {
        return Err(invalid_params("params must be an object"));
    };
    let allowed = allowed.iter().copied().collect::<BTreeSet<_>>();
    let unknown = object
        .keys()
        .filter(|key| !allowed.contains(key.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    if unknown.is_empty() {
        Ok(())
    } else {
        Err(json!({
            "ok": false,
            "code": "invalid_params",
            "message": "unknown local method params",
            "unknown": unknown,
        }))
    }
}

fn invalid_params(message: &str) -> Value {
    json!({"ok": false, "code": "invalid_params", "message": message})
}

fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> Value {
        json!({
            "agents": [
                {"agent": "pi", "name": "worker", "agent_status": "idle", "cwd": "/repo", "pane_id": "w1:p1", "workspace_id": "w1", "state_change_seq": 7},
                {"agent": "claude", "agent_status": "idle", "cwd": "/repo", "pane_id": "w1:p2", "workspace_id": "w1", "state_change_seq": 8}
            ]
        })
    }

    fn planning_snapshot() -> Value {
        json!({
            "agents": [
                {"agent": "pi", "name": "worker", "agent_status": "idle", "cwd": "/repo", "pane_id": "w1:p1", "workspace_id": "w1", "state_change_seq": 7},
                {"agent": "reviewer", "name": "reviewer-live", "agent_status": "working", "cwd": "/repo", "pane_id": "w1:p2", "workspace_id": "w1", "state_change_seq": 8}
            ],
            "panes": [
                {"pane_id": "w1:p1", "workspace_id": "w1", "label": "worker"},
                {"pane_id": "w1:p2", "workspace_id": "w1", "label": "herdr-mcp:utility"},
                {"pane_id": "w1:p3", "workspace_id": "w1", "label": "herdr-mcp:utility"}
            ],
            "workspaces": [
                {"workspace_id": "w1", "worktree": {"checkout_path": "/repo"}}
            ]
        })
    }

    fn bool_evidence(value: bool) -> crate::capability_inventory::Evidence<bool> {
        crate::capability_inventory::Evidence {
            value,
            source: "test-scan".to_owned(),
            authority: "test".to_owned(),
            observed_at_ms: 1,
            detail: None,
        }
    }

    fn inventory_record(
        agent: &str,
        startable: bool,
        code_edit: Option<bool>,
        shell: Option<bool>,
    ) -> AgentCapabilityRecord {
        AgentCapabilityRecord {
            schema_version: crate::capability_inventory::INVENTORY_SCHEMA_VERSION,
            agent: agent.to_owned(),
            manifest_version: Some("test".to_owned()),
            manifest_source: Some("test".to_owned()),
            manifest_source_kind: Some("test".to_owned()),
            binary_path: Some(format!("/bin/{agent}")),
            herdr_startable: Some(bool_evidence(startable)),
            executable_available: Some(bool_evidence(startable)),
            available_for_start: Some(bool_evidence(startable)),
            binary_version: None,
            provider: None,
            model: None,
            profile: None,
            supports_code_edit: code_edit.map(bool_evidence),
            supports_shell: shell.map(bool_evidence),
            supports_vision: None,
            reasoning_tier: None,
            latency_tier: None,
            cost_tier: None,
            context_tier: None,
            interactive_only: None,
            can_run_headless: Some(bool_evidence(true)),
            probe_level: crate::capability_inventory::ProbeLevel::Deep,
            probe_adapter_version: 1,
            fingerprint: format!("test:{agent}"),
            observed_at_ms: 1,
        }
    }

    /// Run a closure with HOME pointed at an empty temp dir so local-skill
    /// discovery is hermetic (builtin catalog only) and never reads the real
    /// developer `~/.agents/skills`.
    fn with_isolated_home<T>(run: impl FnOnce() -> T) -> T {
        let _guard = crate::test_env::lock();
        let root = std::env::temp_dir().join(format!(
            "herdr-progressive-skill-home-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let previous = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &root);
        }
        let result = run();
        unsafe {
            match previous {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(root);
        result
    }

    // Write `$HOME/.agents/skills/<name>/SKILL.md` (or a project root variant).
    fn write_user_skill(home: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
        let dir = home.join(".agents/skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("SKILL.md");
        std::fs::write(&path, body).unwrap();
        path
    }

    fn write_project_skill(
        project: &std::path::Path,
        name: &str,
        body: &str,
    ) -> std::path::PathBuf {
        let dir = project.join(".agents/skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("SKILL.md");
        std::fs::write(&path, body).unwrap();
        path
    }

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "herdr-local-skill-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn catalog_is_stable_and_covers_all_non_skill_tools_once() {
        let service = ProgressiveSkillService::new();
        let catalog = service.catalog();
        assert_eq!(catalog.len(), 10);
        assert_eq!(catalog[0].id, "workstation-control");
        assert_eq!(catalog[6].id, "development-orchestration");
        assert_eq!(catalog[7].id, "engineering-robustness");
        assert_eq!(catalog[8].id, "requirements-grilling");
        assert_eq!(catalog[9].id, "browser-adapter-author");
        let tools = catalog
            .iter()
            .flat_map(|item| item.owned_tools.iter().cloned())
            .collect::<Vec<_>>();
        assert_eq!(tools.len(), 17);
        assert_eq!(tools.iter().collect::<BTreeSet<_>>().len(), 17);
        assert!(!tools.iter().any(|tool| tool == "herdr_skill"));
    }

    #[test]
    fn identities_include_source_uri_and_digest() {
        let service = ProgressiveSkillService::new();
        for item in service.catalog() {
            assert_eq!(item.identity.source_identity, BUILTIN_SOURCE_IDENTITY);
            assert!(item.identity.uri.starts_with("skill://herdr-mcp/"));
            assert!(item.identity.digest.as_str().starts_with("sha256:"));
        }
    }

    #[test]
    fn workstation_control_exposes_fail_closed_continuity_recovery() {
        let service = ProgressiveSkillService::new();
        let descriptor = service
            .catalog()
            .into_iter()
            .find(|item| item.id == "workstation-control")
            .expect("workstation-control must be in the builtin catalog");
        assert!(
            descriptor
                .triggers
                .iter()
                .any(|trigger| trigger == "continuity")
        );
        let loaded = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["workstation-control"]}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(loaded["ok"], true);
        let content = loaded["skills"][0]["content"].as_str().unwrap();
        assert!(content.contains("continuity.search"));
        assert!(content.contains("confirmation_required"));
        assert!(content.contains("never choose by recency or textual similarity"));
        assert!(content.contains("A pane and an Agent are separate resources"));
        assert!(content.contains("agent:null"));
        assert!(content.contains("pane.split"));
        assert!(content.contains("agent.start"));
    }

    #[test]
    fn agent_dispatch_is_discoverable_without_host_policy_fallback() {
        let service = ProgressiveSkillService::new();
        let descriptor = service
            .catalog()
            .into_iter()
            .find(|item| item.id == "agent-dispatch")
            .expect("agent-dispatch must be in the builtin catalog");
        assert!(descriptor.description.contains("live capability facts"));
        for forbidden in ["pre-delivery", "host rejection", "safety rejection"] {
            assert!(
                !descriptor
                    .triggers
                    .iter()
                    .any(|trigger| trigger == forbidden)
            );
        }
        let loaded = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["agent-dispatch"]}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(loaded["ok"], true);
        let content = loaded["skills"][0]["content"].as_str().unwrap();
        assert!(content.contains("External host outcome"));
        assert!(content.contains("no Herdr execution identity or result fields"));
        assert!(content.contains("Host policy is external to Agent Dispatch"));
        assert!(content.contains("pre-dispatch condition"));
        assert!(content.contains("delivery_state=not_delivered"));
        assert!(content.contains("requires_human=false"));
        assert!(content.contains("startable_candidates.evidence_gap.present=true"));
        assert!(content.contains("never proves planner ownership"));
        for forbidden in [
            "one bounded, identical retry",
            "existing compatible local Agent",
            "fallback chain stops",
        ] {
            assert!(!content.contains(forbidden));
        }
    }

    #[test]
    fn engineering_robustness_reference_is_discoverable_and_loadable() {
        let service = ProgressiveSkillService::new();
        let descriptor = service
            .catalog()
            .into_iter()
            .find(|item| item.id == "engineering-robustness")
            .expect("engineering robustness reference must be in the builtin catalog");
        assert!(
            descriptor
                .triggers
                .iter()
                .any(|trigger| trigger == "bug fix")
        );
        assert!(
            descriptor
                .triggers
                .iter()
                .any(|trigger| trigger == "release")
        );
        let loaded = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["engineering-robustness"]}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(loaded["ok"], true);
        let content = loaded["skills"][0]["content"].as_str().unwrap();
        assert!(content.contains("silent wrongness"));
        assert!(content.contains("Turn every real bug into a durable asset"));
        assert!(content.contains("Verify state planes separately"));
        assert!(content.contains("minimum-entity rule"));
    }

    #[test]
    fn browser_adapter_author_is_catalogued_and_loadable() {
        let service = ProgressiveSkillService::new();
        let descriptor = service
            .catalog()
            .into_iter()
            .find(|item| item.id == "browser-adapter-author")
            .expect("browser-adapter-author must be in the builtin catalog");
        assert!(
            descriptor
                .triggers
                .iter()
                .any(|trigger| trigger == "teach herdr this website")
        );
        assert!(descriptor.owned_tools.is_empty());
        let loaded = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["browser-adapter-author"]}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(loaded["ok"], true);
        let content = loaded["skills"][0]["content"].as_str().unwrap();
        assert!(content.contains(BROWSER_PAGE_LIFECYCLE_METHOD));
        assert!(content.contains(BROWSER_PAGE_ACTION_METHOD));
        assert!(content.contains("herdr_mcp.skill.list"));
        assert!(content.contains(".agents/skills/herdr-browser-"));
        assert!(content.contains("page_ref"));
        assert!(content.contains("BrowserPage kernel"));
        assert!(content.contains("permission_required / host_permission_missing"));
        assert!(content.contains("text_present"));
        assert!(content.contains("screenshot"));
        assert!(content.contains("Do not add another manifest, `adapter.json`"));
    }

    #[test]
    fn discovery_does_not_load_and_batched_load_hits_immutable_cache() {
        with_isolated_home(|| {
            let service = ProgressiveSkillService::new();
            let listed = service
                .local_call(LOCAL_LIST_METHOD, &json!({}), &snapshot())
                .unwrap();
            assert_eq!(listed["count"], 10);
            assert_eq!(service.cache_len(), 0);
            let first = service
                .local_call(
                    LOCAL_LOAD_METHOD,
                    &json!({"ids": ["files-search", "git-repository"]}),
                    &snapshot(),
                )
                .unwrap();
            assert_eq!(first["ok"], true);
            assert_eq!(first["skills"][0]["id"], "files-search");
            assert_eq!(first["skills"][1]["id"], "git-repository");
            assert_eq!(first["skills"][0]["cache_hit"], false);
            assert_eq!(first["skills"][1]["cache_hit"], false);
            let second = service
                .local_call(
                    LOCAL_LOAD_METHOD,
                    &json!({"ids": ["files-search", "git-repository"]}),
                    &snapshot(),
                )
                .unwrap();
            assert_eq!(second["skills"][0]["cache_hit"], true);
            assert_eq!(second["skills"][1]["cache_hit"], true);
            assert_eq!(second["authorization"], "none");
        })
    }

    #[test]
    fn a_new_capability_domain_only_populates_one_additional_cache_entry() {
        let service = ProgressiveSkillService::new();
        let first = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["files-search"]}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(first["skills"][0]["cache_hit"], false);
        assert_eq!(service.cache_len(), 1);

        let second = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["execution"]}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(second["skills"][0]["id"], "execution");
        assert_eq!(second["skills"][0]["cache_hit"], false);
        assert_eq!(service.cache_len(), 2);

        let repeated = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["files-search"]}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(repeated["skills"][0]["cache_hit"], true);
        assert_eq!(service.cache_len(), 2);
    }

    #[test]
    fn live_capability_refresh_does_not_reload_or_change_skill_text_identity() {
        let service = ProgressiveSkillService::new();
        let first = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["agent-dispatch"]}),
                &snapshot(),
            )
            .unwrap();
        let digest = first["skills"][0]["digest"].clone();
        assert_eq!(service.cache_len(), 1);

        let changed_snapshot = json!({
            "agents": [{
                "agent": "pi",
                "name": "worker",
                "agent_status": "working",
                "cwd": "/repo",
                "pane_id": "w2:p9",
                "workspace_id": "w2",
                "state_change_seq": 99
            }]
        });
        let bootstrap = service.bootstrap_with_inventory(&changed_snapshot, &[]);
        assert_eq!(bootstrap["capability_snapshot"]["revision"], 99);
        assert_eq!(service.cache_len(), 1);

        let repeated = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["agent-dispatch"]}),
                &changed_snapshot,
            )
            .unwrap();
        assert_eq!(repeated["skills"][0]["digest"], digest);
        assert_eq!(repeated["skills"][0]["cache_hit"], true);
        assert_eq!(service.cache_len(), 1);
    }

    #[test]
    fn digest_mismatch_fails_closed() {
        let service = ProgressiveSkillService::new();
        let result = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({
                    "ids": ["files-search"],
                    "expected_digests": {"files-search": "sha256:wrong"}
                }),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(result["ok"], false);
        assert_eq!(result["code"], "skill_digest_mismatch");
        assert_eq!(service.cache_len(), 0);
    }

    #[test]
    fn omit_unchanged_skips_content_when_the_expected_digest_matches() {
        let service = ProgressiveSkillService::new();
        let _ = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["files-search"]}),
                &snapshot(),
            )
            .unwrap();
        let baseline = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["files-search"]}),
                &snapshot(),
            )
            .unwrap();
        let digest = baseline["skills"][0]["digest"].clone();
        let omitted = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({
                    "ids": ["files-search"],
                    "expected_digests": {"files-search": digest},
                    "omit_unchanged": true
                }),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(omitted["ok"], true);
        let entry = &omitted["skills"][0];
        assert_eq!(entry["unchanged"], true);
        assert!(entry.get("content").is_none());
        for key in [
            "id",
            "source_identity",
            "uri",
            "digest",
            "version",
            "bytes",
            "cache_hit",
        ] {
            assert_eq!(
                entry[key], baseline["skills"][0][key],
                "{key} must stay identical when content is omitted"
            );
        }
    }

    #[test]
    fn omit_unchanged_only_omits_ids_with_a_matching_expected_digest() {
        let service = ProgressiveSkillService::new();
        let warm = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["files-search", "git-repository"]}),
                &snapshot(),
            )
            .unwrap();
        let mixed = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({
                    "ids": ["files-search", "git-repository"],
                    "expected_digests": {"files-search": warm["skills"][0]["digest"]},
                    "omit_unchanged": true
                }),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(mixed["ok"], true);
        assert_eq!(mixed["skills"][0]["unchanged"], true);
        assert!(mixed["skills"][0].get("content").is_none());
        assert_eq!(mixed["skills"][1]["id"], "git-repository");
        assert!(mixed["skills"][1].get("unchanged").is_none());
        assert!(mixed["skills"][1]["content"].as_str().is_some());
    }

    #[test]
    fn omit_unchanged_keeps_digest_mismatch_fail_closed() {
        let service = ProgressiveSkillService::new();
        let baseline = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({
                    "ids": ["files-search"],
                    "expected_digests": {"files-search": "sha256:wrong"}
                }),
                &snapshot(),
            )
            .unwrap();
        let omitted = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({
                    "ids": ["files-search"],
                    "expected_digests": {"files-search": "sha256:wrong"},
                    "omit_unchanged": true
                }),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(omitted, baseline);
        assert_eq!(omitted["code"], "skill_digest_mismatch");
        assert_eq!(service.cache_len(), 0);
    }

    #[test]
    fn omit_unchanged_absent_or_false_keeps_todays_response_shape() {
        let service = ProgressiveSkillService::new();
        let absent = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["execution"]}),
                &snapshot(),
            )
            .unwrap();
        let disabled = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["execution"], "omit_unchanged": false}),
                &snapshot(),
            )
            .unwrap();
        for response in [&absent, &disabled] {
            assert_eq!(response["ok"], true);
            assert_eq!(response["count"], 1);
            let entry = &response["skills"][0];
            assert_eq!(entry["id"], "execution");
            assert!(entry.get("unchanged").is_none());
            assert!(entry["content"].as_str().is_some());
        }
        let keys = absent["skills"][0]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>();
        assert_eq!(
            keys,
            BTreeSet::from([
                "bytes".to_owned(),
                "cache_hit".to_owned(),
                "content".to_owned(),
                "digest".to_owned(),
                "id".to_owned(),
                "loaded_at".to_owned(),
                "source_identity".to_owned(),
                "uri".to_owned(),
                "version".to_owned(),
            ])
        );
    }

    #[test]
    fn omit_unchanged_rejects_non_boolean_values() {
        let service = ProgressiveSkillService::new();
        let result = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["execution"], "omit_unchanged": "true"}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(result["ok"], false);
        assert_eq!(result["code"], "invalid_params");
        assert_eq!(service.cache_len(), 0);
    }

    #[test]
    fn same_uri_and_digest_from_different_sources_do_not_collide() {
        let service = ProgressiveSkillService::new();
        let content = "same";
        let first = SkillIdentity {
            source_identity: "source-a".to_owned(),
            uri: "skill://same/name".to_owned(),
            digest: Digest::from_content(content),
            version: None,
        };
        let second = SkillIdentity {
            source_identity: "source-b".to_owned(),
            ..first.clone()
        };
        assert!(!service.load_verified(&first, content).unwrap().1);
        assert!(!service.load_verified(&second, content).unwrap().1);
        assert_eq!(service.cache_len(), 2);
    }

    #[test]
    fn changed_content_changes_digest() {
        assert_ne!(Digest::from_content("one"), Digest::from_content("two"));
    }

    #[test]
    fn bootstrap_exposes_agents_catalog_and_load_schema_without_skill_bodies() {
        let service = ProgressiveSkillService::new();
        let result = service.bootstrap_with_inventory(&snapshot(), &[]);
        assert_eq!(result["ok"], true);
        assert_eq!(result["mode"], "progressive");
        assert_eq!(result["catalog"].as_array().unwrap().len(), 10);
        assert_eq!(result["load"]["method"], LOCAL_LOAD_METHOD);
        assert_eq!(result["planning_advice"]["method"], PLANNING_ADVISE_METHOD);
        assert_eq!(result["planning_advice"]["decision_owner"], "web_planner");
        let content = result["content"].as_str().unwrap();
        assert!(content.contains("# Herdr Global AGENTS.md"));
        assert!(content.contains("compact `catalog` field"));
        assert!(content.contains("A new user turn does not reload it"));
        assert!(content.contains("engineering-robustness"));
        assert!(!content.contains("# Engineering Robustness Reference"));
        assert!(!content.contains("# Files Mutation"));
        assert!(!content.contains("# Agent Dispatch"));
        assert_eq!(result["capability_snapshot"]["worker_count"], 2);
        assert_eq!(
            result["capability_snapshot"]["detail_refresh"],
            "herdr_inspect/herdr_since"
        );
        assert_eq!(
            result["capability_snapshot"]["capability_refresh"],
            "herdr-mcp scan --probe"
        );
        assert_eq!(
            result["capability_snapshot"]["verified_capabilities"]["code_edit"],
            0
        );
        assert_eq!(result["planning_context"]["decision_owner"], "web_planner");
        assert_eq!(result["planning_context"]["delegation"], "optional");
        assert_eq!(result["planning_context"]["parallelism"], "advisory");
        assert_eq!(result["planning_context"]["workers"]["total"], 2);
        assert_eq!(
            result["planning_context"]["workers"]["candidates"][0]["control_target"],
            "w1:p1"
        );
    }

    #[test]
    fn planning_advice_exposes_live_and_inactive_candidates_without_selecting_one() {
        let service = ProgressiveSkillService::new();
        let inventory = vec![
            inventory_record("pi", true, Some(true), Some(true)),
            inventory_record("builder", true, Some(true), Some(true)),
            inventory_record("unknown-worker", true, None, None),
        ];
        let result = service.planning_advise_method_with_inventory(
            &json!({
                "project_root": "/repo",
                "requires_code_edit": true,
                "requires_shell": true,
                "independent_units": 2,
                "ownership_isolated": true
            }),
            &planning_snapshot(),
            &inventory,
        );
        assert_eq!(result["ok"], true);
        assert_eq!(result["decision_owner"], "web_planner");
        assert_eq!(result["advice"]["delegation_allowed"], true);
        assert_eq!(result["advice"]["candidates"].as_array().unwrap().len(), 1);
        assert_eq!(result["advice"]["candidates"][0]["agent_id"], "worker");
        assert_eq!(result["advice"]["candidates"][0]["control_target"], "w1:p1");
        assert_eq!(result["advice"]["candidates"][0]["status"], "idle");
        assert_eq!(result["advice"]["parallelism"]["worth_considering"], true);
        assert_eq!(result["advice"]["parallelism"]["max_useful_lanes"], 2);
        assert_eq!(result["context_resolution"]["order"][0], "device");
        assert_eq!(
            result["orchestration_policy"]["levels"]["minimum_entities"],
            "required"
        );
        assert_eq!(
            result["orchestration_policy"]["levels"]["parallelism"],
            "advisory"
        );
        assert_eq!(
            result["orchestration_policy"]["parallelism"]["max_useful_lanes"],
            2
        );
        assert_eq!(
            result["orchestration_policy"]["levels"]["reclamation"],
            "required_for_planner_created_resources"
        );
        assert_eq!(
            result["orchestration_policy"]["consumption"]["authority"]["facts"],
            "deterministic runtime and repository evidence"
        );
        assert!(
            result["orchestration_policy"]["consumption"]["authority"]
                .get("decisions")
                .is_none()
        );
        assert_eq!(
            result["orchestration_policy"]["consumption"]["boundaries"]["attention"]["preferred_entry"],
            "herdr_mcp.agent.task.inbox"
        );
        assert!(
            result["orchestration_policy"]["consumption"]["boundaries"]["attention"]
                .get("method")
                .is_none()
        );
        assert!(
            result["orchestration_policy"]["consumption"]["boundaries"]
                .get("validation")
                .is_none()
        );
        assert!(
            result["orchestration_policy"]["consumption"]["boundaries"]
                .get("closeout")
                .is_none()
        );
        assert_eq!(
            result["requirements_resolution"]["question_mode"],
            "one_at_a_time"
        );
        assert_eq!(result["startable_candidates"]["available_total"], 2);
        assert_eq!(result["startable_candidates"]["compatible_total"], 1);
        assert_eq!(result["startable_candidates"]["rejected_total"], 1);
        assert_eq!(
            result["startable_candidates"]["candidates"][0]["kind"],
            "builder"
        );
        assert!(
            result["startable_candidates"]["rejected"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["kind"] == "unknown-worker"
                    && item["reason"] == "code_edit_capability_not_verified")
        );
        assert_eq!(result["agent_lifecycle"]["state"], "live_agent_available");
        assert_eq!(
            result["agent_lifecycle"]["action"],
            "dispatch_existing_agent"
        );
        assert_eq!(result["agent_lifecycle"]["requires_human"], false);
        assert_eq!(result["resource_context"]["duplicate_utility_panes"], 1);
        assert_eq!(result["resource_context"]["working_agents"], 1);
        assert_eq!(
            result["resource_context"]["reusable_idle_or_done_agents"],
            1
        );
        assert!(result["advice"].get("selected_target").is_none());
    }

    #[test]
    fn planning_no_live_worker_with_startable_agent_is_not_a_stop_condition() {
        let service = ProgressiveSkillService::new();
        let inventory = vec![inventory_record("pi", true, Some(true), Some(true))];
        let snapshot = json!({
            "agents": [],
            "panes": [
                {"pane_id": "w1:p1", "workspace_id": "w1", "label": "user-shell"},
                {"pane_id": "w1:p2", "workspace_id": "w1", "label": "herdr-mcp:utility"}
            ],
            "workspaces": [
                {"workspace_id": "w1", "worktree": {"checkout_path": "/repo"}}
            ]
        });
        let result = service.planning_advise_method_with_inventory(
            &json!({
                "project_root": "/repo",
                "requires_code_edit": true,
                "requires_shell": true,
                "independent_units": 1,
                "ownership_isolated": true
            }),
            &snapshot,
            &inventory,
        );
        assert_eq!(result["advice"]["delegation_allowed"], false);
        assert_eq!(result["advice"]["reason"], "no_compatible_live_worker");
        assert_eq!(result["startable_candidates"]["compatible_total"], 1);
        assert_eq!(
            result["startable_candidates"]["candidates"][0]["kind"],
            "pi"
        );
        assert_eq!(
            result["agent_lifecycle"]["state"],
            "startable_agent_available"
        );
        assert_eq!(
            result["agent_lifecycle"]["action"],
            "start_agent_then_dispatch"
        );
        assert_eq!(result["agent_lifecycle"]["can_proceed"], true);
        assert_eq!(result["agent_lifecycle"]["requires_human"], false);
        assert_eq!(
            result["agent_lifecycle"]["preferred"]["method"],
            "herdr_mcp.agent.task.dispatch"
        );
        assert_eq!(
            result["agent_lifecycle"]["preferred"]["params"]["spawn"]["kind"],
            "<agent kind>"
        );
        assert_eq!(
            result["agent_lifecycle"]["sequence"],
            json!(["pane.split", "agent.start", "agent.prompt_or_task_dispatch"])
        );
        assert_eq!(
            result["agent_lifecycle"]["ownership"],
            "agent:null is not ownership evidence"
        );
    }

    #[test]
    fn planning_missing_capability_evidence_is_not_agent_unavailable() {
        let service = ProgressiveSkillService::new();
        let inventory = vec![inventory_record("pi", true, None, None)];
        let result = service.planning_advise_method_with_inventory(
            &json!({
                "project_root": "/repo",
                "requires_code_edit": true,
                "requires_shell": true,
                "independent_units": 1,
                "ownership_isolated": true
            }),
            &json!({
                "agents": [],
                "panes": [],
                "workspaces": [{"workspace_id": "w1", "worktree": {"checkout_path": "/repo"}}]
            }),
            &inventory,
        );
        assert_eq!(result["startable_candidates"]["compatible_total"], 0);
        assert_eq!(
            result["startable_candidates"]["evidence_gap"]["present"],
            true
        );
        assert_eq!(
            result["startable_candidates"]["evidence_gap"]["action"],
            "refresh_capability_evidence"
        );
        assert_eq!(
            result["agent_lifecycle"]["state"],
            "capability_evidence_missing"
        );
        assert_eq!(
            result["agent_lifecycle"]["action"],
            "refresh_capability_evidence"
        );
        assert_eq!(result["agent_lifecycle"]["requires_human"], false);
    }

    #[test]
    fn planning_advice_parameter_validation_fails_closed() {
        let service = ProgressiveSkillService::new();
        let result = service.planning_advise_method_with_inventory(
            &json!({"requires_shell": "yes"}),
            &planning_snapshot(),
            &[],
        );
        assert_eq!(result["ok"], false);
        assert_eq!(result["code"], "invalid_params");

        let result = service.planning_advise_method_with_inventory(
            &json!({"independent_units": 0}),
            &planning_snapshot(),
            &[],
        );
        assert_eq!(result["ok"], false);
        assert_eq!(result["code"], "invalid_params");
    }

    #[test]
    fn local_method_discovery_exposes_planning_schema() {
        let methods = local_method_schemas("planning");
        assert_eq!(methods.len(), 1);
        assert_eq!(methods[0]["method"], PLANNING_ADVISE_METHOD);
        assert_eq!(methods[0]["source"], "herdr_mcp_local");
        assert_eq!(methods[0]["access"], "read_only");
        assert_eq!(methods[0]["advisory_only"], true);
        assert_eq!(
            methods[0]["params"]["properties"]["independent_units"]["maximum"],
            64
        );

        let methods = local_method_schemas("text.");
        assert_eq!(methods.len(), 2);
        assert_eq!(methods[0]["method"], TEXT_READ_METHOD);
        assert_eq!(methods[1]["method"], TEXT_WRITE_METHOD);
        assert_eq!(methods[0]["source"], "herdr_mcp_local");

        let methods = local_method_schemas("github");
        assert_eq!(methods.len(), 1);
        assert_eq!(methods[0]["method"], GITHUB_STATUS_METHOD);
        assert_eq!(methods[0]["params"]["required"][0], "project_root");
        assert_eq!(
            methods[0]["params"]["properties"]["repository"]["type"],
            "string"
        );
        assert_eq!(
            methods[0]["params"]["properties"]["wait_ms"]["maximum"],
            20_000
        );

        let methods = local_method_schemas("codex_session");
        assert_eq!(methods.len(), 3);
        assert_eq!(methods[0]["method"], crate::codex_history::LIST_METHOD);
        assert_eq!(methods[1]["params"]["required"], json!(["project_root"]));
        assert_eq!(
            methods[2]["params"]["required"],
            json!(["project_root", "pane_id", "name"])
        );
        assert!(
            methods[1]["params"]["properties"]["session_id"]["description"]
                .as_str()
                .is_some_and(|description| description.contains("Optional"))
        );

        let methods = local_method_schemas("exec.wait");
        assert_eq!(methods.len(), 1);
        assert_eq!(methods[0]["method"], EXEC_WAIT_METHOD);
        assert_eq!(methods[0]["source"], "herdr_mcp_local");
        assert_eq!(
            methods[0]["params"]["properties"]["timeout_ms"]["maximum"],
            20_000
        );

        let methods = local_method_schemas("cleanup");
        assert_eq!(methods.len(), 1);
        assert_eq!(methods[0]["method"], CLEANUP_PREVIEW_METHOD);
        assert_eq!(methods[0]["source"], "herdr_mcp_local");
        assert_eq!(methods[0]["params"]["required"], json!(["project_root"]));
        assert_eq!(
            methods[0]["params"]["properties"]["target_ref"]["type"],
            "string"
        );

        let service = ProgressiveSkillService::new();
        let bootstrap = service.bootstrap_with_inventory(&planning_snapshot(), &[]);
        assert_eq!(
            bootstrap["request_budget"]["default_strategy"],
            "coalesce logical work into the fewest high-value supported calls"
        );
        assert_eq!(
            bootstrap["request_budget"]["planning_gate"],
            "before the first remote call, derive the next dependency-aware call wave from facts already known"
        );
        assert_eq!(
            bootstrap["request_budget"]["call_admission"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        assert_eq!(
            bootstrap["request_budget"]["default_shape"],
            "baseline -> independent read wave -> execution bundle -> verification wave -> event/delta follow-up only when change is expected"
        );
        assert_eq!(
            bootstrap["request_budget"]["capability_source"],
            "live runtime context is authoritative for JSON-RPC batch, multi-operation arguments, and concurrency"
        );
        assert_eq!(
            bootstrap["orchestration_consumption"]["authority"]["facts"],
            "deterministic runtime and repository evidence"
        );
        assert!(
            bootstrap["orchestration_consumption"]["authority"]
                .get("decisions")
                .is_none()
        );
        assert_eq!(
            bootstrap["orchestration_consumption"]["boundaries"]["attention"]["preferred_entry"],
            "herdr_mcp.agent.task.inbox"
        );
        assert!(
            bootstrap["orchestration_consumption"]["boundaries"]["attention"]
                .get("method")
                .is_none()
        );
        assert!(
            bootstrap["orchestration_consumption"]["boundaries"]
                .get("validation")
                .is_none()
        );
        assert!(
            bootstrap["orchestration_consumption"]["boundaries"]
                .get("closeout")
                .is_none()
        );
        assert!(
            local_method_schemas("agent.closeout.advise").is_empty()
                && local_method_schemas("agent.attention.advise").is_empty()
                && local_method_schemas("validation.advise").is_empty()
                && local_method_schemas("browser_page.fast_path").is_empty()
        );

        let pickup = local_method_schemas("work.pickup");
        assert_eq!(pickup.len(), 1);
        assert_eq!(pickup[0]["method"], WORK_PICKUP_METHOD);
        assert_eq!(pickup[0]["access"], "read_only");
        assert!(pickup[0]["params"]["properties"]["cwd"].is_object());
        assert!(pickup[0]["params"]["properties"]["pane"].is_object());

        let methods = local_method_schemas("work_memory.");
        assert_eq!(methods.len(), 6);
        assert_eq!(methods[0]["method"], WORK_MEMORY_BIND_METHOD);
        assert_eq!(methods[0]["schema_version"], 1);
        assert_eq!(methods[3]["method"], WORK_MEMORY_CHECKPOINT_PUT_METHOD);
        assert_eq!(
            methods[3]["params"]["anyOf"],
            json!([
                {
                    "properties": {
                        "through_message_id": {"type": "string", "minLength": 1, "maxLength": 512}
                    },
                    "required": ["through_message_id"]
                },
                {
                    "properties": {
                        "through_evidence_id": {"type": "string", "minLength": 1, "maxLength": 128}
                    },
                    "required": ["through_evidence_id"]
                }
            ])
        );
        assert_eq!(methods[4]["method"], WORK_MEMORY_RESUME_METHOD);
        assert_eq!(
            methods[4]["params"]["required"],
            json!(["project_ref", "repo_id", "work_chain_id"])
        );
        assert_eq!(methods[5]["method"], WORK_MEMORY_SEARCH_METHOD);
        assert_eq!(methods[5]["schema_version"], 2);
        assert_eq!(methods[5]["params"]["required"], json!([]));
        assert_eq!(
            methods[5]["params"]["properties"]["cursor"]["maxLength"],
            4096
        );
        assert_eq!(methods[5]["params"]["oneOf"].as_array().unwrap().len(), 2);

        let methods = local_method_schemas("herdr_mcp.browser_");
        assert_eq!(methods.len(), 22);
        assert_eq!(methods[0]["method"], BROWSER_ENDPOINT_LIST_METHOD);
        assert_eq!(methods[1]["method"], BROWSER_ENDPOINT_INSPECT_METHOD);
        assert_eq!(methods[2]["method"], BROWSER_RESOURCE_LIST_METHOD);
        assert_eq!(methods[3]["method"], BROWSER_RESOURCE_INSPECT_METHOD);
        assert_eq!(methods[4]["method"], BROWSER_RESOURCE_RESOLVE_METHOD);
        assert_eq!(methods[5]["method"], BROWSER_SPACE_CREATE_METHOD);
        assert_eq!(methods[7]["method"], BROWSER_SPACE_INSPECT_METHOD);
        assert_eq!(methods[8]["method"], BROWSER_SESSION_CREATE_METHOD);
        assert_eq!(
            methods[8]["params"]["required"],
            json!(["message", "idempotency_key"])
        );
        assert_eq!(
            methods[8]["params"]["properties"]["message"]["maxLength"],
            262144
        );
        assert_eq!(
            methods[8]["params"]["properties"]["source_url"]["maxLength"],
            2048
        );
        assert_eq!(
            methods[8]["params"]["properties"]["reasoning_effort"]["enum"],
            json!(["economy", "balanced", "thorough", null])
        );
        assert_eq!(
            methods[8]["params"]["properties"]["required_apps"]["maxItems"],
            32
        );
        assert_eq!(
            methods[8]["params"]["properties"]["work_chain_id"]["maxLength"],
            128
        );
        assert_eq!(
            methods[8]["params"]["properties"]["lane_id"]["maxLength"],
            160
        );
        assert_eq!(methods[9]["method"], BROWSER_SESSION_OPEN_METHOD);
        assert_eq!(methods[10]["method"], BROWSER_SESSION_ARCHIVE_METHOD);
        assert_eq!(
            methods[10]["params"]["required"],
            json!(["idempotency_key"])
        );
        assert_eq!(
            methods[10]["params"]["properties"]["current_user_message"]["maxLength"],
            262144
        );
        assert_eq!(methods[11]["method"], BROWSER_SESSION_ARCHIVE_STATUS_METHOD);
        assert_eq!(methods[11]["access"], "read_only");
        assert_eq!(
            methods[11]["params"]["required"],
            json!(["session_ref", "expected_generation"])
        );
        assert_eq!(methods[12]["method"], BROWSER_SESSION_INSPECT_METHOD);
        assert_eq!(methods[13]["method"], BROWSER_MESSAGE_APPEND_METHOD);
        assert_eq!(methods[14]["method"], BROWSER_COMPOSER_SET_REASONING_METHOD);
        assert_eq!(methods[15]["method"], BROWSER_COMPOSER_SET_APPS_METHOD);
        assert_eq!(methods[16]["method"], BROWSER_DISPATCH_SUBMIT_METHOD);
        assert_eq!(methods[17]["method"], BROWSER_DISPATCH_STATUS_METHOD);
        assert_eq!(methods[18]["method"], BROWSER_DISPATCH_STOP_METHOD);
        assert_eq!(methods[19]["method"], BROWSER_PAGE_LIFECYCLE_METHOD);
        assert_eq!(methods[19]["access"], "mutation");
        assert_eq!(
            methods[19]["params"]["required"],
            json!(["endpoint_ref", "action"])
        );
        assert_eq!(
            methods[19]["params"]["properties"]["action"]["enum"],
            json!(["open", "claim", "release", "finalize"])
        );
        assert_eq!(methods[19]["params"]["oneOf"].as_array().unwrap().len(), 2);
        assert_eq!(methods[20]["method"], BROWSER_PAGE_ACTION_METHOD);
        assert_eq!(methods[20]["access"], "mutation");
        assert_eq!(
            methods[20]["params"]["required"],
            json!(["endpoint_ref", "page_ref", "action"])
        );
        assert_eq!(
            methods[20]["params"]["properties"]["action"]["enum"],
            json!([
                "observe",
                "click",
                "hover",
                "fill",
                "expect",
                "screenshot",
                "scroll",
                "extract",
                "extract_table",
                "press",
                "navigate",
                "reload",
                "back",
                "forward"
            ])
        );
        assert!(
            methods[20]["params"]["properties"]
                .get("objective")
                .is_none()
        );
        assert_eq!(methods[20]["params"]["oneOf"].as_array().unwrap().len(), 12);
        assert_eq!(methods[21]["method"], BROWSER_HANDOFF_PREPARE_METHOD);
        assert_eq!(methods[21]["access"], "read_only");
        assert_eq!(
            methods[21]["params"]["required"],
            json!(["continuity_id", "source_url"])
        );
        assert_eq!(
            methods
                .iter()
                .filter(|method| method["access"] == "read_only")
                .count(),
            10
        );
        let preflight = local_method_schemas("workstation.preflight");
        assert_eq!(preflight.len(), 1);
        assert_eq!(preflight[0]["method"], WORKSTATION_PREFLIGHT_METHOD);
        assert_eq!(preflight[0]["access"], "read_only");
        assert!(methods.iter().all(|method| {
            let name = method["method"].as_str().unwrap();
            !name.contains("consent") && !name.contains("observe") && !name.contains("register")
        }));

        let methods = local_method_schemas("agent.task.dispatch");
        assert_eq!(methods.len(), 1);
        assert_eq!(methods[0]["method"], "herdr_mcp.agent.task.dispatch");
        assert_eq!(methods[0]["access"], "mutation");
        let properties = &methods[0]["params"]["properties"];
        assert!(
            properties["target"]["description"]
                .as_str()
                .unwrap()
                .contains("@kind")
        );
        assert_eq!(properties["max_concurrent"]["minimum"], 1);
        assert_eq!(properties["max_concurrent"]["maximum"], 16);
        assert_eq!(properties["workspace_id"]["type"], "string");
        // One-shot spawn-and-dispatch is an option on the same method, not a
        // new tool: the catalog/contract identity must not move.
        let spawn = &properties["spawn"];
        assert_eq!(spawn["type"], "object");
        assert_eq!(spawn["required"], json!(["kind"]));
        assert_eq!(spawn["properties"]["startup_timeout_ms"]["maximum"], 100000);
        assert!(
            spawn["description"]
                .as_str()
                .unwrap()
                .contains("resumable checkpoint"),
            "the schema must advertise the resumable replay contract"
        );
        assert!(
            spawn["properties"]["startup_timeout_ms"]["description"]
                .as_str()
                .unwrap()
                .contains("WHOLE one-call chain"),
            "the budget field must name the whole chain, not just startup"
        );
        assert!(
            properties["target"]["description"]
                .as_str()
                .unwrap()
                .contains("spawn")
        );
        assert!(
            methods[0]["description"]
                .as_str()
                .unwrap()
                .contains("spawn"),
            "the method description must advertise the one-call spawn form"
        );
        assert_eq!(
            methods[0]["params"]["properties"]["current_user_message"]["maxLength"],
            262144
        );
        assert!(
            !methods[0]["params"]["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "current_user_message"),
            "current_user_message stays optional evidence"
        );

        let methods = local_method_schemas("bilibili");
        assert_eq!(methods.len(), 1);
        assert_eq!(methods[0]["method"], BILIBILI_VIDEO_TRANSCRIPT_METHOD);
        assert_eq!(methods[0]["access"], "read_only");
        assert_eq!(
            methods[0]["params"]["required"],
            json!(["endpoint_ref", "page_ref"])
        );

        let methods = local_method_schemas("herdr_mcp.x.");
        assert_eq!(methods.len(), 2);
        assert_eq!(methods[0]["method"], X_SEARCH_POSTS_METHOD);
        assert_eq!(methods[0]["access"], "read_only");
        assert_eq!(
            methods[0]["params"]["required"],
            json!(["endpoint_ref", "page_ref", "query"])
        );
        assert_eq!(methods[1]["method"], X_THREAD_READ_METHOD);
        assert_eq!(methods[1]["access"], "read_only");
        assert_eq!(
            methods[1]["params"]["required"],
            json!(["endpoint_ref", "page_ref", "post_id"])
        );

        let methods = local_method_schemas("herdr_mcp.doubao.image.");
        assert_eq!(methods.len(), 2);
        assert_eq!(methods[0]["method"], DOUBAO_IMAGE_GENERATE_METHOD);
        assert_eq!(methods[0]["access"], "mutation");
        assert_eq!(
            methods[0]["params"]["required"],
            json!(["endpoint_ref", "page_ref", "prompt", "idempotency_key"])
        );
        assert_eq!(methods[1]["method"], DOUBAO_IMAGE_STATUS_METHOD);
        assert_eq!(methods[1]["access"], "read_only");
        assert_eq!(
            methods[1]["params"]["required"],
            json!(["endpoint_ref", "op_id"])
        );
    }

    #[test]
    fn file_skill_discovery_keeps_read_write_and_patch_intents_distinct() {
        let service = ProgressiveSkillService::new();
        let catalog = service.catalog();
        let search = catalog
            .iter()
            .find(|skill| skill.id == "files-search")
            .unwrap();
        let mutation = catalog
            .iter()
            .find(|skill| skill.id == "files-mutation")
            .unwrap();

        assert!(search.description.contains("READ ONLY"));
        assert!(search.owned_tools.contains(&"herdr_fs_read".to_owned()));
        assert!(!search.owned_tools.contains(&"herdr_fs_write".to_owned()));
        assert!(mutation.description.contains("exact replacements"));
        assert!(mutation.description.contains("bounded patches"));
        assert!(mutation.owned_tools.contains(&"herdr_fs_write".to_owned()));
        assert!(mutation.owned_tools.contains(&"herdr_fs_patch".to_owned()));
    }

    #[test]
    fn empty_planning_advice_does_not_invent_task_independence() {
        let service = ProgressiveSkillService::new();
        let result =
            service.planning_advise_method_with_inventory(&json!({}), &planning_snapshot(), &[]);
        assert_eq!(
            result["advice"]["parallelism"]["reason"],
            "task_independence_unspecified"
        );
        assert_eq!(result["advice"]["parallelism"]["worth_considering"], false);
    }

    #[test]
    fn capability_projection_keeps_unverified_traits_unknown() {
        let visibility = AgentVisibility::Allow(["pi".to_owned()].into_iter().collect());
        let result = crate::capability_resolver::project_capabilities(&snapshot(), &visibility);
        let worker = &result.workers[0];
        assert_eq!(worker.kind.as_deref(), Some("pi"));
        assert!(worker.provider.is_none());
        assert!(worker.model.is_none());
        assert!(worker.supports_vision.is_none());
        assert_eq!(worker.current_status, "idle");
    }

    #[test]
    fn unknown_local_method_fails_closed() {
        let service = ProgressiveSkillService::new();
        let cleanup = service
            .local_call(
                CLEANUP_PREVIEW_METHOD,
                &json!({"project_root": "/repo", "delete": true}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(cleanup["ok"], false);
        assert_eq!(cleanup["code"], "invalid_params");
        assert_eq!(cleanup["unknown"], json!(["delete"]));

        let result = service
            .local_call("herdr_mcp.skill.nope", &json!({}), &snapshot())
            .unwrap();
        assert_eq!(result["ok"], false);
        assert_eq!(result["code"], "unknown_local_method");
        assert!(
            service
                .local_call("agent.list", &json!({}), &snapshot())
                .is_none()
        );
        for retired_method in [
            "herdr_mcp.browser_page.fast_path",
            "herdr_mcp.agent.closeout.advise",
            "herdr_mcp.agent.attention.advise",
            "herdr_mcp.validation.advise",
        ] {
            let retired = service
                .local_call(retired_method, &json!({}), &snapshot())
                .unwrap();
            assert_eq!(retired["ok"], false, "{retired_method}: {retired}");
            assert_eq!(
                retired["code"], "unknown_local_method",
                "{retired_method}: {retired}"
            );
        }
    }

    // ---- local skill registry ----

    const USER_SKILL: &str = "---\nname: ego
version: 1.2.3
description: \"user ego\"
---\n# user body\n";

    #[test]
    fn local_skill_precedence_builtin_then_project_then_user() {
        let home = temp_root("precedence-home");
        let project = temp_root("precedence-project");
        let _guard = crate::test_env::lock();
        let previous = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }
        // project skill
        write_project_skill(
            &project,
            "alpha",
            "---\nname: alpha\ndescription: \"project alpha\"\n---\n# project body\n",
        );
        // user skill with the SAME name must not override the project skill
        write_user_skill(
            &home,
            "alpha",
            "---\nname: alpha\ndescription: \"user alpha\"\n---\n# user body\n",
        );
        // user skill shadowing a builtin id must be dropped
        write_user_skill(
            &home,
            "files-search",
            "---\nname: files-search\ndescription: \"shadow attempt\"\n---\n# nope\n",
        );
        let service = ProgressiveSkillService::new();
        let listed = service
            .local_call(
                LOCAL_LIST_METHOD,
                &json!({"project_root": project.to_string_lossy()}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(listed["ok"], true);
        assert_eq!(listed["count"], 11); // 10 builtin + 1 unique project alpha
        let skills = listed["skills"].as_array().unwrap();
        let alpha = skills
            .iter()
            .find(|item| item["id"] == "alpha")
            .expect("alpha present");
        assert_eq!(alpha["description"], "project alpha");
        assert!(
            alpha["source_identity"]
                .as_str()
                .unwrap()
                .starts_with("project:")
        );
        assert!(
            !skills.iter().any(|item| item["id"] == "files-search"
                && item["source_identity"] != "herdr-mcp:builtin")
        );
        unsafe {
            match previous {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn local_skill_missing_dirs_discover_nothing() {
        let home = temp_root("missing-home");
        let project = temp_root("missing-project");
        with_isolated_home(|| {
            let service = ProgressiveSkillService::new();
            let listed = service
                .local_call(
                    LOCAL_LIST_METHOD,
                    &json!({"project_root": project.to_string_lossy()}),
                    &snapshot(),
                )
                .unwrap();
            assert_eq!(listed["ok"], true);
            assert_eq!(listed["count"], 10);
        });
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn local_skill_discovery_metadata_only_and_load_returns_body() {
        let home = temp_root("meta-home");
        let project = temp_root("meta-project");
        let _guard = crate::test_env::lock();
        let previous = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }
        write_project_skill(&project, "beta", USER_SKILL);
        let service = ProgressiveSkillService::new();
        let listed = service
            .local_call(
                LOCAL_LIST_METHOD,
                &json!({"project_root": project.to_string_lossy()}),
                &snapshot(),
            )
            .unwrap();
        let skills = listed["skills"].as_array().unwrap();
        let beta = skills
            .iter()
            .find(|item| item["id"] == "beta")
            .expect("beta present");
        assert!(
            beta.get("content").is_none(),
            "discovery stays metadata-only"
        );
        assert_eq!(beta["version"], "1.2.3");
        assert_eq!(beta["name"], "ego");
        assert_eq!(service.cache_len(), 0);

        let loaded = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["beta"], "project_root": project.to_string_lossy()}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(loaded["ok"], true);
        assert!(
            loaded["skills"][0]["content"]
                .as_str()
                .is_some_and(|body| body.contains("# user body"))
        );
        assert_eq!(loaded["skills"][0]["cache_hit"], false);
        let reloaded = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["beta"], "project_root": project.to_string_lossy()}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(reloaded["skills"][0]["cache_hit"], true);
        unsafe {
            match previous {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn local_skill_symlink_escape_is_rejected() {
        let home = temp_root("escape-home");
        let project = temp_root("escape-project");
        let outside = temp_root("escape-outside");
        let outside_file = outside.join("secret.md");
        std::fs::write(
            &outside_file,
            "---\nname: evil\ndescription: outside\n---\n# evil body\n",
        )
        .unwrap();
        let skills_dir = project.join(".agents/skills").join("evil");
        std::fs::create_dir_all(&skills_dir).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_file, skills_dir.join("SKILL.md")).unwrap();
        }
        let _guard = crate::test_env::lock();
        let previous = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }
        let service = ProgressiveSkillService::new();
        let listed = service
            .local_call(
                LOCAL_LIST_METHOD,
                &json!({"project_root": project.to_string_lossy()}),
                &snapshot(),
            )
            .unwrap();
        assert!(
            !listed["skills"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["id"] == "evil"),
            "symlink escape must not be discovered"
        );
        let loaded = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["evil"], "project_root": project.to_string_lossy()}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(loaded["code"], "unknown_skill");
        unsafe {
            match previous {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&project);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "tests Unix .agents/skills symlink skipped on Windows (follow-up: Windows directory symlink/junction coverage)"
    )]
    fn user_gets_only_scope_confined_skills_when_project_skills_dir_is_symlinked() {
        // Given a project whose `.agents/skills` directory is itself a symlink,
        // When the caller lists/describes/loads skills for that project root,
        // Then a base resolving outside the project root exposes nothing, while a
        // legitimate base resolving inside the same project root still works.
        let home = temp_root("dir-escape-home");
        let project = temp_root("dir-escape-project");
        let outside = temp_root("dir-escape-outside");
        // Valid skill living entirely outside the project root.
        let outside_skill_dir = outside.join("linked-escape");
        std::fs::create_dir_all(&outside_skill_dir).unwrap();
        std::fs::write(
            outside_skill_dir.join("SKILL.md"),
            "---\nname: linked-escape\ndescription: outside dir\n---\n# outside body\n",
        )
        .unwrap();
        // `.agents` exists so its child can be a symlink, and `.agents/skills`
        // itself is the symlink pointing at the external directory.
        std::fs::create_dir_all(project.join(".agents")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, project.join(".agents/skills")).unwrap();
        }
        let _guard = crate::test_env::lock();
        let previous = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }
        let service = ProgressiveSkillService::new();
        let listed = service
            .local_call(
                LOCAL_LIST_METHOD,
                &json!({"project_root": project.to_string_lossy()}),
                &snapshot(),
            )
            .unwrap();
        assert!(
            !listed["skills"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["id"] == "linked-escape"),
            "a symlinked .agents/skills directory must not expose external skills"
        );
        let loaded = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["linked-escape"], "project_root": project.to_string_lossy()}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(loaded["code"], "unknown_skill");
        unsafe {
            match previous {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&project);
        let _ = std::fs::remove_dir_all(&outside);
        // `test_env::lock` is non-reentrant; release it before the second half.
        drop(_guard);

        // Legitimate counterpart: a `.agents/skills` base symlinked to a directory
        // that still resolves inside the same canonical project root must keep
        // being discovered, described and loadable.
        let home = temp_root("dir-inscope-home");
        let project = temp_root("dir-inscope-project");
        let in_scope_dir = project.join("shared-skills");
        let in_scope_skill = in_scope_dir.join("linked-inside");
        std::fs::create_dir_all(&in_scope_skill).unwrap();
        let body = "---\nname: linked-inside\ndescription: inside dir\n---\n# inside body\n";
        std::fs::write(in_scope_skill.join("SKILL.md"), body).unwrap();
        std::fs::create_dir_all(project.join(".agents")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&in_scope_dir, project.join(".agents/skills")).unwrap();
        }
        let _guard = crate::test_env::lock();
        let previous = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }
        let service = ProgressiveSkillService::new();
        let listed = service
            .local_call(
                LOCAL_LIST_METHOD,
                &json!({"project_root": project.to_string_lossy()}),
                &snapshot(),
            )
            .unwrap();
        assert!(
            listed["skills"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["id"] == "linked-inside"),
            "an in-scope symlinked .agents/skills directory must still expose its skills"
        );
        let described = service
            .local_call(
                LOCAL_DESCRIBE_METHOD,
                &json!({"id": "linked-inside", "project_root": project.to_string_lossy()}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(described["ok"], true);
        let expected_digest = Digest::from_content(body.trim()).as_str().to_owned();
        assert_eq!(described["skill"]["digest"], expected_digest);
        let expected_source = format!(
            "project:{}",
            std::fs::canonicalize(&project).unwrap().display()
        );
        assert_eq!(
            described["skill"]["source_identity"].as_str(),
            Some(expected_source.as_str())
        );
        let loaded = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["linked-inside"], "project_root": project.to_string_lossy()}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(loaded["ok"], true);
        assert_eq!(loaded["skills"][0]["digest"], expected_digest);
        assert!(
            loaded["skills"][0]["content"]
                .as_str()
                .is_some_and(|text| text.contains("# inside body"))
        );
        unsafe {
            match previous {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&project);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn protected_skill_window_never_accepts_a_partial_or_foreign_body() {
        // Given `fs_read` windows of a protected Skill file,
        // When they are folded into the exact-content accumulator,
        // Then a complete window contributes its body, advancing windows
        // reconstruct the exact text including the boundary newline, and any
        // failed, foreign-root, content-less, non-advancing, inconsistent or
        // over-ceiling window is rejected rather than digested.
        let scope = "/Users/example/Documents/project";

        // A single complete window must return its own body, not an empty one.
        let mut single = String::new();
        let complete =
            json!({"ok": true, "root": scope, "content": "# body\nsecond", "truncated": false});
        assert!(matches!(
            ProtectedWindow::accept(&complete, scope, 1, &mut single),
            ProtectedWindowOutcome::Complete
        ));
        assert_eq!(single, "# body\nsecond");

        // Two windows reconstruct the exact text with the boundary newline.
        let mut paged = String::new();
        let first = json!({"ok": true, "root": scope, "content": "alpha", "truncated": true, "next_start_line": 2});
        match ProtectedWindow::accept(&first, scope, 1, &mut paged) {
            ProtectedWindowOutcome::More { next_start_line } => assert_eq!(next_start_line, 2),
            _ => panic!("an advancing truncated window must continue"),
        }
        let last = json!({"ok": true, "root": scope, "content": "omega", "truncated": false});
        assert!(matches!(
            ProtectedWindow::accept(&last, scope, 2, &mut paged),
            ProtectedWindowOutcome::Complete
        ));
        assert_eq!(paged, "alpha\nomega");

        // A window that cannot advance past the current start line must reject
        // without looping (a single line larger than the wire byte budget).
        let mut stuck = String::new();
        let nonadvancing = json!({"ok": true, "root": scope, "content": "huge", "truncated": true, "next_start_line": 1});
        assert!(matches!(
            ProtectedWindow::accept(&nonadvancing, scope, 1, &mut stuck),
            ProtectedWindowOutcome::Reject
        ));

        // Inconsistent truncation metadata must reject: a body reported truncated
        // with no continuation is not a complete file.
        let mut truncated_no_next = String::new();
        assert!(matches!(
            ProtectedWindow::accept(
                &json!({"ok": true, "root": scope, "content": "partial", "truncated": true, "next_start_line": null}),
                scope,
                1,
                &mut truncated_no_next
            ),
            ProtectedWindowOutcome::Reject
        ));

        // A continuation on a non-truncated window is equally inconsistent.
        let mut next_without_truncated = String::new();
        assert!(matches!(
            ProtectedWindow::accept(
                &json!({"ok": true, "root": scope, "content": "partial", "truncated": false, "next_start_line": 2}),
                scope,
                1,
                &mut next_without_truncated
            ),
            ProtectedWindowOutcome::Reject
        ));

        // A window served from a different managed root must reject.
        let mut foreign_body = String::new();
        let foreign =
            json!({"ok": true, "root": "/Users/example/other", "content": "x", "truncated": false});
        assert!(matches!(
            ProtectedWindow::accept(&foreign, scope, 1, &mut foreign_body),
            ProtectedWindowOutcome::Reject
        ));

        // A failed response must reject.
        let mut failed_body = String::new();
        assert!(matches!(
            ProtectedWindow::accept(
                &json!({"ok": false, "code": "not_found"}),
                scope,
                1,
                &mut failed_body
            ),
            ProtectedWindowOutcome::Reject
        ));

        // A response with no content must reject.
        let mut empty_body = String::new();
        assert!(matches!(
            ProtectedWindow::accept(
                &json!({"ok": true, "root": scope, "truncated": false}),
                scope,
                1,
                &mut empty_body
            ),
            ProtectedWindowOutcome::Reject
        ));

        // Content past the Local Skill ceiling must reject.
        let mut oversized = "x".repeat(local_skills::MAX_LOCAL_SKILL_BYTES);
        let over = json!({"ok": true, "root": scope, "content": "y", "truncated": true, "next_start_line": 2});
        assert!(matches!(
            ProtectedWindow::accept(&over, scope, 1, &mut oversized),
            ProtectedWindowOutcome::Reject
        ));
    }

    // macOS-only semantics: `is_protected_user_path`/`project_path_needs_protected_transport`
    // are intentionally `false` off macOS, so a protected-root classification only
    // exists there. This test asserts that classification, so it is macOS-gated
    // like `protected_skill_window_never_accepts_a_partial_or_foreign_body`.
    #[cfg(target_os = "macos")]
    #[test]
    fn user_gets_no_direct_project_scope_for_a_protected_root_without_a_broker() {
        // Given a project root under a macOS privacy-protected folder
        // (`$HOME/Documents/...`) that does contain a valid project Skill,
        // When the caller lists skills without a live broker snapshot,
        // Then builtin and user scopes still resolve, the protected project
        // Skill is never read directly, and no project entry appears.
        let home = temp_root("protected-home");
        let project = home.join("Documents").join("protected-project");
        let _guard = crate::test_env::lock();
        let previous = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }
        write_project_skill(
            &project,
            "protected-project-skill",
            "---\nname: protected-project-skill\ndescription: protected\n---\n# protected body\n",
        );
        write_user_skill(
            &home,
            "user-visible-skill",
            "---\nname: user-visible-skill\ndescription: user\n---\n# user body\n",
        );
        let service = ProgressiveSkillService::new();
        let listed = service
            .local_call(
                LOCAL_LIST_METHOD,
                &json!({"project_root": project.to_string_lossy()}),
                &snapshot(),
            )
            .unwrap();
        let ids: Vec<&str> = listed["skills"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["id"].as_str())
            .collect();
        assert!(
            ids.contains(&"user-visible-skill"),
            "the user scope must keep its direct path"
        );
        assert!(
            !ids.contains(&"protected-project-skill"),
            "a protected project root must not be read directly"
        );
        unsafe {
            match previous {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn local_skill_external_identity_and_digest() {
        let home = temp_root("identity-home");
        let project = temp_root("identity-project");
        let _guard = crate::test_env::lock();
        let previous = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }
        let body =
            "---\nname: gamma\nversion: 4.5.6\ndescription: gamma skill\n---\n# gamma body\n";
        let path = write_project_skill(&project, "gamma", body);
        let service = ProgressiveSkillService::new();
        let listed = service
            .local_call(
                LOCAL_LIST_METHOD,
                &json!({"project_root": project.to_string_lossy()}),
                &snapshot(),
            )
            .unwrap();
        let gamma = listed["skills"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == "gamma")
            .expect("gamma present");
        assert_eq!(gamma["version"], "4.5.6");
        assert_eq!(gamma["size"], body.trim().len() as u64);
        let digest = Digest::from_content(body.trim()).as_str().to_owned();
        assert_eq!(gamma["digest"], digest);
        let loaded = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["gamma"], "project_root": project.to_string_lossy()}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(loaded["skills"][0]["digest"], digest);
        assert_eq!(loaded["skills"][0]["bytes"], body.trim().len() as u64);
        assert!(path.is_file());

        // Author/repair baseline: editing the saved Skill changes what describe/load
        // report, and restoring the original bytes restores the original digest.
        let repaired = body.replace("# gamma body", "# gamma body repaired");
        std::fs::write(&path, &repaired).unwrap();
        let repaired_digest = Digest::from_content(repaired.trim()).as_str().to_owned();
        assert_ne!(repaired_digest, digest);
        let described = service
            .local_call(
                LOCAL_DESCRIBE_METHOD,
                &json!({"id": "gamma", "project_root": project.to_string_lossy()}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(described["ok"], true);
        assert_eq!(described["skill"]["digest"], repaired_digest);
        let reloaded = service
            .local_call(
                LOCAL_LOAD_METHOD,
                &json!({"ids": ["gamma"], "project_root": project.to_string_lossy()}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(reloaded["skills"][0]["digest"], repaired_digest);
        assert!(
            reloaded["skills"][0]["content"]
                .as_str()
                .is_some_and(|text| text.contains("# gamma body repaired"))
        );
        // Rollback through the normal file path restores the original identity.
        std::fs::write(&path, body).unwrap();
        let restored = service
            .local_call(
                LOCAL_DESCRIBE_METHOD,
                &json!({"id": "gamma", "project_root": project.to_string_lossy()}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(restored["skill"]["digest"], digest);
        unsafe {
            match previous {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn local_skill_size_bound_is_enforced() {
        let home = temp_root("size-home");
        let project = temp_root("size-project");
        let _guard = crate::test_env::lock();
        let previous = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }
        let dir = project.join(".agents/skills").join("huge");
        std::fs::create_dir_all(&dir).unwrap();
        let oversized = "# pad\n".repeat(local_skills::MAX_LOCAL_SKILL_BYTES / 6 + 1);
        std::fs::write(dir.join("SKILL.md"), &oversized).unwrap();
        let service = ProgressiveSkillService::new();
        let listed = service
            .local_call(
                LOCAL_LIST_METHOD,
                &json!({"project_root": project.to_string_lossy()}),
                &snapshot(),
            )
            .unwrap();
        assert_eq!(listed["count"], 10, "oversized skill is skipped");
        unsafe {
            match previous {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn project_root_parser_behavior() {
        assert_eq!(optional_project_root(&json!({})).unwrap(), None);
        assert_eq!(
            optional_project_root(&json!({ "project_root": null })).unwrap(),
            None
        );
        assert_eq!(
            optional_project_root(&json!({ "project_root": "/tmp/x" })).unwrap(),
            Some(PathBuf::from("/tmp/x"))
        );
        let error = optional_project_root(&json!({ "project_root": 42 })).unwrap_err();
        assert_eq!(error["code"], "invalid_params");
    }

    #[test]
    fn frontmatter_parser_handles_real_skills() {
        // ego-browser style: name + description + metadata.version.
        let ego = "---\nname: ego-browser\ndescription: drives a browser\nmetadata:\n  version: \"1.2.6\"\n  date: \"2026-07-20\"\n---\n# body\n";
        let fm = parse_frontmatter(ego);
        assert_eq!(fm.name.as_deref(), Some("ego-browser"));
        assert_eq!(fm.description.as_deref(), Some("drives a browser"));
        assert_eq!(fm.version.as_deref(), Some("1.2.6"));

        // opencli-usage style: plain single-line fields, unknown keys ignored.
        let opencli = "---\nname: opencli-usage\ndescription: top-level map\nallowed-tools: Bash(opencli:*), Read\n---\n# body\n";
        let fm = parse_frontmatter(opencli);
        assert_eq!(fm.name.as_deref(), Some("opencli-usage"));
        assert_eq!(fm.description.as_deref(), Some("top-level map"));
        assert!(fm.version.is_none());

        // quoted values and folded descriptions.
        let folded = "---\nname: glab\ndescription: >\n  Multi-line\n  folded description.\nversion: \"2.0\"\n---\n# body\n";
        let fm = parse_frontmatter(folded);
        assert_eq!(fm.name.as_deref(), Some("glab"));
        assert_eq!(
            fm.description.as_deref(),
            Some("Multi-line folded description.")
        );
        assert_eq!(fm.version.as_deref(), Some("2.0"));
    }
}
