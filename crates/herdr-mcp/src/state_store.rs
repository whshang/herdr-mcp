//! Shared local state store backed by SQLite.
//!
//! This is the *foundation* layer for the Reliability Kernel (rust-rearchitecture
//! Phase 7/8): durable operation ledgers, idempotency records, and exec session
//! metadata that must survive a runtime restart. It deliberately does **not**:
//!
//! - expose an MCP tool (no public/epoch-2 contract change);
//! - hold Herdr live workspace/pane/agent snapshots (live state is authoritative);
//! - hold Git live state, stdout/stderr blobs, or API keys/secrets;
//! - know anything about `prompt`, `exec_sessions` runtime behavior, or `runtime`.
//!
//! The store guarantees a well-formed, versioned SQLite file plus a small
//! transactional API. `herdr_prompt` is the first live consumer through the
//! durable operations ledger; exec-session and continuity consumers remain
//! incremental follow-ups.

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
pub(crate) mod bridge_open;
pub(crate) mod decision_gates;
pub mod mutation_leases;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) mod ro_snapshot;
mod schema;
pub(crate) mod work_journal;
use mutation_leases::ensure_mutation_leases_auxiliary_schema;
pub use mutation_leases::{
    MutationLeaseAcquireInput, MutationLeaseAcquireOutcome, MutationLeaseEnforcementVerdict,
    MutationLeaseRecord, MutationLeaseReleaseInput, MutationLeaseReleaseOutcome,
    MutationLeaseRenewInput, MutationLeaseRenewOutcome,
};
use work_journal::ensure_work_journal_auxiliary_schema;

use schema::{
    FirstOpenFailure, META_SCHEMA_VERSION, db_file_name, ensure_agent_tasks_auxiliary_schema,
    ensure_browser_archive_auxiliary_schema, ensure_browser_dispatch_auxiliary_schema,
    ensure_browser_source_turn_auxiliary_schema, ensure_parent_dirs, first_open_deadline, migrate,
    open_connection_until, prepare_db_file, reject_symlink,
};
#[cfg(unix)]
use schema::{secure_dir, set_mode};

/// How long a writer waits on a locked database before erroring.
pub const BUSY_TIMEOUT_MS: i64 = 5_000;

/// Durable retention window for a current-conversation source turn. An
/// observation older than this is no longer resolvable and is pruned on the
/// next observe/resolve.
pub const BROWSER_SOURCE_TURN_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;
const BROWSER_ARCHIVE_CLAIM_LEASE_MS: i64 = 30_000;
/// #771: how long one rejected `source_turn.observe` keeps classifying a later
/// dispatch of the same turn as `source_session_not_registered`. A brand-new
/// chat registers its `/c/<id>` session after the first send, which the UAT
/// measured in minutes, so the window must outlive the extension's 4.5s retry
/// schedule without turning into durable state.
const BROWSER_UNREGISTERED_SOURCE_TURN_TTL_MS: i64 = 10 * 60 * 1000;
/// Bounded capacity of the same in-memory record; oldest evidence is evicted.
const BROWSER_UNREGISTERED_SOURCE_TURN_CAPACITY: usize = 32;

/// Max migration version the current binary understands. Keep this numeric so
/// release manifests can pin rollback-compatible durable-state readers; tests
/// assert it remains exactly equal to the append-only migration count.
pub const SCHEMA_VERSION: i64 = 16;

// ---------------------------------------------------------------------------
// Durable-state schema policy
//
// The schema owner — migration SQL, the ordered migration list, connection
// setup, and file-security helpers — lives in `state_store/schema.rs`.
// `SCHEMA_VERSION` and `BUSY_TIMEOUT_MS` intentionally stay in this file:
// release tooling and CI parse `state_store.rs` as the source location of the
// durable state schema version, so the numeric schema literal keeps living where
// those consumers read it.
//
// Every migration is explicit, idempotent (`IF NOT EXISTS`), and applied inside
// a single transaction together with the version bump, so a partially-applied
// migration can never be observed as "complete". Never edit an applied
// migration in place: append a new entry. A store whose stored version is
// *higher* than `MIGRATIONS.len()` is refused (fail-closed, no silent downgrade).
// ---------------------------------------------------------------------------

/// Existing durable operation found while reserving an idempotency key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationRecord {
    pub op_id: String,
    pub request_hash: String,
    pub phase: Option<String>,
    pub state: Option<String>,
    pub result_json: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: Option<i64>,
}

/// Generic durable operation ledger record used by Runtime-owned background
/// consumers that need to reopen an existing operation by its stable id.
///
/// This intentionally reuses the existing `operations` table instead of
/// introducing a second task database or scheduler authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationLedgerRecord {
    pub op_id: String,
    pub kind: String,
    pub idempotency_key: Option<String>,
    pub request_hash: Option<String>,
    pub phase: Option<String>,
    pub state: Option<String>,
    pub result_json: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, Copy)]
pub struct OperationLedgerInput<'a> {
    pub op_id: &'a str,
    pub kind: &'a str,
    pub idempotency_key: Option<&'a str>,
    pub request_hash: Option<&'a str>,
    pub phase: &'a str,
    pub state: &'a str,
    pub result_json: &'a str,
    pub now_ms: i64,
    pub expires_at: Option<i64>,
}

/// Result of atomically reserving an operation idempotency slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperationReservation {
    Reserved,
    Existing(OperationRecord),
    /// A new `browser_page.action` reservation was rolled back because the
    /// state DB already holds more than the bounded cap of durable unknown
    /// tombstones. No actuation may happen; operator reconciliation is
    /// required before further high-risk mutations are admitted.
    CapacityExhausted,
}
/// #332 D-2: durable `client_request_id` ledger record in `operations`. Kept
/// separate from `OperationRecord` because the D-1 replay rules need
/// `boot_id` and the reservation payload — fields the generic path does not
/// select — without disturbing `herdr_exec`/`herdr_prompt` callers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientRequestRecord {
    pub op_id: String,
    pub request_hash: String,
    pub phase: Option<String>,
    pub state: Option<String>,
    pub result_json: Option<String>,
    pub boot_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: Option<i64>,
}

impl ClientRequestRecord {
    /// Parsed `result_json`; absent or malformed JSON reads as null.
    pub fn result(&self) -> serde_json::Value {
        self.result_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or(serde_json::Value::Null)
    }
}

/// Outcome of atomically reserving a `client_request_id` slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientRequestReservation {
    Reserved,
    Existing(ClientRequestRecord),
    /// The durable ledger is at its row cap and no expired read-only terminal
    /// row was evictable: the submission is refused, never silently executed.
    CapacityExhausted,
}

/// Admission limit for unresolved (`pending` + `unknown`) `browser_page.action`
/// reservations in `operations`.
pub const BROWSER_PAGE_UNRESOLVED_CAP: i64 = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserPageReconcileVerdict {
    Applied,
    NotApplied,
}

impl BrowserPageReconcileVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::NotApplied => "not_applied",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim() {
            "applied" => Ok(Self::Applied),
            "not_applied" | "not-applied" => Ok(Self::NotApplied),
            other => Err(format!(
                "invalid reconcile verdict '{other}' (expected applied or not_applied)"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BrowserPageUnknownItem {
    pub op_id: String,
    pub idempotency_key: Option<String>,
    pub state: String,
    pub phase: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: Option<i64>,
    pub result_json: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BrowserPageUnknownSummary {
    pub unresolved_cap: i64,
    pub unresolved_count: i64,
    pub pending_count: i64,
    pub expired_pending_count: i64,
    pub unknown_count: i64,
    pub reconciled_count: i64,
    pub items: Vec<BrowserPageUnknownItem>,
}

#[derive(Debug, Clone, Copy)]
pub struct BrowserPageReconcileInput<'a> {
    pub op_id: &'a str,
    pub verdict: BrowserPageReconcileVerdict,
    pub operator: &'a str,
    pub evidence: &'a str,
    pub now_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BrowserPageReconcileOutcome {
    pub op_id: String,
    pub idempotency_key: Option<String>,
    pub verdict: BrowserPageReconcileVerdict,
    pub operator: String,
    pub evidence: String,
    pub reconciled_at_ms: i64,
    pub audit_op_id: String,
    pub idempotent_replay: bool,
    pub unresolved_cap: i64,
    pub unresolved_before: i64,
    pub unresolved_after: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct ContinuityAccountScope<'a> {
    pub provider: &'a str,
    pub account_ref: &'a str,
    pub space_ref: Option<&'a str>,
    pub session_ref: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedContinuityScope {
    pub provider: String,
    pub account_ref: String,
    pub space_ref: Option<String>,
    pub session_ref: String,
}

impl ResolvedContinuityScope {
    pub fn as_scope(&self) -> ContinuityAccountScope<'_> {
        ContinuityAccountScope {
            provider: &self.provider,
            account_ref: &self.account_ref,
            space_ref: self.space_ref.as_deref(),
            session_ref: Some(&self.session_ref),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ContinuityTurnInput<'a> {
    pub continuity_id: &'a str,
    pub conversation_id: &'a str,
    pub workspace_id: Option<&'a str>,
    pub project_id: Option<&'a str>,
    pub title: Option<&'a str>,
    pub message_id: &'a str,
    pub role: &'a str,
    pub text: &'a str,
    pub fingerprint: Option<&'a str>,
    pub observed_at: i64,
}

/// Inputs for the #834 auto-attach of a durable continuity chain to a WebChat
/// conversation that a dispatched or auto-bound ChatGPT session already owns.
#[derive(Debug, Clone, Copy)]
pub struct ContinuityAttachInput<'a> {
    /// Primary conversation identity. For ChatGPT this is the provider-native
    /// conversation id, exactly the identity `continuity_for_conversation` and
    /// `/extension/continuity/resolve` receive from the extension.
    pub conversation_id: &'a str,
    /// Additional identities that must resolve to the same chain, such as the
    /// canonical conversation URL the extension journals its turns under.
    pub conversation_aliases: &'a [&'a str],
    pub provider: Option<&'a str>,
    pub account_ref: Option<&'a str>,
    pub space_ref: Option<&'a str>,
    pub session_ref: Option<&'a str>,
    pub workspace_id: Option<&'a str>,
    pub project_id: Option<&'a str>,
    pub title: Option<&'a str>,
    pub observed_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuityAttachRecord {
    pub continuity_id: String,
    /// True when this call created the chain; a repeated attach reports false.
    pub created: bool,
    /// True when this call added a workspace binding row.
    pub workspace_bound: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuityTurnRecord {
    pub conversation_id: String,
    pub message_id: String,
    pub role: String,
    pub text: String,
    pub observed_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuityResumeRecord {
    pub continuity_id: String,
    pub title: Option<String>,
    pub project_id: Option<String>,
    pub status: String,
    pub checkpoint: Option<String>,
    pub turns: Vec<ContinuityTurnRecord>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuityCandidate {
    pub continuity_id: String,
    pub title: Option<String>,
    pub project_id: Option<String>,
    pub status: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ContinuitySearchInput<'a> {
    pub project_id: Option<&'a str>,
    pub repo_id: Option<&'a str>,
    pub workspace_id: Option<&'a str>,
    pub conversation_id: Option<&'a str>,
    pub query: Option<&'a str>,
    pub limit: usize,
    pub allow_empty_project: bool,
    pub provider_filter: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuitySearchCandidate {
    pub continuity_id: String,
    pub title: Option<String>,
    pub project_id: Option<String>,
    pub project_ref: Option<String>,
    pub repo_id: Option<String>,
    pub work_chain_id: Option<String>,
    pub status: String,
    pub updated_at: i64,
    pub workspace_ids: Vec<String>,
    pub recent_user_excerpt: Option<String>,
    pub recent_assistant_excerpt: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct WorkMemoryBindingInput<'a> {
    pub continuity_id: &'a str,
    pub project_ref: &'a str,
    pub repo_id: &'a str,
    pub work_chain_id: &'a str,
    pub provider: &'a str,
    pub account_ref: Option<&'a str>,
    pub space_ref: Option<&'a str>,
    pub session_ref: &'a str,
    pub bound_at: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct WorkMemoryTurnInput<'a> {
    pub continuity_id: &'a str,
    pub provider: &'a str,
    pub account_ref: Option<&'a str>,
    pub space_ref: Option<&'a str>,
    pub session_ref: &'a str,
    pub provider_message_ref: &'a str,
    pub role: &'a str,
    pub text: &'a str,
    pub fingerprint: Option<&'a str>,
    pub observed_at: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct WorkMemoryEvidenceInput<'a> {
    pub continuity_id: &'a str,
    pub kind: &'a str,
    pub content: &'a str,
    pub provider: Option<&'a str>,
    pub account_ref: Option<&'a str>,
    pub space_ref: Option<&'a str>,
    pub session_ref: Option<&'a str>,
    pub portable_source: Option<WorkMemoryPortableSourceInput<'a>>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct WorkMemoryPortableSourceInput<'a> {
    pub repo_id: &'a str,
    pub commit_sha: &'a str,
    pub repo_relative_path: &'a str,
    pub line_start: Option<i64>,
    pub line_end: Option<i64>,
}

#[derive(Debug, Clone, Copy)]
pub struct WorkMemoryCheckpointInput<'a> {
    pub continuity_id: &'a str,
    pub expected_checkpoint_revision: i64,
    pub summary: &'a str,
    pub checkpoint_json: &'a str,
    pub through_message_id: Option<&'a str>,
    pub through_evidence_id: Option<&'a str>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkMemoryPortableEvidenceRef {
    pub kind: String,
    pub repo_id: String,
    pub commit_sha: String,
    pub repo_relative_path: String,
    pub line_start: Option<i64>,
    pub line_end: Option<i64>,
    pub evidence_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkMemoryEvidenceAppendRecord {
    pub evidence_id: String,
    pub sha256: String,
    pub portable_ref: Option<WorkMemoryPortableEvidenceRef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkMemoryTurnRecord {
    pub provider: String,
    pub account_ref: String,
    pub space_ref: String,
    pub session_ref: String,
    pub provider_message_ref: String,
    pub role: String,
    pub text: String,
    pub observed_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkMemoryTurnAppendRecord {
    pub inserted: bool,
    pub message_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkMemoryCheckpointRecord {
    pub revision: i64,
    pub summary: String,
    pub checkpoint_json: String,
    pub sha256: String,
    pub through_message_id: Option<String>,
    pub through_evidence_id: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkMemoryEvidenceRecord {
    pub evidence_id: String,
    pub kind: String,
    pub content: String,
    pub sha256: String,
    pub provider: Option<String>,
    pub session_ref: Option<String>,
    pub portable_ref: Option<WorkMemoryPortableEvidenceRef>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkMemoryResumeRecord {
    pub continuity_id: String,
    pub project_ref: String,
    pub repo_id: String,
    pub work_chain_id: String,
    pub checkpoint_revision: i64,
    pub retention_policy: String,
    pub checkpoint: Option<WorkMemoryCheckpointRecord>,
    pub turns: Vec<WorkMemoryTurnRecord>,
    pub turns_truncated: bool,
    pub evidence: Vec<WorkMemoryEvidenceRecord>,
    pub evidence_truncated: bool,
    pub evidence_refs: Vec<WorkMemoryPortableEvidenceRef>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkMemorySearchHit {
    pub source_kind: String,
    pub source_id: String,
    pub excerpt: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkMemorySearchBoundary {
    pub continuity_id: String,
    pub checkpoint_revision: i64,
    pub through_evidence_id: Option<String>,
    pub max_fts_rowid: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkMemorySearchPage {
    pub hits: Vec<WorkMemorySearchHit>,
    pub boundary: WorkMemorySearchBoundary,
    pub next_offset: usize,
    pub has_more: bool,
    pub has_portable_source_claims: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct WorkMemorySearchPageOptions<'a> {
    pub limit: usize,
    pub offset: usize,
    pub expected_boundary: Option<&'a WorkMemorySearchBoundary>,
}

#[derive(Debug, Clone, Copy)]
pub struct BrowserEndpointRegistrationInput<'a> {
    pub device_id: &'a str,
    pub profile_seed: &'a str,
    pub browser_family: &'a str,
    pub extension_version: &'a str,
    pub observed_at: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct BrowserEndpointConsentInput<'a> {
    pub endpoint_ref: &'a str,
    pub expected_revision: i64,
    #[allow(dead_code)] // consent input kept for API symmetry with tool-bridge flags
    pub webchat_control_allowed: bool,
    pub tool_bridge_allowed: bool,
    pub tool_bridge_mutation_allowed: bool,
    pub observed_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserEndpointRecord {
    pub endpoint_ref: String,
    pub device_id: String,
    pub browser_family: String,
    pub extension_version: String,
    pub webchat_control_allowed: bool,
    pub tool_bridge_allowed: bool,
    pub tool_bridge_mutation_allowed: bool,
    pub consent_revision: i64,
    pub first_observed_at: i64,
    pub last_observed_at: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct BrowserProviderObservationInput<'a> {
    pub endpoint_ref: &'a str,
    pub provider: &'a str,
    pub adapter_protocol_version: i64,
    pub observation_generation: i64,
    pub capabilities_json: &'a str,
    pub observed_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserProviderStateRecord {
    pub endpoint_ref: String,
    pub provider: String,
    pub adapter_protocol_version: i64,
    pub observation_generation: i64,
    pub capabilities_json: String,
    pub observed_at: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct BrowserResourceObservationInput<'a> {
    pub endpoint_ref: &'a str,
    pub provider: &'a str,
    pub kind: &'a str,
    pub parent_ref: Option<&'a str>,
    pub native_identity: &'a str,
    pub display_label: Option<&'a str>,
    pub observation_generation: i64,
    pub observed_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserResourceRecord {
    pub resource_ref: String,
    pub endpoint_ref: String,
    pub provider: String,
    pub kind: String,
    pub parent_ref: Option<String>,
    pub native_identity_sha256: String,
    pub display_label: Option<String>,
    pub observation_generation: i64,
    pub first_observed_at: i64,
    pub last_observed_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserResourceLocatorRecord {
    pub resource_ref: String,
    pub canonical_url: String,
    pub observation_generation: i64,
    pub observed_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserSessionArchiveIntentRecord {
    pub archive_ref: String,
    pub endpoint_ref: String,
    pub provider: String,
    pub session_ref: String,
    pub source_user_text_sha256: String,
    pub request_digest: String,
    pub idempotency_key_digest: String,
    pub state: String,
    pub requested_generation: i64,
    pub execution_generation: Option<i64>,
    pub claim_attempt: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub claimed_at: Option<i64>,
    pub completed_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserSessionArchiveIntentReservation {
    Reserved(BrowserSessionArchiveIntentRecord),
    Existing(BrowserSessionArchiveIntentRecord),
}

#[derive(Debug, Clone, Copy)]
pub struct BrowserSessionReservationInput<'a> {
    pub endpoint_ref: &'a str,
    pub provider: &'a str,
    pub account_ref: &'a str,
    pub space_ref: Option<&'a str>,
    pub display_label: &'a str,
    pub expected_generation: i64,
    pub idempotency_key_digest: &'a str,
    pub request_digest: &'a str,
    pub created_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserSessionReservationRecord {
    pub reservation_ref: String,
    pub endpoint_ref: String,
    pub provider: String,
    pub account_ref: String,
    pub space_ref: Option<String>,
    pub display_label: String,
    pub expected_generation: i64,
    pub idempotency_key_digest: String,
    pub request_digest: Option<String>,
    pub delivery_state: String,
    /// Exact provider user-message identity proven accepted for the first
    /// assignment. Persisted so the crash window between provider acceptance
    /// and synthesized dispatch creation can still be settled.
    pub accepted_user_message_ref: Option<String>,
    pub state: String,
    pub session_ref: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserSessionReservation {
    Reserved(BrowserSessionReservationRecord),
    Existing(BrowserSessionReservationRecord),
}

#[derive(Debug, Clone, Copy)]
pub struct BrowserResourceResolveInput<'a> {
    pub endpoint_ref: &'a str,
    pub provider: &'a str,
    pub kind: &'a str,
    pub parent_ref: Option<&'a str>,
    pub display_label: Option<&'a str>,
    pub expected_observation_generation: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserDeliveryState {
    NotApplied,
    Applied,
    Uncertain,
    Rejected,
    BrowserOffline,
    ResourceUnavailable,
    Stopped,
}

impl BrowserDeliveryState {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "not_applied" => Ok(Self::NotApplied),
            "applied" => Ok(Self::Applied),
            "uncertain" => Ok(Self::Uncertain),
            "rejected" => Ok(Self::Rejected),
            "browser_offline" => Ok(Self::BrowserOffline),
            "resource_unavailable" => Ok(Self::ResourceUnavailable),
            "stopped" => Ok(Self::Stopped),
            _ => Err("browser_delivery_state_invalid".to_owned()),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotApplied => "not_applied",
            Self::Applied => "applied",
            Self::Uncertain => "uncertain",
            Self::Rejected => "rejected",
            Self::BrowserOffline => "browser_offline",
            Self::ResourceUnavailable => "resource_unavailable",
            Self::Stopped => "stopped",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BrowserDispatchAuthorizationInput<'a> {
    pub principal_ref: &'a str,
    pub connector_id: &'a str,
    pub grant_generation: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct BrowserDispatchReserveInput<'a> {
    pub endpoint_ref: &'a str,
    pub provider: &'a str,
    pub operation: &'a str,
    pub target_session_ref: &'a str,
    pub request_digest: &'a str,
    pub message_digest: &'a str,
    /// Whitespace-canonical digest of the same message. `Some` for new
    /// reservations so a later uncertain-dispatch reconcile can compare the
    /// accepted provider text the same way the live submit path does. Legacy
    /// callers may pass `None`; their row then reconciles raw-only.
    pub message_canonical_digest: Option<&'a str>,
    pub reasoning_effort: Option<&'a str>,
    pub required_apps: &'a [&'a str],
    pub expected_generation: i64,
    pub idempotency_key_digest: &'a str,
    pub parent_dispatch_id: Option<&'a str>,
    pub authorization: Option<BrowserDispatchAuthorizationInput<'a>>,
    pub work_chain_id: Option<&'a str>,
    pub lane_id: Option<&'a str>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct BrowserDispatchUpdateInput<'a> {
    pub dispatch_id: &'a str,
    pub expected_generation: i64,
    pub delivery_state: BrowserDeliveryState,
    pub generation_owner: Option<i64>,
    /// Exact accepted provider user-message identity, persisted atomically with
    /// a proven-applied settlement. `None` leaves any recorded ref unchanged.
    pub accepted_user_message_ref: Option<&'a str>,
    pub updated_at: i64,
}

/// The user turn one settled `browser_dispatch.submit` actually delivered to its
/// target session.
///
/// The hidden/auto-submit browser path produces no DOM `source_turn.observe`, so
/// the runtime-side proof of the delivered turn is the only source-turn evidence
/// a later WebChat `agent.task.dispatch` can bind to. Only the digest of the
/// trimmed submitted text is carried; plaintext never reaches the store.
#[derive(Debug, Clone, Copy)]
pub struct BrowserDispatchSourceTurn<'a> {
    pub session_ref: &'a str,
    pub user_text_sha256: &'a str,
    pub observed_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserDispatchRecord {
    pub dispatch_id: String,
    pub endpoint_ref: String,
    pub provider: String,
    pub operation: String,
    pub target_session_ref: String,
    pub request_digest: String,
    pub message_digest: String,
    pub message_canonical_digest: Option<String>,
    pub reasoning_effort: Option<String>,
    pub required_apps: Vec<String>,
    pub expected_generation: i64,
    pub idempotency_key_digest: String,
    pub parent_dispatch_id: Option<String>,
    pub authorization_principal_ref: Option<String>,
    pub authorization_connector_id: Option<String>,
    pub authorization_grant_generation: Option<i64>,
    pub delivery_state: BrowserDeliveryState,
    pub generation_owner: Option<i64>,
    pub accepted_user_message_ref: Option<String>,
    pub result_assistant_message_ref: Option<String>,
    pub result_turn_message_id: Option<String>,
    pub result_evidence_id: Option<String>,
    pub result_settled_at: Option<i64>,
    pub work_chain_id: Option<String>,
    pub lane_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserDispatchReservation {
    Reserved(BrowserDispatchRecord),
    Existing(BrowserDispatchRecord),
}

/// Exact identity of a finalized worker assistant turn that should settle one
/// already-applied `browser_dispatch.submit`.
#[derive(Debug, Clone, Copy)]
pub struct BrowserDispatchResultInput<'a> {
    pub provider: &'a str,
    pub session_ref: &'a str,
    pub expected_generation: i64,
    pub accepted_user_message_ref: &'a str,
    pub assistant_message_ref: &'a str,
    pub assistant_text: &'a str,
    pub observed_at: i64,
}

/// Durable settlement outcome returned to the trusted Extension IPC boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserDispatchResultRecord {
    pub dispatch: BrowserDispatchRecord,
    pub turn_message_id: String,
    pub evidence_id: String,
    pub replayed: bool,
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

/// An opened state store. Single-owner (not `Sync`); transaction helpers take
/// `&mut self`.
#[derive(Debug)]
pub struct StateStore {
    path: Option<PathBuf>,
    conn: Connection,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    _temp_snapshot: Option<ro_snapshot::TempSnapshotDir>,
    /// #771: turns the extension delivered while their conversation had no
    /// session row yet (a brand-new chat). Memory only: it is diagnostic
    /// evidence for one `parent_session.reason`, never binding authority, and
    /// it resets with the process.
    unregistered_source_turns: Vec<UnregisteredSourceTurn>,
    /// 1.2/S2: bounded in-memory `client_request_id` ledger. Deliberately not
    /// persisted — a restart makes resubmission a fresh request and makes
    /// `request.status` answer `unknown`, which the design doc prescribes.
    request_ledger: crate::request_ledger::RequestLedger,
    /// #332 D-2: per-boot identity minted at `open`. Persisted
    /// `client_request_id` reservations record it so a reservation seen after
    /// a restart can tell "still running" from "crashed mid-flight" and mark
    /// the row `unknown` instead of replaying.
    durable_boot_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UnregisteredSourceTurn {
    provider: String,
    user_text_sha256: String,
    recorded_at: i64,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
const MAX_SNAPSHOT_DB_BYTES: u64 = 256 * 1024 * 1024;
#[cfg(any(target_os = "macos", target_os = "linux"))]
const MAX_SNAPSHOT_WAL_BYTES: u64 = 256 * 1024 * 1024;

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn resolve_snapshot_db_path(db_path: &Path) -> Result<PathBuf, String> {
    if db_path.is_absolute() {
        Ok(db_path.to_path_buf())
    } else {
        Ok(std::env::current_dir()
            .map_err(|error| format!("cannot resolve current directory: {error}"))?
            .join(db_path))
    }
}

/// Read an existing SQLite database at `db_path` inside a single read
/// transaction using the strict read-only VFS (when `-wal` + `-shm` exist) or a
/// `PENDING_BYTE` lock-proven private snapshot (when `-shm` is absent). Never
/// creates sidecars or opens a live mutable file with `immutable=1`.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn read_existing_sqlite_snapshot<T>(
    db_path: &Path,
    read_fn: impl FnMut(&Connection) -> Result<T, String>,
) -> Result<Option<T>, String> {
    match std::fs::symlink_metadata(db_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(format!(
                    "state database {} must be a regular file",
                    db_path.display()
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "cannot inspect state database {}: {error}",
                db_path.display()
            ));
        }
    }
    let abs_path = resolve_snapshot_db_path(db_path)?;
    let parent = abs_path.parent().ok_or_else(|| {
        format!(
            "state database {} has no parent directory",
            abs_path.display()
        )
    })?;
    let file_name = abs_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("state database {} has invalid filename", abs_path.display()))?;
    ro_snapshot::read_existing_db_in_single_ro_tx(
        parent,
        file_name,
        MAX_SNAPSHOT_DB_BYTES,
        MAX_SNAPSHOT_WAL_BYTES,
        "state database",
        read_fn,
    )
}

/// Execute a single-read-transaction preflight query against `<dir>/state.db`
/// using the strict read-only VFS / `PENDING_BYTE` lock protocol.
#[cfg(target_os = "macos")]
pub(crate) fn read_existing_service_preflight<T>(
    dir: &Path,
    read_fn: impl FnMut(&Connection) -> Result<T, String>,
) -> Result<T, String> {
    reject_symlink(dir, "state dir")?;
    let abs_dir = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| format!("cannot resolve current directory: {error}"))?
            .join(dir)
    };
    ro_snapshot::read_existing_db_in_single_ro_tx(
        &abs_dir,
        "state.db",
        MAX_SNAPSHOT_DB_BYTES,
        MAX_SNAPSHOT_WAL_BYTES,
        "service state database",
        read_fn,
    )?
    .ok_or_else(|| "service state database is missing".to_owned())
}

/// Stage a private writable copy of `db_path` (plus any `-wal`) under an
/// exclusive `PENDING_BYTE` lock proof for `VACUUM INTO` without opening or
/// creating sidecars on the source file.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn open_temp_snapshot_for_vacuum(
    db_path: &Path,
) -> Result<(Connection, ro_snapshot::TempSnapshotDir), String> {
    reject_symlink(db_path, "database file")?;
    let abs_path = resolve_snapshot_db_path(db_path)?;
    ro_snapshot::open_existing_db_for_vacuum(
        &abs_path,
        MAX_SNAPSHOT_DB_BYTES,
        MAX_SNAPSHOT_WAL_BYTES,
        "state database",
    )
}

/// Numbered migrations plus the additive auxiliary schema chain executed on
/// every store open. All of it runs in one IMMEDIATE transaction so concurrent
/// first-opens of the same fresh store serialize at a single write lock and a
/// single commit instead of reacquiring the lock once per migration and racing
/// the probe/ALTER window into duplicate-column errors.
///
/// A peer's whole bootstrap can outlast this connection's `busy_timeout`, so the
/// chain is retried inside the open's single contention deadline instead of
/// failing the open: every step is idempotent (the schema version is re-read
/// under the write lock), which is exactly the state a later peer finds after
/// the first one commits. Only a typed `SQLITE_BUSY` / `SQLITE_LOCKED` failure is
/// retried; a permanent failure such as an invalid `schema_version` returns at
/// once, and the whole open cannot outlast the deadline.
fn run_first_open_schema_chain(
    conn: &mut Connection,
    deadline: std::time::Instant,
) -> Result<(), String> {
    // Zero per-statement wait: the chain has many statements, and letting each
    // of them spend `busy_timeout` would multiply the budget. The outer loop
    // paces the retries instead.
    schema::retry_first_open_step(
        conn,
        deadline,
        std::time::Duration::ZERO,
        run_first_open_schema_chain_once,
    )?;
    // The attempts above capped the wait to what the budget had left;
    // statements after the open keep the normal busy timeout.
    conn.busy_timeout(std::time::Duration::from_millis(BUSY_TIMEOUT_MS as u64))
        .map_err(|error| format!("cannot set busy_timeout: {error}"))
}

fn run_first_open_schema_chain_once(conn: &mut Connection) -> Result<(), FirstOpenFailure> {
    // One IMMEDIATE transaction for the whole chain. Each numbered migration
    // used to take and commit its own write transaction; on Windows every lock
    // acquisition and commit can be slow, so a peer that kept reacquiring the
    // write lock could outlast another opener's contention budget. Holding it
    // once keeps the critical section to one commit and every step idempotent
    // under the lock.
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| {
            FirstOpenFailure::from_sqlite("cannot begin first-open schema transaction", error)
        })?;
    migrate(&tx)?;
    // Every `ensure_*` step below is probe-then-ALTER on tables this transaction
    // already holds the write lock for, so it cannot lose a lock race here; any
    // error it reports is permanent and surfaces immediately.
    ensure_browser_archive_auxiliary_schema(&tx)?;
    ensure_browser_dispatch_auxiliary_schema(&tx)?;
    ensure_browser_source_turn_auxiliary_schema(&tx)?;
    ensure_work_journal_auxiliary_schema(&tx)?;
    ensure_mutation_leases_auxiliary_schema(&tx)?;
    ensure_agent_tasks_auxiliary_schema(&tx)?;
    // Durable residue from an account identity change is cleaned before this
    // process serves any canonical-URL lookup.
    retire_stale_browser_session_locators_in(&tx)?;
    tx.commit().map_err(|error| {
        FirstOpenFailure::from_sqlite("cannot commit first-open schema transaction", error)
    })?;
    Ok(())
}

/// Business stores proven by a bridge owner takeover in this process, keyed by
/// canonical state dir: `(dir identity, state.db identity)`. Once bound, every
/// by-path open in this process is decided by `bridge_governed_open`, so no
/// later writer (exec registry, compactor, or any future one) can create or
/// migrate a substituted business store.
#[cfg(target_os = "macos")]
type BridgeStoreBinding = ((u64, u64), (u64, u64));

#[cfg(target_os = "macos")]
fn bridge_bound_stores()
-> &'static std::sync::Mutex<std::collections::BTreeMap<PathBuf, BridgeStoreBinding>> {
    static BOUND: std::sync::OnceLock<
        std::sync::Mutex<std::collections::BTreeMap<PathBuf, BridgeStoreBinding>>,
    > = std::sync::OnceLock::new();
    BOUND.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeMap::new()))
}

/// Record the takeover-proven identities of `state_dir` for this process. A
/// second binding of the same dir object, under any spelling (firmlinks give
/// one dir several canonical paths), must carry the same identities.
#[cfg(target_os = "macos")]
pub(crate) fn bind_bridge_business_store(
    state_dir: &Path,
    dir_id: (u64, u64),
    store_id: (u64, u64),
) -> Result<(), String> {
    let canonical = std::fs::canonicalize(state_dir)
        .map_err(|error| format!("cannot canonicalize bound state dir: {error}"))?;
    if object_identity(&canonical) != Some(dir_id) {
        return Err("bound state dir is not the proven dir object".to_owned());
    }
    let mut bound = bridge_bound_stores()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let same_object = bound
        .iter()
        .filter(|(key, binding)| **key == canonical || binding.0 == dir_id)
        .map(|(_, binding)| *binding)
        .collect::<Vec<_>>();
    if same_object
        .iter()
        .any(|binding| *binding != (dir_id, store_id))
    {
        return Err("conflicting business store binding in this process".to_owned());
    }
    if same_object.is_empty() {
        bound.insert(canonical, (dir_id, store_id));
    }
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) fn unbind_bridge_business_store_for_test(state_dir: &Path) {
    let key = std::fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
    bridge_bound_stores()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&key);
}

/// `(dev, ino)` of `path` following symlinks, if it exists.
#[cfg(target_os = "macos")]
fn object_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

/// The directory `create_dir_all(dir)` would end in when `dir` does not resolve
/// yet: the canonical nearest existing ancestor with the remaining components
/// applied in order. Missing components cannot be symlinks, so `missing/..`
/// collapses exactly as the kernel will once `missing` is created. The caller
/// still decides by the identity of the resulting dir, never by its spelling.
#[cfg(target_os = "macos")]
fn dir_after_create(dir: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut existing = dir;
    let mut remainder = Vec::new();
    let base = loop {
        if let Ok(canonical) = std::fs::canonicalize(existing) {
            break canonical;
        }
        remainder.push(existing.components().next_back()?);
        existing = existing
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
    };
    let mut resolved = base;
    for component in remainder.into_iter().rev() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => resolved.push(name),
            _ => {}
        }
    }
    Some(resolved)
}

#[cfg(target_os = "macos")]
fn bridge_governed_open(path: &Path) -> Option<Result<StateStore, String>> {
    let bound = bridge_bound_stores()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    governed_open_with(&bound, path)
}

/// Decide a by-path open of `path` against takeover bindings. Only object
/// identity decides, never spelling, so case/Unicode variants, `..`, relative
/// paths, symlinks, firmlinks and hard links all resolve the same way:
/// - the target file is the proven store, or the target dir is the proven dir
///   and the name is `state.db` (ASCII case-insensitive): bound open, which
///   re-proves the dir at its canonical location and refuses if it moved;
/// - any other name inside the proven dir: refused;
/// - the proven dir is missing or replaced at its canonical location: every
///   by-path open in this process is refused, since a new dir or store
///   anywhere could be its substitute.
///
/// `None` means no binding governs the open. Never creates or migrates.
#[cfg(target_os = "macos")]
fn governed_open_with(
    bound: &std::collections::BTreeMap<PathBuf, BridgeStoreBinding>,
    path: &Path,
) -> Option<Result<StateStore, String>> {
    if bound.is_empty() {
        return None;
    }
    let refuse = |reason: &str| {
        Some(Err(format!(
            "bridge_owner_takeover_refused:store_identity_mismatch:{reason}"
        )))
    };
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let target_dir = object_identity(parent)
        .or_else(|| dir_after_create(parent).and_then(|dir| object_identity(&dir)));
    let target_file = object_identity(path);
    for (bound_dir, &(dir_id, store_id)) in bound {
        let is_business_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("state.db"));
        if target_file == Some(store_id) || (target_dir == Some(dir_id) && is_business_name) {
            return Some(open_bridge_bound(bound_dir, (dir_id, store_id)));
        }
        if target_dir == Some(dir_id) {
            return refuse("bound business state dir hosts only the business store");
        }
    }
    for (bound_dir, &(dir_id, _)) in bound {
        if object_identity(bound_dir) != Some(dir_id) {
            return refuse("bound business state dir is missing or replaced");
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn open_bridge_bound(dir: &Path, binding: BridgeStoreBinding) -> Result<StateStore, String> {
    StateStore::open_existing_bound(dir, binding.0, binding.1)
        .map_err(|error| format!("bridge_owner_takeover_refused:store_identity_mismatch:{error}"))
}

/// Query implementation shared by `StateStore::operation_ledgers_by_phase`
/// and the single-snapshot scoped-ack read. Taking a `&Connection` lets the
/// caller run this query inside a read transaction alongside other scoped
/// reads (#1023 round-4).
pub(crate) fn operation_ledgers_by_phase_conn(
    conn: &Connection,
    kind: &str,
    phase: &str,
) -> Result<Vec<OperationLedgerRecord>, String> {
    let mut statement = conn
        .prepare(
            "SELECT op_id, kind, idempotency_key, request_hash, phase, state,
                    result_json, created_at, updated_at, expires_at
             FROM operations
             WHERE kind = ?1
               AND phase = ?2
               AND (expires_at IS NULL OR expires_at > ?3)
             ORDER BY updated_at DESC, op_id DESC",
        )
        .map_err(|error| format!("cannot prepare operation ledger phase query: {error}"))?;
    let now_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX);
    let rows = statement
        .query_map(params![kind, phase, now_ms], |row| {
            Ok(OperationLedgerRecord {
                op_id: row.get(0)?,
                kind: row.get(1)?,
                idempotency_key: row.get(2)?,
                request_hash: row.get(3)?,
                phase: row.get(4)?,
                state: row.get(5)?,
                result_json: row.get(6)?,
                created_at: row.get(7)?,
                updated_at: row.get(8)?,
                expires_at: row.get(9)?,
            })
        })
        .map_err(|error| format!("cannot query operation ledger phase list: {error}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("cannot decode operation ledger phase list: {error}"))
}

impl StateStore {
    /// Open (creating and migrating as needed) a database at `path`.
    ///
    /// Parent directories are created and secured `0o700` on unix; the DB file
    /// itself is secured `0o600`. Passing `:memory:` opens a throwaway
    /// in-memory database (no WAL, no file, no permissions).
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        // One contention deadline for the whole open: the WAL switch and the
        // schema chain share it instead of each waiting out its own window.
        let deadline = first_open_deadline();
        if path.as_os_str() == ":memory:" {
            let mut conn = open_connection_until(None, deadline)?;
            run_first_open_schema_chain(&mut conn, deadline)?;
            return Ok(Self {
                path: None,
                conn,
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                _temp_snapshot: None,
                unregistered_source_turns: Vec::new(),
                request_ledger: crate::request_ledger::RequestLedger::default(),
                durable_boot_id: crate::durable_request_ledger::new_durable_boot_id(),
            });
        }

        #[cfg(target_os = "macos")]
        if let Some(governed) = bridge_governed_open(path) {
            return governed;
        }
        ensure_parent_dirs(path)?;
        prepare_db_file(path)?;
        let mut conn = open_connection_until(Some(path), deadline)?;
        #[cfg(unix)]
        set_mode(path, 0o600)?;
        run_first_open_schema_chain(&mut conn, deadline)?;
        Ok(Self {
            path: Some(path.to_path_buf()),
            conn,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            _temp_snapshot: None,
            unregistered_source_turns: Vec::new(),
            request_ledger: crate::request_ledger::RequestLedger::default(),
            durable_boot_id: crate::durable_request_ledger::new_durable_boot_id(),
        })
    }

    // --- 1.2/S2 request ledger (in-memory only; never persisted to state.db) ---

    /// Atomic dedupe + reserve under one lock: two concurrent submissions of
    /// the same key can never both execute.
    pub fn request_ledger_begin_or_replay(
        &mut self,
        client_request_id: &str,
        method: &str,
        identity: &crate::request_ledger::LedgerIdentity,
        preferred_request_id: Option<&str>,
        now_ms: i64,
    ) -> crate::request_ledger::LedgerBegin {
        self.request_ledger.begin_or_replay(
            client_request_id,
            method,
            identity,
            preferred_request_id,
            now_ms,
        )
    }
    /// Dedupe/status lookup for a `client_request_id` inside one caller
    /// scope; expired entries are dropped first so a resubmission past the
    /// TTL is a fresh request.
    #[allow(dead_code)] // #332
    pub fn request_ledger_lookup(
        &mut self,
        client_request_id: &str,
        caller_scope: &str,
        now_ms: i64,
    ) -> crate::request_ledger::LedgerReplay {
        self.request_ledger
            .lookup(client_request_id, caller_scope, now_ms)
    }

    /// Reserve a pending record for one `client_request_id`; returns the
    /// request id used (wire correlation id when one was supplied).
    #[allow(dead_code)] // #332
    pub fn request_ledger_begin(
        &mut self,
        client_request_id: &str,
        method: &str,
        identity: &crate::request_ledger::LedgerIdentity,
        preferred_request_id: Option<&str>,
        now_ms: i64,
    ) -> Result<String, serde_json::Value> {
        self.request_ledger.begin(
            client_request_id,
            method,
            identity,
            preferred_request_id,
            now_ms,
        )
    }

    /// Settle a pending record with the execution result.
    pub fn request_ledger_settle(
        &mut self,
        client_request_id: &str,
        result: &serde_json::Value,
        now_ms: i64,
    ) {
        self.request_ledger
            .settle(client_request_id, result, now_ms)
    }

    /// `herdr_mcp.request.status` projection by `client_request_id` or runtime
    /// `request_id`.
    pub fn request_ledger_status(
        &mut self,
        key: &str,
        caller_scope: &str,
        now_ms: i64,
    ) -> serde_json::Value {
        self.request_ledger.status(key, caller_scope, now_ms)
    }

    /// Open a database file named `name` inside a state directory, creating and
    /// securing the directory first. A `db_name` ending in `.db` or `.sqlite`
    /// keeps its suffix; otherwise `.db` is appended.
    pub fn open_in_dir(state_dir: impl AsRef<Path>, db_name: &str) -> Result<Self, String> {
        let dir = state_dir.as_ref();
        reject_symlink(dir, "state dir")?;
        let file_name = db_file_name(db_name)?;
        #[cfg(target_os = "macos")]
        if let Some(governed) = bridge_governed_open(&dir.join(&file_name)) {
            return governed;
        }
        std::fs::create_dir_all(dir)
            .map_err(|error| format!("cannot create state dir {}: {error}", dir.display()))?;
        #[cfg(unix)]
        secure_dir(dir)?;
        let path = dir.join(file_name);
        prepare_db_file(&path)?;
        let deadline = first_open_deadline();
        let mut conn = open_connection_until(Some(&path), deadline)?;
        #[cfg(unix)]
        set_mode(&path, 0o600)?;
        run_first_open_schema_chain(&mut conn, deadline)?;
        Ok(Self {
            path: Some(path),
            conn,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            _temp_snapshot: None,
            unregistered_source_turns: Vec::new(),
            request_ledger: crate::request_ledger::RequestLedger::default(),
            durable_boot_id: crate::durable_request_ledger::new_durable_boot_id(),
        })
    }

    /// Open an existing `state.db` bound to the exact `(dev, ino)` directory and
    /// file identities proven by bridge takeover admission. Refuses missing
    /// files, symlinks, mismatched identities, or non-current schemas without
    /// creating a file or running first-open migrations on a foreign object.
    #[cfg(target_os = "macos")]
    pub(crate) fn open_existing_bound(
        state_dir: &Path,
        expected_dir_id: (u64, u64),
        expected_store_id: (u64, u64),
    ) -> Result<Self, String> {
        use rusqlite::{OpenFlags, config::DbConfig};
        use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, open, statat};

        reject_symlink(state_dir, "state dir")?;
        let canonical = std::fs::canonicalize(state_dir).map_err(|error| {
            format!(
                "cannot canonicalize state dir {}: {error}",
                state_dir.display()
            )
        })?;
        if canonical != state_dir {
            return Err(format!(
                "state dir {} is not canonical",
                state_dir.display()
            ));
        }
        let dir_fd = open(
            state_dir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| format!("cannot pin state dir {}: {error}", state_dir.display()))?;
        let verify_dir_and_db = || -> Result<(), String> {
            let dir_stat =
                fstat(&dir_fd).map_err(|error| format!("cannot stat pinned state dir: {error}"))?;
            if FileType::from_raw_mode(dir_stat.st_mode) != FileType::Directory
                || (dir_stat.st_dev as u64, dir_stat.st_ino) != expected_dir_id
            {
                return Err("state directory identity mismatch".to_owned());
            }
            let db_stat = statat(&dir_fd, "state.db", AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|error| format!("cannot inspect bound state store: {error}"))?;
            if FileType::from_raw_mode(db_stat.st_mode) != FileType::RegularFile
                || (db_stat.st_dev as u64, db_stat.st_ino) != expected_store_id
            {
                return Err("state store object identity mismatch".to_owned());
            }
            Ok(())
        };
        verify_dir_and_db()?;

        let path = state_dir.join("state.db");
        let mut conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| format!("cannot open bound state store {}: {error}", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_millis(BUSY_TIMEOUT_MS as u64))
            .map_err(|error| format!("cannot set busy_timeout: {error}"))?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, true)
            .map_err(|error| format!("cannot enable foreign_keys: {error}"))?;
        verify_dir_and_db()?;

        let version = schema::i64_schema_version(&conn).map_err(|error| error.to_string())?;
        if version != SCHEMA_VERSION {
            return Err(format!(
                "bound state store schema version {version} does not match expected {SCHEMA_VERSION}"
            ));
        }

        let journal_mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .map_err(|error| format!("cannot read bound state store journal_mode: {error}"))?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            let deadline = std::time::Instant::now()
                + std::time::Duration::from_millis(BUSY_TIMEOUT_MS as u64);
            loop {
                match conn.pragma_update(None, "journal_mode", "WAL") {
                    Ok(()) => break,
                    Err(error) => {
                        let locked = matches!(
                            error,
                            rusqlite::Error::SqliteFailure(
                                rusqlite::ffi::Error {
                                    code: rusqlite::ErrorCode::DatabaseBusy,
                                    ..
                                },
                                _
                            )
                        );
                        if !locked || std::time::Instant::now() >= deadline {
                            return Err(format!("cannot enable WAL on bound store: {error}"));
                        }
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                }
            }
        }
        run_first_open_schema_chain(&mut conn, first_open_deadline())?;
        verify_dir_and_db()?;

        Ok(Self {
            path: Some(path),
            conn,
            _temp_snapshot: None,
            unregistered_source_turns: Vec::new(),
            request_ledger: crate::request_ledger::RequestLedger::default(),
            durable_boot_id: crate::durable_request_ledger::new_durable_boot_id(),
        })
    }

    /// Existing host-app ledger only: no directory creation, chmod, schema
    /// migrations, WAL-mode transition, sidecar creation, or application writes
    /// during preflight. Uses the strict read-only VFS when `-wal` + `-shm`
    /// exist, or a `PENDING_BYTE`-locked private snapshot when `-shm` is absent.
    #[cfg(target_os = "macos")]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn open_existing_for_service_preflight(dir: &Path) -> Result<Self, String> {
        reject_symlink(dir, "state dir")?;
        let abs_dir = if dir.is_absolute() {
            dir.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|error| format!("cannot resolve current directory: {error}"))?
                .join(dir)
        };
        let (conn, temp_snapshot) = ro_snapshot::open_existing_db_readonly_connection(
            &abs_dir,
            "state.db",
            MAX_SNAPSHOT_DB_BYTES,
            MAX_SNAPSHOT_WAL_BYTES,
            "service state database",
        )?;
        let canonical = std::fs::canonicalize(&abs_dir)
            .map_err(|e| format!("cannot resolve existing service ledger directory: {e}"))?;
        Ok(Self {
            path: Some(canonical.join("state.db")),
            conn,
            _temp_snapshot: temp_snapshot,
            unregistered_source_turns: Vec::new(),
            request_ledger: crate::request_ledger::RequestLedger::default(),
            durable_boot_id: crate::durable_request_ledger::new_durable_boot_id(),
        })
    }

    /// Run `body` inside a single transaction. On `Ok` the transaction commits;
    /// on `Err` it rolls back and the error is returned. Use for the future
    /// browser-binding cutover and operation-ledger updates that must be atomic.
    #[cfg_attr(not(test), allow(dead_code))] // state-store tests
    pub fn transaction<T>(
        &mut self,
        body: impl FnOnce(&mut Tx) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut tx = self
            .conn
            .transaction()
            .map_err(|error| format!("cannot begin transaction: {error}"))?;
        let mut wrapper = Tx { conn: &mut tx };
        match body(&mut wrapper) {
            Ok(value) => {
                tx.commit()
                    .map_err(|error| format!("cannot commit transaction: {error}"))?;
                Ok(value)
            }
            Err(error) => {
                let _ = tx.rollback();
                Err(error)
            }
        }
    }

    /// Execute a batch of SQL (used by tests and future migrations).
    #[cfg_attr(not(test), allow(dead_code))] // state-store tests
    pub fn execute_batch(&self, sql: &str) -> Result<(), String> {
        self.conn
            .execute_batch(sql)
            .map_err(|error| format!("state store batch failed: {error}"))
    }

    /// Execute a single SQL statement with no parameters.
    #[cfg_attr(not(test), allow(dead_code))] // state-store tests
    pub fn execute(&self, sql: &str) -> Result<usize, String> {
        self.conn
            .execute(sql, [])
            .map_err(|error| format!("state store execute failed: {error}"))
    }

    /// Query the first column of the first row as i64, if present.
    #[cfg_attr(not(test), allow(dead_code))] // state-store tests
    pub fn scalar_i64(&self, sql: &str) -> Result<Option<i64>, String> {
        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|error| format!("state store prepare failed: {error}"))?;
        let mut rows = stmt
            .query([])
            .map_err(|error| format!("state store query failed: {error}"))?;
        match rows
            .next()
            .map_err(|error| format!("state store step failed: {error}"))?
        {
            Some(row) => row
                .get(0)
                .map(Some)
                .map_err(|error| format!("state store get failed: {error}")),
            None => Ok(None),
        }
    }

    /// Query the first column of the first row as a text scalar, if present.
    pub fn scalar_text(&self, sql: &str) -> Result<Option<String>, String> {
        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|error| format!("state store prepare failed: {error}"))?;
        let mut rows = stmt
            .query([])
            .map_err(|error| format!("state store query failed: {error}"))?;
        match rows
            .next()
            .map_err(|error| format!("state store step failed: {error}"))?
        {
            Some(row) => row
                .get(0)
                .map(Some)
                .map_err(|error| format!("state store get failed: {error}")),
            None => Ok(None),
        }
    }

    /// List all table names in the schema.
    #[cfg_attr(not(test), allow(dead_code))] // state-store tests
    pub fn table_names(&self) -> Result<Vec<String>, String> {
        list_names(
            &self.conn,
            "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name",
        )
    }

    /// List all index names in the schema.
    #[cfg_attr(not(test), allow(dead_code))] // state-store tests
    pub fn index_names(&self) -> Result<Vec<String>, String> {
        list_names(
            &self.conn,
            "SELECT name FROM sqlite_master WHERE type='index' ORDER BY name",
        )
    }

    /// Current journal mode as reported by SQLite (`wal`, `memory`, ...).
    #[cfg_attr(not(test), allow(dead_code))] // state-store tests
    pub fn journal_mode(&self) -> Result<String, String> {
        self.scalar_text("PRAGMA journal_mode")
            .map(|value| value.unwrap_or_else(|| "unknown".to_owned()))
    }

    /// Current `foreign_keys` pragma value (1 when on).
    #[cfg_attr(not(test), allow(dead_code))] // state-store tests
    pub fn foreign_keys(&self) -> Result<i64, String> {
        self.scalar_i64("PRAGMA foreign_keys")
            .map(|value| value.unwrap_or(0))
    }

    /// Current `busy_timeout` pragma in milliseconds.
    #[cfg_attr(not(test), allow(dead_code))] // state-store tests
    pub fn busy_timeout(&self) -> Result<i64, String> {
        self.scalar_i64("PRAGMA busy_timeout")
            .map(|value| value.unwrap_or(0))
    }

    /// Stored schema version from the `meta` table.
    pub fn schema_version(&self) -> Result<i64, String> {
        let version = self.scalar_text(&format!(
            "SELECT value FROM meta WHERE key = '{META_SCHEMA_VERSION}'"
        ))?;
        let value =
            version.ok_or_else(|| "meta schema_version missing after migration".to_owned())?;
        value
            .parse::<i64>()
            .map_err(|_| format!("invalid meta schema_version {value:?}; refusing to continue"))
    }

    /// Path of the open database file, if any (None for in-memory).
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Atomically reserve `(kind, idempotency_key)` for one mutation request.
    ///
    /// Expired rows are removed first. `INSERT OR IGNORE` plus the scoped
    /// unique index makes concurrent processes converge on one authoritative
    /// row without a read-then-write race. `expires_at` is nullable: `None`
    /// records an ownership claim that time alone can never prune, which is
    /// required for requests whose outcome may still be uncertain.
    pub fn reserve_operation(
        &mut self,
        kind: &str,
        idempotency_key: &str,
        request_hash: &str,
        op_id: &str,
        now_ms: i64,
        expires_at: Option<i64>,
    ) -> Result<OperationReservation, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin operation reservation: {error}"))?;
        // Expired `browser_page.action` pending rows are never deleted: a
        // crashed mutation must resolve to a durable non-retryable unknown
        // tombstone (preserving its op_id) instead of lingering in-flight or
        // being silently re-reserved and re-actuated. Other operation kinds
        // keep the historical delete-on-expiry behavior.
        tx.execute(
            "UPDATE operations
             SET phase = 'settled', state = 'unknown', expires_at = NULL,
                 updated_at = ?1,
                 result_json = '{\"ok\":false,\"code\":\"browser_page_delivery_unknown\",\"delivery_state\":\"delivery_unknown\",\"retryable\":false,\"retry_safe\":false,\"reason\":\"pending_expired_after_crash\"}'
             WHERE kind = 'browser_page.action' AND state = 'pending'
               AND expires_at IS NOT NULL AND expires_at <= ?1
               AND NOT EXISTS (SELECT 1 FROM task_decision_gates
                               WHERE task_id = operations.op_id AND status = 'open')",
            params![now_ms],
        )
        .map_err(|error| {
            format!("cannot terminalize expired browser page operation: {error}")
        })?;
        tx.execute(
            "DELETE FROM operations WHERE expires_at IS NOT NULL AND expires_at <= ?1
             AND NOT (kind = 'browser_page.action'
                      AND state IN ('pending', 'unknown'))
             -- S4: agent task rows are archived, never deleted. Default inbox
             -- queries hide them past retention; `operation_ledgers_archived`
             -- keeps them queryable.
             AND kind <> 'herdr_prompt_task'
             AND NOT EXISTS (SELECT 1 FROM task_decision_gates
                             WHERE task_id = operations.op_id AND status = 'open')",
            params![now_ms],
        )
        .map_err(|error| format!("cannot prune expired operations: {error}"))?;
        // Archived prompt tasks keep their durable row, so their resolved gates
        // would otherwise accumulate forever. Open gates stay protected (they
        // are still the human boundary), resolved ones are cleared with the
        // receipt they belonged to.
        tx.execute(
            "DELETE FROM task_decision_gates
             WHERE status <> 'open'
               AND task_id IN (
                   SELECT op_id FROM operations
                   WHERE kind = 'herdr_prompt_task'
                     AND expires_at IS NOT NULL AND expires_at <= ?1
               )",
            params![now_ms],
        )
        .map_err(|error| format!("cannot prune resolved gates of archived tasks: {error}"))?;
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO operations (
                    op_id, kind, idempotency_key, request_hash, phase, state,
                    created_at, updated_at, expires_at
                 ) VALUES (?1, ?2, ?3, ?4, 'reserved', 'pending', ?5, ?5, ?6)",
                params![
                    op_id,
                    kind,
                    idempotency_key,
                    request_hash,
                    now_ms,
                    expires_at
                ],
            )
            .map_err(|error| format!("cannot reserve operation: {error}"))?;
        if inserted == 1 {
            // Count every unresolved BrowserPage reservation, including the
            // newly inserted pending row. The action handler constructs these
            // op_ids with the stable prefix, allowing the existing primary-key
            // index to avoid a full operations-table scan.
            if kind == "browser_page.action" {
                let unresolved_count: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM operations
                         WHERE op_id GLOB 'op:browser_page_action:*'
                           AND kind = 'browser_page.action'
                           AND state IN ('pending', 'unknown')",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|error| format!("cannot count unresolved operations: {error}"))?;
                if unresolved_count > BROWSER_PAGE_UNRESOLVED_CAP {
                    // Roll back the fresh reservation (tx drop would also do
                    // it, but be explicit): a rejected mutation must leave no
                    // pending residue and must not actuate.
                    return Ok(OperationReservation::CapacityExhausted);
                }
            }
            tx.commit()
                .map_err(|error| format!("cannot commit operation reservation: {error}"))?;
            return Ok(OperationReservation::Reserved);
        }

        let existing = tx
            .query_row(
                "SELECT op_id, request_hash, phase, state, result_json,
                        created_at, updated_at, expires_at
                 FROM operations
                 WHERE kind = ?1 AND idempotency_key = ?2",
                params![kind, idempotency_key],
                |row| {
                    Ok(OperationRecord {
                        op_id: row.get(0)?,
                        request_hash: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        phase: row.get(2)?,
                        state: row.get(3)?,
                        result_json: row.get(4)?,
                        created_at: row.get(5)?,
                        updated_at: row.get(6)?,
                        expires_at: row.get(7)?,
                    })
                },
            )
            .optional()
            .map_err(|error| format!("cannot read reserved operation: {error}"))?;
        tx.commit()
            .map_err(|error| format!("cannot commit operation lookup: {error}"))?;
        existing.map(OperationReservation::Existing).ok_or_else(|| {
            "operation reservation was ignored without an authoritative existing row".to_owned()
        })
    }

    // --- #332 D-2 durable `client_request_id` ledger ---
    //
    // Reuses the schema-16 `operations` table under the dedicated
    // `*.client_request.v1` kinds. Row lifecycle is governed by the kind's own
    // cleanup inside the reservation transaction: expired *read* rows are
    // deleted, overdue write summaries are compacted to `expired:true`
    // tombstones, and pending/unknown/write-complete rows are never pruned.

    /// Per-boot identity minted at `open`; distinguishes own-boot `pending`
    /// rows (still executing) from crashed-boot rows (delivery unknown).
    pub fn durable_boot_id(&self) -> &str {
        &self.durable_boot_id
    }

    /// Atomically reserve `(kind, key_digest)` for one `client_request_id`
    /// submission. One Immediate transaction performs the kind-scoped
    /// cleanup, the `INSERT OR IGNORE` claim, the capacity check, and — on a
    /// contested key — the authoritative-row read.
    ///
    /// `boot_id` is persisted on the reservation; `expires_at` is `Some` only
    /// for read-intent rows. On a unique-index miss the existing row is
    /// returned verbatim — callers compare `request_hash` to decide
    /// replay/conflict; this function never judges fingerprints.
    #[allow(clippy::too_many_arguments)]
    pub fn reserve_client_request(
        &mut self,
        kind: &str,
        key_digest: &str,
        request_hash: &str,
        op_id: &str,
        reservation_json: &str,
        boot_id: &str,
        now_ms: i64,
        expires_at: Option<i64>,
    ) -> Result<ClientRequestReservation, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin client request reservation: {error}"))?;
        // (1) Drop expired client-request rows. Only rows with a non-NULL
        // `expires_at` can match; pending/unknown/write-complete/tombstone
        // rows all carry NULL by contract, so this can only ever delete
        // expired read-intent reservations and completions. Every durable
        // client-request kind is covered — a first-class write tool's
        // records must not escape retention, compaction or capacity.
        // The kinds are compile-time constants, so they are inlined as SQL
        // literals rather than positional parameters.
        let kind_list = crate::durable_request_ledger::CLIENT_REQUEST_KINDS
            .iter()
            .map(|kind| format!("'{kind}'"))
            .collect::<Vec<_>>()
            .join(", ");
        tx.execute(
            &format!(
                "DELETE FROM operations
                 WHERE kind IN ({kind_list})
                   AND expires_at IS NOT NULL AND expires_at <= ?1",
            ),
            params![now_ms],
        )
        .map_err(|error| format!("cannot prune expired client requests: {error}"))?;
        // (2) Compress write-intent `complete` rows whose logical summary
        // deadline passed into hash-only tombstones. `expires_at` stays NULL:
        // a tombstoned key must remain permanently claimed. Rebuilds
        // `result_json` because SQL has no delete-json-key primitive.
        tx.execute(
            &format!(
                "UPDATE operations
                 SET result_json = json_object(
                         'schema', 1,
                         'intent', json_extract(result_json, '$.intent'),
                         'outcome', 'expired',
                         'expired', json('true'),
                         'safe_retry_mode', 'none',
                         'request_id', json_extract(result_json, '$.request_id'),
                         'key_digest', ?2,
                         'request_hash', request_hash),
                     updated_at = ?1
                 WHERE kind IN ({kind_list})
                   AND state = 'complete'
                   AND COALESCE(json_extract(result_json, '$.expired'), 0) = 0
                   AND json_extract(result_json, '$.summary_expires_at_ms') IS NOT NULL
                   AND json_extract(result_json, '$.summary_expires_at_ms') <= ?1",
            ),
            params![now_ms, key_digest],
        )
        .map_err(|error| format!("cannot compact expired client request summaries: {error}"))?;
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO operations (
                    op_id, kind, idempotency_key, request_hash, phase, state,
                    boot_id, created_at, updated_at, expires_at, result_json
                 ) VALUES (?1, ?2, ?3, ?4, 'reserved', 'pending', ?5, ?6, ?6, ?7, ?8)",
                params![
                    op_id,
                    kind,
                    key_digest,
                    request_hash,
                    boot_id,
                    now_ms,
                    expires_at,
                    reservation_json
                ],
            )
            .map_err(|error| format!("cannot reserve client request: {error}"))?;
        if inserted == 1 {
            // Capacity: expired read completions were deleted above, so every
            // remaining row is non-evictable (pending, unknown, write
            // complete/tombstone, or a still-live read row). Refuse the new
            // key rather than dropping a record — mirroring the in-memory
            // ledger's capacity refusal.
            let rows: i64 = tx
                .query_row(
                    &format!(
                        "SELECT COUNT(*) FROM operations
                         WHERE kind IN ({kind_list})",
                    ),
                    [],
                    |row| row.get(0),
                )
                .map_err(|error| format!("cannot count client requests: {error}"))?;
            if rows > crate::durable_request_ledger::CLIENT_REQUEST_LEDGER_MAX_ROWS {
                return Ok(ClientRequestReservation::CapacityExhausted);
            }
            tx.commit()
                .map_err(|error| format!("cannot commit client request reservation: {error}"))?;
            return Ok(ClientRequestReservation::Reserved);
        }
        let existing = Self::client_request_record_in_tx(&tx, kind, key_digest)
            .map_err(|error| format!("cannot read reserved client request: {error}"))?;
        tx.commit()
            .map_err(|error| format!("cannot commit client request lookup: {error}"))?;
        existing
            .map(ClientRequestReservation::Existing)
            .ok_or_else(|| {
                "client request reservation was ignored without an authoritative existing row"
                    .to_owned()
            })
    }

    fn client_request_record_in_tx(
        tx: &Transaction<'_>,
        kind: &str,
        key_digest: &str,
    ) -> Result<Option<ClientRequestRecord>, rusqlite::Error> {
        tx.query_row(
            "SELECT op_id, request_hash, phase, state, result_json, boot_id,
                    created_at, updated_at, expires_at
             FROM operations
             WHERE kind = ?1 AND idempotency_key = ?2",
            params![kind, key_digest],
            |row| {
                Ok(ClientRequestRecord {
                    op_id: row.get(0)?,
                    request_hash: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    phase: row.get(2)?,
                    state: row.get(3)?,
                    result_json: row.get(4)?,
                    boot_id: row.get(5)?,
                    created_at: row.get(6)?,
                    updated_at: row.get(7)?,
                    expires_at: row.get(8)?,
                })
            },
        )
        .optional()
    }

    /// Convert a `pending` client-request row written by a different boot into
    /// a durable `unknown` tombstone and return the updated record. Returns
    /// `Ok(None)` when the row already left `pending` (raced settle); callers
    /// must re-read through `reserve_client_request`.
    pub fn settle_pending_client_request_unknown(
        &mut self,
        kind: &str,
        key_digest: &str,
        now_ms: i64,
    ) -> Result<Option<ClientRequestRecord>, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin unknown conversion: {error}"))?;
        let changed = tx
            .execute(
                "UPDATE operations
                 SET phase = 'settled', state = 'unknown', expires_at = NULL,
                     updated_at = ?1,
                     result_json = json_object(
                         'schema', 1,
                         'intent', json_extract(result_json, '$.intent'),
                         'outcome', 'unknown',
                         'safe_retry_mode', 'inspect_before_retry',
                         'delivery_state', 'delivery_unknown',
                         'request_id', json_extract(result_json, '$.request_id'))
                 WHERE kind = ?2 AND idempotency_key = ?3 AND state = 'pending'",
                params![now_ms, kind, key_digest],
            )
            .map_err(|error| format!("cannot mark client request unknown: {error}"))?;
        if changed != 1 {
            tx.commit()
                .map_err(|error| format!("cannot commit empty unknown conversion: {error}"))?;
            return Ok(None);
        }
        let record = Self::client_request_record_in_tx(&tx, kind, key_digest)
            .map_err(|error| format!("cannot read converted client request: {error}"))?;
        tx.commit()
            .map_err(|error| format!("cannot commit unknown conversion: {error}"))?;
        Ok(record)
    }

    /// Mark a reserved client-request row `complete` with its bounded replay
    /// payload. Mirrors `complete_operation`; `expires_at` stays `None` for
    /// write intents forever.
    pub fn complete_client_request(
        &mut self,
        kind: &str,
        key_digest: &str,
        request_hash: &str,
        result_json: &str,
        now_ms: i64,
        expires_at: Option<i64>,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin client request completion: {error}"))?;
        let changed = tx
            .execute(
                "UPDATE operations
                 SET phase = 'settled', state = 'complete', result_json = ?1,
                     updated_at = ?2, expires_at = ?3
                 WHERE kind = ?4 AND idempotency_key = ?5 AND request_hash = ?6
                   AND state = 'pending'",
                params![
                    result_json,
                    now_ms,
                    expires_at,
                    kind,
                    key_digest,
                    request_hash
                ],
            )
            .map_err(|error| format!("cannot complete client request: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "client request completion expected one pending row, updated {changed}"
            ));
        }
        tx.commit()
            .map_err(|error| format!("cannot commit client request completion: {error}"))
    }

    /// Settle a reserved client-request row to durable `unknown`. The row
    /// keeps its op_id, never expires, and can only be cleared by explicit
    /// reconciliation — never re-reserved automatically.
    pub fn complete_client_request_unknown(
        &mut self,
        kind: &str,
        key_digest: &str,
        request_hash: &str,
        result_json: &str,
        now_ms: i64,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin unknown client request completion: {error}"))?;
        let changed = tx
            .execute(
                "UPDATE operations
                 SET phase = 'settled', state = 'unknown', expires_at = NULL,
                     updated_at = ?2, result_json = ?1
                 WHERE kind = ?3 AND idempotency_key = ?4 AND request_hash = ?5
                   AND state = 'pending'",
                params![result_json, now_ms, kind, key_digest, request_hash],
            )
            .map_err(|error| format!("cannot record unknown client request: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "unknown client request completion expected one pending row, updated {changed}"
            ));
        }
        tx.commit()
            .map_err(|error| format!("cannot commit unknown client request: {error}"))
    }

    /// Atomically release a still-pending reservation — the caller proved the
    /// first attempt never delivered (pre-delivery rejection). The key may be
    /// re-reserved after the caller's own checks pass again.
    pub fn release_client_request_reservation(
        &mut self,
        kind: &str,
        key_digest: &str,
        request_hash: &str,
        op_id: &str,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin client request release: {error}"))?;
        let changed = tx
            .execute(
                "DELETE FROM operations
                 WHERE kind = ?1 AND idempotency_key = ?2 AND request_hash = ?3
                   AND op_id = ?4 AND state = 'pending'",
                params![kind, key_digest, request_hash, op_id],
            )
            .map_err(|error| format!("cannot release client request: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "client request release expected one matching pending row, deleted {changed}"
            ));
        }
        tx.commit()
            .map_err(|error| format!("cannot commit client request release: {error}"))
    }

    /// Read one durable client-request row by `(kind, key_digest)`.
    pub fn client_request_record(
        &self,
        kind: &str,
        key_digest: &str,
    ) -> Result<Option<ClientRequestRecord>, String> {
        self.conn
            .query_row(
                "SELECT op_id, request_hash, phase, state, result_json, boot_id,
                        created_at, updated_at, expires_at
                 FROM operations
                 WHERE kind = ?1 AND idempotency_key = ?2",
                params![kind, key_digest],
                |row| {
                    Ok(ClientRequestRecord {
                        op_id: row.get(0)?,
                        request_hash: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        phase: row.get(2)?,
                        state: row.get(3)?,
                        result_json: row.get(4)?,
                        boot_id: row.get(5)?,
                        created_at: row.get(6)?,
                        updated_at: row.get(7)?,
                        expires_at: row.get(8)?,
                    })
                },
            )
            .optional()
            .map_err(|error| format!("cannot read client request record: {error}"))
    }

    /// Read a client-request row by the first call's recorded `request_id`
    /// (the `request_hash` tail). Scans at most the bounded client-request
    /// namespace; status queries are infrequent.
    pub fn client_request_records_for_request_id(
        &self,
        request_id: &str,
    ) -> Result<Vec<ClientRequestRecord>, String> {
        // Scan every client-request kind — not just the herdr_call/herdr_exec
        // pair — so a first-class write tool's first `request_id` resolves too.
        let kinds = crate::durable_request_ledger::CLIENT_REQUEST_KINDS;
        let placeholders = kinds.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let sql = format!(
            "SELECT op_id, request_hash, phase, state, result_json, boot_id,
                    created_at, updated_at, expires_at
             FROM operations
             WHERE kind IN ({placeholders})"
        );
        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|error| format!("cannot prepare client request id lookup: {error}"))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(kinds.iter()), |row| {
                Ok(ClientRequestRecord {
                    op_id: row.get(0)?,
                    request_hash: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    phase: row.get(2)?,
                    state: row.get(3)?,
                    result_json: row.get(4)?,
                    boot_id: row.get(5)?,
                    created_at: row.get(6)?,
                    updated_at: row.get(7)?,
                    expires_at: row.get(8)?,
                })
            })
            .map_err(|error| format!("cannot query client request id: {error}"))?;
        // Collect *every* candidate carrying this request_id first: callers
        // filter by scope and tool afterwards, and a record belonging to
        // another scope must not shadow this caller's matching row nor
        // mask a genuine ambiguity.
        let mut records = Vec::new();
        for record in rows {
            let record =
                record.map_err(|error| format!("cannot decode client request record: {error}"))?;
            if crate::durable_request_ledger::request_id_from_hash(&record.request_hash)
                == Some(request_id)
            {
                records.push(record);
            }
        }
        Ok(records)
    }

    /// Mark one reserved operation complete and persist the bounded replay
    /// payload. A missing/mismatched row is an integrity error, not an upsert.
    /// `expires_at` may stay `None` when the recorded outcome is not terminal.
    pub fn complete_operation(
        &mut self,
        kind: &str,
        idempotency_key: &str,
        request_hash: &str,
        result_json: &str,
        now_ms: i64,
        expires_at: Option<i64>,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin operation completion: {error}"))?;
        let changed = tx
            .execute(
                "UPDATE operations
                 SET phase = 'settled', state = 'complete', result_json = ?1,
                     updated_at = ?2, expires_at = ?3
                 WHERE kind = ?4 AND idempotency_key = ?5 AND request_hash = ?6",
                params![
                    result_json,
                    now_ms,
                    expires_at,
                    kind,
                    idempotency_key,
                    request_hash
                ],
            )
            .map_err(|error| format!("cannot complete operation: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "operation completion expected one matching row, updated {changed}"
            ));
        }
        tx.commit()
            .map_err(|error| format!("cannot commit operation completion: {error}"))
    }

    /// Mark one reserved operation complete with a durable unknown outcome.
    /// The row keeps the original op_id, never carries an expiry, and can only
    /// be cleared by explicit operator reconciliation.
    /// Unknown is terminal: the same (kind, idempotency_key) can never be
    /// re-reserved, so the mutation can never automatically re-actuate.
    pub fn complete_operation_unknown(
        &mut self,
        kind: &str,
        idempotency_key: &str,
        request_hash: &str,
        result_json: &str,
        now_ms: i64,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin unknown completion: {error}"))?;
        let changed = tx
            .execute(
                "UPDATE operations
                 SET phase = 'settled', state = 'unknown', expires_at = NULL,
                     updated_at = ?2, result_json = ?1
                 WHERE kind = ?3 AND idempotency_key = ?4 AND request_hash = ?5",
                params![result_json, now_ms, kind, idempotency_key, request_hash],
            )
            .map_err(|error| format!("cannot record unknown completion: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "unknown completion expected one matching row, updated {changed}"
            ));
        }
        tx.commit()
            .map_err(|error| format!("cannot commit unknown completion: {error}"))
    }

    /// Read-only inspection of `browser_page.action` unknown reservations and
    /// capacity usage against [`BROWSER_PAGE_UNRESOLVED_CAP`]. Never mutates or
    /// prunes rows.
    pub fn list_browser_page_unknown_operations(
        &self,
        now_ms: i64,
        limit: usize,
    ) -> Result<BrowserPageUnknownSummary, String> {
        let bounded_limit = limit.clamp(1, BROWSER_PAGE_UNRESOLVED_CAP as usize);
        let (
            unresolved_count,
            pending_count,
            expired_pending_count,
            unknown_count,
            reconciled_count,
        ): (i64, i64, i64, i64, i64) = self
            .conn
            .query_row(
                "SELECT
                    COALESCE(SUM(CASE WHEN state IN ('pending', 'unknown') THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN state = 'pending' AND (expires_at IS NULL OR expires_at > ?1) THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN state = 'pending' AND expires_at IS NOT NULL AND expires_at <= ?1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN state = 'unknown' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN state = 'complete' AND phase = 'reconciled' THEN 1 ELSE 0 END), 0)
                 FROM operations
                 WHERE op_id GLOB 'op:browser_page_action:*'
                   AND kind = 'browser_page.action'",
                params![now_ms],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .map_err(|error| format!("cannot query browser_page.action unknown counts: {error}"))?;

        let mut stmt = self
            .conn
            .prepare(
                "SELECT op_id, idempotency_key, state, phase, created_at, updated_at, expires_at, result_json
                 FROM operations
                 WHERE op_id GLOB 'op:browser_page_action:*'
                   AND kind = 'browser_page.action'
                   AND state = 'unknown'
                 ORDER BY created_at ASC, op_id ASC
                 LIMIT ?1",
            )
            .map_err(|error| format!("cannot prepare browser_page.action unknown list: {error}"))?;
        let items = stmt
            .query_map(
                params![i64::try_from(bounded_limit).unwrap_or(100)],
                |row| {
                    Ok(BrowserPageUnknownItem {
                        op_id: row.get(0)?,
                        idempotency_key: row.get(1)?,
                        state: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                        phase: row.get(3)?,
                        created_at: row.get(4)?,
                        updated_at: row.get(5)?,
                        expires_at: row.get(6)?,
                        result_json: row.get(7)?,
                    })
                },
            )
            .map_err(|error| format!("cannot query browser_page.action unknown list: {error}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot read browser_page.action unknown row: {error}"))?;

        Ok(BrowserPageUnknownSummary {
            unresolved_cap: BROWSER_PAGE_UNRESOLVED_CAP,
            unresolved_count,
            pending_count,
            expired_pending_count,
            unknown_count,
            reconciled_count,
            items,
        })
    }

    /// Manually reconcile and archive a single `kind = 'browser_page.action'`
    /// operation that is currently in `state = 'unknown'`.
    ///
    /// - Never re-executes the page action and never deletes the idempotency
    ///   reservation: the row transitions to `state = 'complete'`,
    ///   `phase = 'reconciled'`, `expires_at = NULL`, so it no longer counts
    ///   against [`BROWSER_PAGE_UNRESOLVED_CAP`] while remaining permanently
    ///   non-retryable across current and rollback binaries (`rc.15` / `1.1.0`
    ///   / `1.1.1`).
    /// - Appends an immutable `browser_page.action.reconcile_audit` record in
    ///   the same `Immediate` transaction.
    /// - Idempotent when repeated with the same verdict; rejects a conflicting
    ///   verdict or any row that is `pending`, ordinary `complete`, or another
    ///   `kind`.
    pub fn reconcile_browser_page_unknown_operation(
        &mut self,
        input: BrowserPageReconcileInput<'_>,
    ) -> Result<BrowserPageReconcileOutcome, String> {
        let op_id = input.op_id.trim();
        let Some(suffix) = op_id.strip_prefix("op:browser_page_action:") else {
            return Err(
                "browser_page_reconcile_invalid_op_id: op_id must start with 'op:browser_page_action:'"
                    .to_owned(),
            );
        };
        if suffix.is_empty() || op_id.len() > 128 || op_id.chars().any(char::is_control) {
            return Err(
                "browser_page_reconcile_invalid_op_id: op_id must be non-empty and at most 128 non-control bytes"
                    .to_owned(),
            );
        }
        let operator = input.operator.trim();
        if operator.is_empty() || operator.len() > 128 || operator.chars().any(char::is_control) {
            return Err(
                "browser_page_reconcile_invalid_operator: operator must be 1..=128 non-control bytes"
                    .to_owned(),
            );
        }
        let evidence = input.evidence.trim();
        if evidence.is_empty() || evidence.len() > 2048 || evidence.chars().any(char::is_control) {
            return Err(
                "browser_page_reconcile_invalid_evidence: evidence must be 1..=2048 non-control bytes"
                    .to_owned(),
            );
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                format!("cannot begin browser_page unknown reconciliation: {error}")
            })?;

        let unresolved_before: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM operations
                 WHERE op_id GLOB 'op:browser_page_action:*'
                   AND kind = 'browser_page.action'
                   AND state IN ('pending', 'unknown')",
                [],
                |row| row.get(0),
            )
            .map_err(|error| format!("cannot count unresolved browser_page operations: {error}"))?;

        type ExistingRow = (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let row: Option<ExistingRow> = tx
            .query_row(
                "SELECT kind, idempotency_key, phase, state, result_json
                 FROM operations
                 WHERE op_id = ?1",
                params![op_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| format!("cannot inspect operation {op_id}: {error}"))?;

        let Some((kind, idempotency_key, phase, state, result_json)) = row else {
            return Err(format!(
                "browser_page_unknown_not_found: operation '{op_id}' does not exist"
            ));
        };
        if kind != "browser_page.action" {
            return Err(format!(
                "browser_page_reconcile_unsupported_kind: operation '{op_id}' has kind '{kind}' (expected 'browser_page.action')"
            ));
        }

        let audit_op_id = format!("op:browser_page_reconcile_audit:{suffix}");

        match state.as_deref() {
            Some("unknown") => {}
            Some("complete") if phase.as_deref() == Some("reconciled") => {
                let stored_value = result_json
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                    .unwrap_or(serde_json::Value::Null);
                let reconciliation = stored_value
                    .get("reconciliation")
                    .and_then(serde_json::Value::as_object);
                let stored_verdict = reconciliation
                    .and_then(|obj| obj.get("verdict"))
                    .and_then(serde_json::Value::as_str)
                    .and_then(|v| BrowserPageReconcileVerdict::parse(v).ok());
                let Some(stored_verdict) = stored_verdict else {
                    return Err(format!(
                        "browser_page_reconcile_corrupt_record: operation '{op_id}' is marked reconciled without a valid verdict"
                    ));
                };
                if stored_verdict != input.verdict {
                    return Err(format!(
                        "browser_page_reconcile_verdict_conflict: operation '{op_id}' was already reconciled as '{}', cannot re-reconcile as '{}'",
                        stored_verdict.as_str(),
                        input.verdict.as_str()
                    ));
                }
                let stored_operator = reconciliation
                    .and_then(|obj| obj.get("operator"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(operator)
                    .to_owned();
                let stored_evidence = reconciliation
                    .and_then(|obj| obj.get("evidence"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(evidence)
                    .to_owned();
                let stored_at_ms = reconciliation
                    .and_then(|obj| obj.get("reconciled_at_ms"))
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(input.now_ms);
                let stored_audit_id = reconciliation
                    .and_then(|obj| obj.get("audit_op_id"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(&audit_op_id)
                    .to_owned();
                tx.commit().map_err(|error| {
                    format!("cannot finish idempotent reconciliation lookup: {error}")
                })?;
                return Ok(BrowserPageReconcileOutcome {
                    op_id: op_id.to_owned(),
                    idempotency_key,
                    verdict: stored_verdict,
                    operator: stored_operator,
                    evidence: stored_evidence,
                    reconciled_at_ms: stored_at_ms,
                    audit_op_id: stored_audit_id,
                    idempotent_replay: true,
                    unresolved_cap: BROWSER_PAGE_UNRESOLVED_CAP,
                    unresolved_before,
                    unresolved_after: unresolved_before,
                });
            }
            Some("pending") => {
                return Err(format!(
                    "browser_page_reconcile_invalid_state: operation '{op_id}' is still 'pending'; only 'unknown' operations can be manually reconciled"
                ));
            }
            Some(other) => {
                return Err(format!(
                    "browser_page_reconcile_invalid_state: operation '{op_id}' has state '{other}' (expected 'unknown')"
                ));
            }
            None => {
                return Err(format!(
                    "browser_page_reconcile_invalid_state: operation '{op_id}' has no state"
                ));
            }
        }

        let prior_unknown_result = result_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .unwrap_or(serde_json::Value::Null);
        let reconciled_result = serde_json::json!({
            "ok": false,
            "code": "browser_page_delivery_unknown",
            "reason": "browser_page.action delivery was manually reconciled by local operator; automatic retry remains forbidden",
            "op_id": op_id,
            "delivery_state": "delivery_unknown",
            "retryable": false,
            "retry_safe": false,
            "reconciled": true,
            "reconciliation": {
                "verdict": input.verdict.as_str(),
                "operator": operator,
                "evidence": evidence,
                "reconciled_at_ms": input.now_ms,
                "audit_op_id": audit_op_id,
            },
            "prior_unknown_result": prior_unknown_result,
        });
        let reconciled_result_json = serde_json::to_string(&reconciled_result)
            .map_err(|error| format!("cannot serialize reconciled result: {error}"))?;

        let changed = tx
            .execute(
                "UPDATE operations
                 SET phase = 'reconciled',
                     state = 'complete',
                     expires_at = NULL,
                     updated_at = ?1,
                     result_json = ?2
                 WHERE op_id = ?3
                   AND kind = 'browser_page.action'
                   AND state = 'unknown'",
                params![input.now_ms, reconciled_result_json, op_id],
            )
            .map_err(|error| format!("cannot update unknown operation {op_id}: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "browser_page_reconcile_failed: expected 1 updated row for '{op_id}', updated {changed}"
            ));
        }

        let unresolved_after: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM operations
                 WHERE op_id GLOB 'op:browser_page_action:*'
                   AND kind = 'browser_page.action'
                   AND state IN ('pending', 'unknown')",
                [],
                |row| row.get(0),
            )
            .map_err(|error| {
                format!("cannot recount unresolved browser_page operations: {error}")
            })?;

        let audit_payload = serde_json::json!({
            "event": "browser_page_unknown_reconciled",
            "target_op_id": op_id,
            "idempotency_key": idempotency_key,
            "verdict": input.verdict.as_str(),
            "operator": operator,
            "evidence": evidence,
            "reconciled_at_ms": input.now_ms,
            "unresolved_cap": BROWSER_PAGE_UNRESOLVED_CAP,
            "unresolved_before": unresolved_before,
            "unresolved_after": unresolved_after,
        });
        let audit_json = serde_json::to_string(&audit_payload)
            .map_err(|error| format!("cannot serialize reconciliation audit record: {error}"))?;
        let audit_hash = sha256_text(&audit_json);
        tx.execute(
            "INSERT INTO operations (
                op_id, kind, idempotency_key, request_hash, phase, state,
                created_at, updated_at, expires_at, result_json
             ) VALUES (?1, 'browser_page.action.reconcile_audit', ?2, ?3, 'recorded', 'complete', ?4, ?4, NULL, ?5)",
            params![audit_op_id, op_id, audit_hash, input.now_ms, audit_json],
        )
        .map_err(|error| format!("cannot write reconciliation audit record: {error}"))?;

        tx.commit().map_err(|error| {
            format!("cannot commit browser_page unknown reconciliation: {error}")
        })?;

        Ok(BrowserPageReconcileOutcome {
            op_id: op_id.to_owned(),
            idempotency_key,
            verdict: input.verdict,
            operator: operator.to_owned(),
            evidence: evidence.to_owned(),
            reconciled_at_ms: input.now_ms,
            audit_op_id,
            idempotent_replay: false,
            unresolved_cap: BROWSER_PAGE_UNRESOLVED_CAP,
            unresolved_before,
            unresolved_after,
        })
    }

    pub fn release_operation_reservation(
        &mut self,
        kind: &str,
        idempotency_key: &str,
        request_hash: &str,
        op_id: &str,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin operation reservation release: {error}"))?;
        let changed = tx
            .execute(
                "DELETE FROM operations
                 WHERE kind = ?1 AND idempotency_key = ?2 AND request_hash = ?3
                   AND op_id = ?4 AND state = 'pending'",
                params![kind, idempotency_key, request_hash, op_id],
            )
            .map_err(|error| format!("cannot release operation reservation: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "operation reservation release expected one matching pending row, deleted {changed}"
            ));
        }
        tx.commit()
            .map_err(|error| format!("cannot commit operation reservation release: {error}"))
    }

    pub fn put_operation_ledger(&mut self, input: OperationLedgerInput<'_>) -> Result<(), String> {
        validate_operation_ledger_input(&input)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin operation ledger update: {error}"))?;
        upsert_operation_ledger(&tx, &input)
            .map_err(|error| format!("cannot write operation ledger: {error}"))?;
        tx.commit()
            .map_err(|error| format!("cannot commit operation ledger update: {error}"))
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn transition_operation_ledger_phase(
        &mut self,
        op_id: &str,
        kind: &str,
        from_phase: &str,
        to_phase: &str,
        to_state: &str,
        now_ms: i64,
    ) -> Result<bool, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin operation ledger phase transition: {error}"))?;
        let changed = tx
            .execute(
                "UPDATE operations
                 SET phase = ?4, state = ?5, updated_at = ?6
                 WHERE op_id = ?1 AND kind = ?2 AND phase = ?3",
                params![op_id, kind, from_phase, to_phase, to_state, now_ms],
            )
            .map_err(|error| format!("cannot transition operation ledger phase: {error}"))?;
        tx.commit()
            .map_err(|error| format!("cannot commit operation ledger phase transition: {error}"))?;
        Ok(changed == 1)
    }

    /// Write several ledger rows in **one** `IMMEDIATE` transaction.
    ///
    /// #332 B-1: a new steering record and the supersede updates of the records
    /// it replaces must land together. Writing them one row per transaction
    /// leaves a crash window in which the new row exists while the older
    /// `submitted|queued|delivered` row is still adoptable after a restart.
    pub fn put_operation_ledgers_atomic(
        &mut self,
        inputs: &[OperationLedgerInput<'_>],
    ) -> Result<(), String> {
        if inputs.is_empty() {
            return Ok(());
        }
        for input in inputs {
            validate_operation_ledger_input(input)?;
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin operation ledger batch: {error}"))?;
        #[cfg(test)]
        for (index, input) in inputs.iter().enumerate() {
            if test_hooks::ledger_batch_failure_after() == Some(index) {
                // Return before commit so the caller observes an all-or-nothing
                // batch, exactly like a crash between the two rows.
                return Err("injected operation ledger batch failure".to_owned());
            }
            upsert_operation_ledger(&tx, input)
                .map_err(|error| format!("cannot write operation ledger: {error}"))?;
        }
        #[cfg(not(test))]
        for input in inputs {
            upsert_operation_ledger(&tx, input)
                .map_err(|error| format!("cannot write operation ledger: {error}"))?;
        }
        tx.commit()
            .map_err(|error| format!("cannot commit operation ledger batch: {error}"))
    }

    pub fn operation_ledger(&self, op_id: &str) -> Result<Option<OperationLedgerRecord>, String> {
        self.conn
            .query_row(
                "SELECT op_id, kind, idempotency_key, request_hash, phase, state,
                        result_json, created_at, updated_at, expires_at
                 FROM operations WHERE op_id = ?1",
                params![op_id],
                |row| {
                    Ok(OperationLedgerRecord {
                        op_id: row.get(0)?,
                        kind: row.get(1)?,
                        idempotency_key: row.get(2)?,
                        request_hash: row.get(3)?,
                        phase: row.get(4)?,
                        state: row.get(5)?,
                        result_json: row.get(6)?,
                        created_at: row.get(7)?,
                        updated_at: row.get(8)?,
                        expires_at: row.get(9)?,
                    })
                },
            )
            .optional()
            .map_err(|error| format!("cannot read operation ledger: {error}"))
    }

    pub fn task_operation_ids_by_key_digest(
        &self,
        kind: &str,
        digest: &str,
        now_ms: i64,
    ) -> Result<Vec<String>, String> {
        // Search all live task records. Two matches already make ownership
        // ambiguous, regardless of which targets or sessions they contain.
        let mut statement = self
            .conn
            .prepare(
                "SELECT op_id FROM operations
             WHERE kind = ?1
               AND idempotency_key = ?2
               AND (expires_at IS NULL OR expires_at > ?3)
             LIMIT 2",
            )
            .map_err(|error| format!("cannot prepare task lookup: {error}"))?;
        statement
            .query_map(params![kind, digest, now_ms], |row| row.get::<_, String>(0))
            .map_err(|error| format!("cannot query task lookup: {error}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot read task lookup: {error}"))
    }

    /// Count every live role task, without the bounded inbox/list window.
    /// Session scope takes precedence; unstamped parents and caller-less work
    /// never count tasks belonging to a browser session. Open gates stay live.
    pub fn active_role_task_count(
        &self,
        requested_target: &str,
        parent_session_ref: Option<&str>,
        parent_target: Option<&str>,
        now_ms: u64,
    ) -> Result<u64, String> {
        self.conn
            .query_row(
                "SELECT count(*) FROM operations AS task
             WHERE kind = 'herdr_prompt_task'
               AND (expires_at IS NULL OR expires_at > ?4)
               AND json_extract(result_json, '$.requested_target') = ?1
               AND json_extract(result_json, '$.parent_session_ref') IS ?2
               AND (?2 IS NOT NULL OR json_extract(result_json, '$.parent_target') IS ?3)
               AND (json_extract(result_json, '$.lifecycle') NOT IN
                    ('completed', 'blocked', 'failed', 'delivery_uncertain')
                    OR EXISTS (SELECT 1 FROM task_decision_gates AS gate
                               WHERE gate.task_id = task.op_id AND gate.status = 'open'))",
                params![
                    requested_target,
                    parent_session_ref,
                    parent_target,
                    i64::try_from(now_ms).unwrap_or(i64::MAX)
                ],
                |row| row.get::<_, i64>(0),
            )
            .map(|count| count as u64)
            .map_err(|error| format!("cannot count active role tasks: {error}"))
    }

    /// Atomically read-modify-write one ledger row's `result_json` inside an
    /// `IMMEDIATE` transaction, so a concurrent caller can never observe and
    /// rewrite the same intermediate state (S4 repair budget, droid P1-2).
    ///
    /// The closure decides the new payload: `None` writes nothing. Returns
    /// `Ok(None)` when the row does not exist or belongs to another `kind`, so
    /// callers never mutate an unrelated operation.
    pub fn update_operation_result<R>(
        &mut self,
        op_id: &str,
        kind: &str,
        update: impl FnOnce(&str) -> Result<(Option<String>, R), String>,
    ) -> Result<Option<R>, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin ledger update: {error}"))?;
        let existing: Option<(String, String)> = tx
            .query_row(
                "SELECT kind, result_json FROM operations WHERE op_id = ?1",
                params![op_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| format!("cannot read ledger row: {error}"))?;
        let Some((stored_kind, result_json)) = existing else {
            return Ok(None);
        };
        if stored_kind != kind {
            return Ok(None);
        }
        let (payload, value) = update(&result_json)?;
        if let Some(payload) = payload {
            tx.execute(
                // Only the payload changes: the receipt's own `updated_at` and
                // retention deadline stay anchored to its delivery outcome, so a
                // late repair attempt never rescues an archived receipt.
                "UPDATE operations SET result_json = ?2 WHERE op_id = ?1",
                params![op_id, payload],
            )
            .map_err(|error| format!("cannot write ledger row: {error}"))?;
        }
        tx.commit()
            .map_err(|error| format!("cannot commit ledger update: {error}"))?;
        Ok(Some(value))
    }

    /// S4 archive read: rows of `kind` whose retention window has already
    /// elapsed. Default ledger queries hide them; the runtime never deletes them
    /// (see the prune carve-out), so a terminal receipt stays queryable here.
    pub fn operation_ledgers_archived(
        &self,
        kind: &str,
        limit: usize,
    ) -> Result<Vec<OperationLedgerRecord>, String> {
        let limit = i64::try_from(limit.clamp(1, 1024)).unwrap_or(1024);
        let mut statement = self
            .conn
            .prepare(
                "SELECT op_id, kind, idempotency_key, request_hash, phase, state,
                        result_json, created_at, updated_at, expires_at
                 FROM operations
                 WHERE kind = ?1
                   AND expires_at IS NOT NULL AND expires_at <= ?2
                 ORDER BY updated_at DESC, op_id DESC
                 LIMIT ?3",
            )
            .map_err(|error| format!("cannot prepare archived operation list: {error}"))?;
        let now_ms = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(i64::MAX);
        let rows = statement
            .query_map(params![kind, now_ms, limit], |row| {
                Ok(OperationLedgerRecord {
                    op_id: row.get(0)?,
                    kind: row.get(1)?,
                    idempotency_key: row.get(2)?,
                    request_hash: row.get(3)?,
                    phase: row.get(4)?,
                    state: row.get(5)?,
                    result_json: row.get(6)?,
                    created_at: row.get(7)?,
                    updated_at: row.get(8)?,
                    expires_at: row.get(9)?,
                })
            })
            .map_err(|error| format!("cannot list archived operations: {error}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot read archived operation row: {error}"))
    }

    pub fn operation_ledgers(
        &self,
        kind: &str,
        limit: usize,
    ) -> Result<Vec<OperationLedgerRecord>, String> {
        let limit = i64::try_from(limit.clamp(1, 1024)).unwrap_or(1024);
        let mut statement = self
            .conn
            .prepare(
                "SELECT op_id, kind, idempotency_key, request_hash, phase, state,
                        result_json, created_at, updated_at, expires_at
                 FROM operations
                 WHERE kind = ?1
                   AND (expires_at IS NULL OR expires_at > ?2)
                 ORDER BY updated_at DESC, op_id DESC
                 LIMIT ?3",
            )
            .map_err(|error| format!("cannot prepare operation ledger list: {error}"))?;
        let now_ms = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(i64::MAX);
        let rows = statement
            .query_map(params![kind, now_ms, limit], |row| {
                Ok(OperationLedgerRecord {
                    op_id: row.get(0)?,
                    kind: row.get(1)?,
                    idempotency_key: row.get(2)?,
                    request_hash: row.get(3)?,
                    phase: row.get(4)?,
                    state: row.get(5)?,
                    result_json: row.get(6)?,
                    created_at: row.get(7)?,
                    updated_at: row.get(8)?,
                    expires_at: row.get(9)?,
                })
            })
            .map_err(|error| format!("cannot query operation ledger list: {error}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot decode operation ledger list: {error}"))
    }

    /// All live ledgers of one kind in one phase, unbounded: the agent-task
    /// budget sweep needs every still-active task, not just the most recent
    /// window (S5 review P1-5).
    pub fn operation_ledgers_by_phase(
        &self,
        kind: &str,
        phase: &str,
    ) -> Result<Vec<OperationLedgerRecord>, String> {
        operation_ledgers_by_phase_conn(&self.conn, kind, phase)
    }

    #[cfg(test)]
    pub fn append_continuity_turn(
        &mut self,
        input: ContinuityTurnInput<'_>,
    ) -> Result<bool, String> {
        self.append_continuity_turn_scoped(input, None)
            .map(|(inserted, _)| inserted)
    }

    pub fn append_continuity_turn_scoped(
        &mut self,
        input: ContinuityTurnInput<'_>,
        scope: Option<ContinuityAccountScope<'_>>,
    ) -> Result<(bool, String), String> {
        let ContinuityTurnInput {
            continuity_id,
            conversation_id,
            workspace_id,
            project_id,
            title,
            message_id,
            role,
            text,
            fingerprint,
            observed_at,
        } = input;
        if continuity_id.is_empty() || conversation_id.is_empty() || message_id.is_empty() {
            return Err("continuity_id, conversation_id and message_id are required".to_owned());
        }
        if !matches!(role, "user" | "assistant") {
            return Err(format!("unsupported continuity role {role:?}"));
        }
        if let Some(scope) = scope {
            validate_continuity_account_scope(scope)?;
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin continuity append: {error}"))?;
        let workspace_id = workspace_id.unwrap_or("");
        let canonical_continuity_id = if let Some(scope) = scope {
            let requested_exists = tx
                .query_row(
                    "SELECT 1 FROM continuity_chains WHERE continuity_id = ?1",
                    [continuity_id],
                    |_| Ok(()),
                )
                .optional()
                .map_err(|error| format!("cannot inspect continuity chain before append: {error}"))?
                .is_some();
            if requested_exists {
                let has_own = continuity_chain_has_own_evidence(&tx, continuity_id, scope)?;
                let has_foreign = continuity_chain_has_foreign_evidence(&tx, continuity_id, scope)?;
                let same_provider_foreign =
                    continuity_chain_has_same_provider_foreign_account(&tx, continuity_id, scope)?;
                if same_provider_foreign || (has_foreign && !has_own) {
                    return Err("continuity_account_mismatch".to_owned());
                }
            }
            let mut active_stmt = tx
                .prepare(
                    "SELECT DISTINCT b.continuity_id
                     FROM continuity_bindings b
                     JOIN continuity_chains c ON c.continuity_id = b.continuity_id
                     WHERE b.conversation_id = ?1 AND c.status = 'active'
                     ORDER BY b.continuity_id",
                )
                .map_err(|error| {
                    format!("cannot prepare scoped continuity owner lookup: {error}")
                })?;
            let owner_rows = active_stmt
                .query_map([conversation_id], |row| row.get::<_, String>(0))
                .map_err(|error| format!("cannot query scoped continuity owner lookup: {error}"))?;
            let mut all_active = Vec::new();
            for row in owner_rows {
                all_active.push(row.map_err(|error| {
                    format!("cannot decode scoped continuity owner lookup: {error}")
                })?);
            }
            drop(active_stmt);

            let ContinuityChainPartition {
                owned,
                pure_legacy,
                foreign,
            } = partition_continuity_chains_for_scope(&tx, &all_active, scope)?;
            let candidate_bucket = if !owned.is_empty() {
                Some(&owned)
            } else if foreign.is_empty() && !pure_legacy.is_empty() {
                Some(&pure_legacy)
            } else {
                None
            };
            match candidate_bucket {
                None => continuity_id.to_owned(),
                Some(bucket) => match bucket.as_slice() {
                    [] => continuity_id.to_owned(),
                    [only] => only.clone(),
                    many => {
                        let mut ws_owners = Vec::new();
                        let mut ws_stmt = tx
                            .prepare(
                                "SELECT DISTINCT continuity_id FROM continuity_bindings
                                 WHERE conversation_id = ?1 AND workspace_id = ?2",
                            )
                            .map_err(|error| {
                                format!("cannot inspect workspace continuity owners: {error}")
                            })?;
                        let ws_rows = ws_stmt
                            .query_map(params![conversation_id, workspace_id], |row| {
                                row.get::<_, String>(0)
                            })
                            .map_err(|error| {
                                format!("cannot query workspace continuity owners: {error}")
                            })?;
                        for row in ws_rows {
                            let id = row.map_err(|error| {
                                format!("cannot decode workspace continuity owner: {error}")
                            })?;
                            if many.contains(&id) {
                                ws_owners.push(id);
                            }
                        }
                        drop(ws_stmt);
                        if ws_owners.len() == 1 && ws_owners[0] == continuity_id {
                            for other_id in many {
                                if other_id != continuity_id {
                                    tx.execute(
                                        "DELETE FROM continuity_bindings
                                         WHERE conversation_id = ?1 AND continuity_id = ?2",
                                        params![conversation_id, other_id],
                                    )
                                    .map_err(|error| {
                                        format!("cannot repair continuity owner bindings: {error}")
                                    })?;
                                }
                            }
                            continuity_id.to_owned()
                        } else {
                            return Err("continuity_binding_ambiguous".to_owned());
                        }
                    }
                },
            }
        } else {
            if continuity_chain_has_any_account(&tx, continuity_id)? {
                return Err("continuity_account_scope_unavailable".to_owned());
            }
            let (owner_count, only_owner, incoming_workspace_owner, workspace_owner_count) = tx
                .query_row(
                    "SELECT COUNT(DISTINCT b.continuity_id),
                            MIN(b.continuity_id),
                            MAX(CASE WHEN b.continuity_id = ?2 AND b.workspace_id = ?3 THEN 1 ELSE 0 END),
                            COUNT(DISTINCT CASE WHEN b.workspace_id = ?3 THEN b.continuity_id END)
                     FROM continuity_bindings b
                     JOIN continuity_chains c ON c.continuity_id = b.continuity_id
                     WHERE b.conversation_id = ?1 AND c.status = 'active'",
                    params![conversation_id, continuity_id, workspace_id],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                            row.get::<_, i64>(3)?,
                        ))
                    },
                )
                .map_err(|error| format!("cannot resolve continuity owner before append: {error}"))?;
            let canonical_continuity_id = match (owner_count, only_owner) {
                (0, _) => continuity_id.to_owned(),
                (1, Some(owner)) => owner,
                (count, _)
                    if count > 1 && incoming_workspace_owner != 0 && workspace_owner_count == 1 =>
                {
                    continuity_id.to_owned()
                }
                _ => return Err("continuity_binding_ambiguous".to_owned()),
            };
            if continuity_chain_has_any_account(&tx, &canonical_continuity_id)? {
                return Err("continuity_account_scope_unavailable".to_owned());
            }
            if owner_count > 1 {
                let mut active_stmt = tx
                    .prepare(
                        "SELECT DISTINCT b.continuity_id
                         FROM continuity_bindings b
                         JOIN continuity_chains c ON c.continuity_id = b.continuity_id
                         WHERE b.conversation_id = ?1 AND c.status = 'active'",
                    )
                    .map_err(|error| {
                        format!("cannot inspect active continuity owners before repair: {error}")
                    })?;
                let active_ids = active_stmt
                    .query_map([conversation_id], |row| row.get::<_, String>(0))
                    .map_err(|error| {
                        format!("cannot query active continuity owners before repair: {error}")
                    })?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|error| {
                        format!("cannot decode active continuity owners before repair: {error}")
                    })?;
                drop(active_stmt);
                for existing_id in active_ids {
                    if continuity_chain_has_any_account(&tx, &existing_id)? {
                        return Err("continuity_account_scope_unavailable".to_owned());
                    }
                }
                tx.execute(
                    "DELETE FROM continuity_bindings
                     WHERE conversation_id = ?1 AND continuity_id <> ?2
                       AND continuity_id IN (
                           SELECT continuity_id FROM continuity_chains WHERE status = 'active'
                       )",
                    params![conversation_id, canonical_continuity_id],
                )
                .map_err(|error| format!("cannot repair continuity owner bindings: {error}"))?;
            }
            canonical_continuity_id
        };
        tx.execute(
            "INSERT INTO continuity_chains (
                continuity_id, title, project_id, status, created_at, updated_at
             ) VALUES (?1, ?2, ?3, 'active', ?4, ?4)
             ON CONFLICT(continuity_id) DO UPDATE SET
                title = COALESCE(excluded.title, continuity_chains.title),
                project_id = COALESCE(excluded.project_id, continuity_chains.project_id),
                updated_at = MAX(continuity_chains.updated_at, excluded.updated_at)",
            params![canonical_continuity_id, title, project_id, observed_at],
        )
        .map_err(|error| format!("cannot upsert continuity chain: {error}"))?;
        tx.execute(
            "INSERT OR IGNORE INTO continuity_bindings (
                continuity_id, conversation_id, workspace_id, bound_at
             ) VALUES (?1, ?2, ?3, ?4)",
            params![
                canonical_continuity_id,
                conversation_id,
                workspace_id,
                observed_at
            ],
        )
        .map_err(|error| format!("cannot persist continuity binding: {error}"))?;
        if let Some(scope) = scope
            && let Some(session_ref) = scope.session_ref
        {
            tx.execute(
                "INSERT OR IGNORE INTO continuity_provider_bindings (
                    continuity_id, provider, account_ref, space_ref, session_ref, bound_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    canonical_continuity_id,
                    scope.provider,
                    scope.account_ref,
                    scope.space_ref.unwrap_or(""),
                    session_ref,
                    observed_at
                ],
            )
            .map_err(|error| format!("cannot persist continuity provider binding: {error}"))?;
        }
        let turn_provider = scope.map_or("legacy", |value| value.provider);
        let turn_account_ref = scope.map_or("", |value| value.account_ref);
        let turn_space_ref = scope.and_then(|value| value.space_ref).unwrap_or("");
        let turn_session_ref = scope.and_then(|value| value.session_ref).unwrap_or("");
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO continuity_turns (
                    continuity_id, conversation_id, message_id, role, text,
                    fingerprint, observed_at, provider, account_ref, space_ref,
                    provider_session_ref
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    canonical_continuity_id,
                    conversation_id,
                    message_id,
                    role,
                    text,
                    fingerprint,
                    observed_at,
                    turn_provider,
                    turn_account_ref,
                    turn_space_ref,
                    turn_session_ref
                ],
            )
            .map_err(|error| format!("cannot append continuity turn: {error}"))?;
        if inserted == 1 {
            tx.execute(
                "INSERT INTO continuity_memory_fts(continuity_id, source_kind, source_id, text)
                 VALUES (?1, 'turn', ?2, ?3)",
                params![canonical_continuity_id, message_id, text],
            )
            .map_err(|error| format!("cannot index continuity turn: {error}"))?;
        }
        tx.commit()
            .map_err(|error| format!("cannot commit continuity append: {error}"))?;
        Ok((inserted == 1, canonical_continuity_id))
    }

    #[cfg(test)]
    pub fn continuity_resume(
        &self,
        continuity_id: &str,
        max_turns: usize,
    ) -> Result<Option<ContinuityResumeRecord>, String> {
        self.continuity_resume_scoped(continuity_id, max_turns, None)
    }

    pub fn continuity_resume_scoped(
        &self,
        continuity_id: &str,
        max_turns: usize,
        scope: Option<ContinuityAccountScope<'_>>,
    ) -> Result<Option<ContinuityResumeRecord>, String> {
        if let Some(scope) = scope {
            validate_continuity_account_scope(scope)?;
        }
        let chain = self
            .conn
            .query_row(
                "SELECT continuity_id, title, project_id, status, updated_at
                 FROM continuity_chains WHERE continuity_id = ?1",
                [continuity_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| format!("cannot read continuity chain: {error}"))?;
        let Some((continuity_id, mut title, project_id, status, updated_at)) = chain else {
            return Ok(None);
        };
        let is_mixed_chain = if let Some(scope) = scope {
            let has_own = continuity_chain_has_own_evidence(&self.conn, &continuity_id, scope)?;
            let has_foreign =
                continuity_chain_has_foreign_evidence(&self.conn, &continuity_id, scope)?;
            if has_foreign && !has_own {
                return Ok(None);
            }
            has_foreign
                || (has_own
                    && continuity_chain_has_unprovable_content(&self.conn, &continuity_id, scope)?)
        } else {
            false
        };
        let checkpoint = if is_mixed_chain {
            title = None;
            None
        } else {
            self.conn
                .query_row(
                    "SELECT summary FROM continuity_checkpoints
                     WHERE continuity_id = ?1 ORDER BY created_at DESC LIMIT 1",
                    [&continuity_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(|error| format!("cannot read continuity checkpoint: {error}"))?
        };
        let limit = i64::try_from(max_turns.clamp(1, 64)).unwrap_or(64);
        let mut turns = if is_mixed_chain {
            let scope = scope.expect("mixed chain implies Some(scope)");
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT conversation_id, message_id, role, text, observed_at
                     FROM continuity_turns
                     WHERE continuity_id = ?1
                       AND account_ref = ?2
                       AND (provider = ?3 OR provider = 'legacy')
                     ORDER BY observed_at DESC LIMIT ?4",
                )
                .map_err(|error| {
                    format!("cannot prepare scoped continuity turns query: {error}")
                })?;
            let rows = stmt
                .query_map(
                    params![continuity_id, scope.account_ref, scope.provider, limit],
                    |row| {
                        Ok(ContinuityTurnRecord {
                            conversation_id: row.get(0)?,
                            message_id: row.get(1)?,
                            role: row.get(2)?,
                            text: row.get(3)?,
                            observed_at: row.get(4)?,
                        })
                    },
                )
                .map_err(|error| format!("cannot query scoped continuity turns: {error}"))?;
            let mut collected = Vec::new();
            for row in rows {
                collected.push(
                    row.map_err(|error| format!("cannot decode scoped continuity turn: {error}"))?,
                );
            }
            if collected.is_empty() {
                return Ok(None);
            }
            collected
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT conversation_id, message_id, role, text, observed_at
                     FROM continuity_turns WHERE continuity_id = ?1
                     ORDER BY observed_at DESC LIMIT ?2",
                )
                .map_err(|error| format!("cannot prepare continuity turns query: {error}"))?;
            let rows = stmt
                .query_map(params![continuity_id, limit], |row| {
                    Ok(ContinuityTurnRecord {
                        conversation_id: row.get(0)?,
                        message_id: row.get(1)?,
                        role: row.get(2)?,
                        text: row.get(3)?,
                        observed_at: row.get(4)?,
                    })
                })
                .map_err(|error| format!("cannot query continuity turns: {error}"))?;
            let mut collected = Vec::new();
            for row in rows {
                collected
                    .push(row.map_err(|error| format!("cannot decode continuity turn: {error}"))?);
            }
            collected
        };
        turns.reverse();
        // Keep resume payloads bounded. The browser stores raw history durably;
        // a fresh context window should receive only the most recent useful tail.
        let mut bytes = turns.iter().map(|turn| turn.text.len()).sum::<usize>();
        while turns.len() > 1 && bytes > 64 * 1024 {
            bytes = bytes.saturating_sub(turns[0].text.len());
            turns.remove(0);
        }
        Ok(Some(ContinuityResumeRecord {
            continuity_id,
            title,
            project_id,
            status,
            checkpoint,
            turns,
            updated_at,
        }))
    }

    pub fn continuity_work_chain_id(&self, continuity_id: &str) -> Result<Option<String>, String> {
        self.conn
            .query_row(
                "SELECT work_chain_id FROM continuity_chains WHERE continuity_id = ?1",
                [continuity_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map(|value| value.flatten())
            .map_err(|error| format!("cannot read continuity work chain: {error}"))
    }

    #[cfg(test)]
    pub fn continuity_candidates(&self, limit: usize) -> Result<Vec<ContinuityCandidate>, String> {
        self.continuity_candidates_scoped(limit, None)
    }

    pub fn continuity_candidates_scoped(
        &self,
        limit: usize,
        scope: Option<ContinuityAccountScope<'_>>,
    ) -> Result<Vec<ContinuityCandidate>, String> {
        let bounded = limit.clamp(1, 20);
        let Some(scope) = scope else {
            let limit = i64::try_from(bounded).unwrap_or(20);
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT continuity_id, title, project_id, status, updated_at
                     FROM continuity_chains WHERE status = 'active'
                     ORDER BY updated_at DESC LIMIT ?1",
                )
                .map_err(|error| format!("cannot prepare continuity candidates query: {error}"))?;
            let rows = stmt
                .query_map([limit], |row| {
                    Ok(ContinuityCandidate {
                        continuity_id: row.get(0)?,
                        title: row.get(1)?,
                        project_id: row.get(2)?,
                        status: row.get(3)?,
                        updated_at: row.get(4)?,
                    })
                })
                .map_err(|error| format!("cannot query continuity candidates: {error}"))?;
            let mut result = Vec::new();
            for row in rows {
                result.push(
                    row.map_err(|error| format!("cannot decode continuity candidate: {error}"))?,
                );
            }
            return Ok(result);
        };
        validate_continuity_account_scope(scope)?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT continuity_id, title, project_id, status, updated_at
                 FROM continuity_chains WHERE status = 'active'
                 ORDER BY updated_at DESC",
            )
            .map_err(|error| {
                format!("cannot prepare scoped continuity candidates query: {error}")
            })?;
        let rows = stmt
            .query_map([], |row| {
                Ok(ContinuityCandidate {
                    continuity_id: row.get(0)?,
                    title: row.get(1)?,
                    project_id: row.get(2)?,
                    status: row.get(3)?,
                    updated_at: row.get(4)?,
                })
            })
            .map_err(|error| format!("cannot query scoped continuity candidates: {error}"))?;
        let mut result = Vec::with_capacity(bounded);
        for row in rows {
            let mut candidate =
                row.map_err(|error| format!("cannot decode scoped continuity candidate: {error}"))?;
            let has_own =
                continuity_chain_has_own_evidence(&self.conn, &candidate.continuity_id, scope)?;
            let has_foreign =
                continuity_chain_has_foreign_evidence(&self.conn, &candidate.continuity_id, scope)?;
            if has_foreign && !has_own {
                continue;
            }
            let is_mixed = has_foreign
                || (has_own
                    && continuity_chain_has_unprovable_content(
                        &self.conn,
                        &candidate.continuity_id,
                        scope,
                    )?);
            if is_mixed {
                if !continuity_chain_has_provably_owned_turns(
                    &self.conn,
                    &candidate.continuity_id,
                    scope,
                )? {
                    continue;
                }
                candidate.title = None;
            }
            result.push(candidate);
            if result.len() >= bounded {
                break;
            }
        }
        Ok(result)
    }

    #[cfg(test)]
    pub fn continuity_search(
        &self,
        input: ContinuitySearchInput<'_>,
    ) -> Result<Vec<ContinuitySearchCandidate>, String> {
        self.continuity_search_scoped(input, None)
    }

    pub fn continuity_search_scoped(
        &self,
        input: ContinuitySearchInput<'_>,
        scope: Option<ContinuityAccountScope<'_>>,
    ) -> Result<Vec<ContinuitySearchCandidate>, String> {
        if let Some(scope) = scope {
            validate_continuity_account_scope(scope)?;
        }
        let bounded = input.limit.clamp(1, 10);
        let project_id = input
            .project_id
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let repo_id = input
            .repo_id
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let workspace_id = input
            .workspace_id
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let conversation_id = input
            .conversation_id
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let query = input.query.map(str::trim).filter(|value| !value.is_empty());
        let provider_filter = input
            .provider_filter
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let allow_empty_project = i64::from(input.allow_empty_project);

        let sql = if scope.is_some() {
            "SELECT c.continuity_id, c.title, c.project_id, c.status, c.updated_at,
                    c.project_ref, c.repo_id, c.work_chain_id
             FROM continuity_chains c
             WHERE c.status = 'active'
               AND (?1 IS NULL OR c.project_id = ?1 OR (?6 != 0 AND ?4 IS NOT NULL AND (c.project_id IS NULL OR c.project_id = '')))
               AND (?2 IS NULL
                    OR c.repo_id = ?2
                    OR (?5 IS NOT NULL AND c.repo_id IS NULL))
               AND (?3 IS NULL OR EXISTS (
                   SELECT 1 FROM continuity_bindings bw
                   WHERE bw.continuity_id = c.continuity_id AND bw.workspace_id = ?3
               ))
               AND (?4 IS NULL OR EXISTS (
                   SELECT 1 FROM continuity_bindings bc
                   WHERE bc.continuity_id = c.continuity_id AND bc.conversation_id = ?4
               ))
             ORDER BY c.updated_at DESC"
        } else {
            "SELECT c.continuity_id, c.title, c.project_id, c.status, c.updated_at,
                    c.project_ref, c.repo_id, c.work_chain_id
             FROM continuity_chains c
             WHERE c.status = 'active'
               AND (?1 IS NULL OR c.project_id = ?1 OR (?6 != 0 AND ?4 IS NOT NULL AND (c.project_id IS NULL OR c.project_id = '')))
               AND (?2 IS NULL
                    OR c.repo_id = ?2
                    OR (?5 IS NOT NULL AND c.repo_id IS NULL))
               AND (?3 IS NULL OR EXISTS (
                   SELECT 1 FROM continuity_bindings bw
                   WHERE bw.continuity_id = c.continuity_id AND bw.workspace_id = ?3
               ))
               AND (?4 IS NULL OR EXISTS (
                   SELECT 1 FROM continuity_bindings bc
                   WHERE bc.continuity_id = c.continuity_id AND bc.conversation_id = ?4
               ))
               AND (?5 IS NULL
                    OR instr(lower(COALESCE(c.title, '')), lower(?5)) > 0
                    OR EXISTS (
                        SELECT 1 FROM continuity_turns tq
                        WHERE tq.continuity_id = c.continuity_id
                          AND instr(lower(tq.text), lower(?5)) > 0
                    ))
             ORDER BY c.updated_at DESC"
        };

        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|error| format!("cannot prepare continuity search: {error}"))?;
        let mut basic: Vec<(ContinuitySearchCandidate, bool)> = Vec::new();
        if let Some(scope) = scope {
            let rows = stmt
                .query_map(
                    params![
                        project_id,
                        repo_id,
                        workspace_id,
                        conversation_id,
                        query,
                        allow_empty_project
                    ],
                    |row| {
                        Ok(ContinuitySearchCandidate {
                            continuity_id: row.get(0)?,
                            title: row.get(1)?,
                            project_id: row.get(2)?,
                            status: row.get(3)?,
                            updated_at: row.get(4)?,
                            project_ref: row.get(5)?,
                            repo_id: row.get(6)?,
                            work_chain_id: row.get(7)?,
                            workspace_ids: Vec::new(),
                            recent_user_excerpt: None,
                            recent_assistant_excerpt: None,
                        })
                    },
                )
                .map_err(|error| format!("cannot query continuity search: {error}"))?;
            for row in rows {
                let mut candidate = row.map_err(|error| {
                    format!("cannot decode continuity search candidate: {error}")
                })?;
                if let Some(expected_provider) = provider_filter
                    && !self.continuity_chain_matches_url_provider(
                        &candidate.continuity_id,
                        expected_provider,
                    )?
                {
                    continue;
                }
                let has_own =
                    continuity_chain_has_own_evidence(&self.conn, &candidate.continuity_id, scope)?;
                let has_foreign = continuity_chain_has_foreign_evidence(
                    &self.conn,
                    &candidate.continuity_id,
                    scope,
                )?;
                if has_foreign && !has_own {
                    continue;
                }
                let is_mixed = has_foreign
                    || (has_own
                        && continuity_chain_has_unprovable_content(
                            &self.conn,
                            &candidate.continuity_id,
                            scope,
                        )?);
                if is_mixed {
                    if !continuity_chain_has_provably_owned_turns(
                        &self.conn,
                        &candidate.continuity_id,
                        scope,
                    )? {
                        continue;
                    }
                    candidate.title = None;
                    if let Some(ws) = workspace_id
                        && !continuity_mixed_chain_owns_workspace_or_conversation(
                            &self.conn,
                            &candidate.continuity_id,
                            scope,
                            Some(ws),
                            None,
                        )?
                    {
                        continue;
                    }
                    if let Some(conv) = conversation_id
                        && !continuity_mixed_chain_owns_workspace_or_conversation(
                            &self.conn,
                            &candidate.continuity_id,
                            scope,
                            None,
                            Some(conv),
                        )?
                    {
                        continue;
                    }
                }
                if let Some(q) = query {
                    let matched = continuity_chain_matches_query(
                        &self.conn,
                        &candidate.continuity_id,
                        candidate.title.as_deref(),
                        q,
                        if is_mixed { Some(scope) } else { None },
                    )?;
                    if !matched {
                        continue;
                    }
                }
                basic.push((candidate, is_mixed));
                if basic.len() >= bounded {
                    break;
                }
            }
        } else {
            let rows = stmt
                .query_map(
                    params![
                        project_id,
                        repo_id,
                        workspace_id,
                        conversation_id,
                        query,
                        allow_empty_project
                    ],
                    |row| {
                        Ok(ContinuitySearchCandidate {
                            continuity_id: row.get(0)?,
                            title: row.get(1)?,
                            project_id: row.get(2)?,
                            status: row.get(3)?,
                            updated_at: row.get(4)?,
                            project_ref: row.get(5)?,
                            repo_id: row.get(6)?,
                            work_chain_id: row.get(7)?,
                            workspace_ids: Vec::new(),
                            recent_user_excerpt: None,
                            recent_assistant_excerpt: None,
                        })
                    },
                )
                .map_err(|error| format!("cannot query continuity search: {error}"))?;
            for row in rows {
                let candidate = row.map_err(|error| {
                    format!("cannot decode continuity search candidate: {error}")
                })?;
                if let Some(expected_provider) = provider_filter
                    && !self.continuity_chain_matches_url_provider(
                        &candidate.continuity_id,
                        expected_provider,
                    )?
                {
                    continue;
                }
                basic.push((candidate, false));
                if basic.len() >= bounded {
                    break;
                }
            }
        }
        drop(stmt);

        let mut workspace_stmt = self
            .conn
            .prepare(
                "SELECT DISTINCT workspace_id
                 FROM continuity_bindings
                 WHERE continuity_id = ?1 AND workspace_id <> ''
                 ORDER BY bound_at DESC
                 LIMIT 8",
            )
            .map_err(|error| format!("cannot prepare continuity workspace lookup: {error}"))?;
        let mut mixed_workspace_stmt = self
            .conn
            .prepare(
                "SELECT DISTINCT b.workspace_id
                 FROM continuity_bindings b
                 WHERE b.continuity_id = ?1
                   AND b.workspace_id <> ''
                   AND b.conversation_id IN (
                       SELECT DISTINCT t.conversation_id
                       FROM continuity_turns t
                       WHERE t.continuity_id = ?1
                         AND t.account_ref = ?2
                         AND (t.provider = ?3 OR t.provider = 'legacy')
                   )
                 ORDER BY b.bound_at DESC
                 LIMIT 8",
            )
            .map_err(|error| {
                format!("cannot prepare scoped continuity workspace lookup: {error}")
            })?;
        let mut recent_stmt = self
            .conn
            .prepare(
                "SELECT role, text
                 FROM continuity_turns
                 WHERE continuity_id = ?1
                 ORDER BY observed_at DESC
                 LIMIT 12",
            )
            .map_err(|error| format!("cannot prepare continuity excerpt lookup: {error}"))?;
        let mut mixed_recent_stmt = self
            .conn
            .prepare(
                "SELECT role, text
                 FROM continuity_turns
                 WHERE continuity_id = ?1
                   AND account_ref = ?2
                   AND (provider = ?3 OR provider = 'legacy')
                 ORDER BY observed_at DESC
                 LIMIT 12",
            )
            .map_err(|error| format!("cannot prepare scoped continuity excerpt lookup: {error}"))?;

        let mut result = Vec::with_capacity(basic.len());
        for (candidate, is_mixed_chain) in basic {
            let mut workspace_ids = Vec::new();
            if is_mixed_chain {
                let scope = scope.expect("mixed chain implies Some(scope)");
                let workspace_rows = mixed_workspace_stmt
                    .query_map(
                        params![
                            candidate.continuity_id.as_str(),
                            scope.account_ref,
                            scope.provider
                        ],
                        |row| row.get::<_, String>(0),
                    )
                    .map_err(|error| {
                        format!("cannot query scoped continuity workspaces: {error}")
                    })?;
                for row in workspace_rows {
                    workspace_ids.push(row.map_err(|error| {
                        format!("cannot decode scoped continuity workspace: {error}")
                    })?);
                }
            } else {
                let workspace_rows = workspace_stmt
                    .query_map([candidate.continuity_id.as_str()], |row| {
                        row.get::<_, String>(0)
                    })
                    .map_err(|error| format!("cannot query continuity workspaces: {error}"))?;
                for row in workspace_rows {
                    workspace_ids.push(
                        row.map_err(|error| {
                            format!("cannot decode continuity workspace: {error}")
                        })?,
                    );
                }
            }

            let mut recent_user_excerpt = None;
            let mut recent_assistant_excerpt = None;
            if is_mixed_chain {
                let scope = scope.expect("mixed chain implies Some(scope)");
                let recent_rows = mixed_recent_stmt
                    .query_map(
                        params![
                            candidate.continuity_id.as_str(),
                            scope.account_ref,
                            scope.provider
                        ],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                    )
                    .map_err(|error| format!("cannot query scoped continuity excerpts: {error}"))?;
                for row in recent_rows {
                    let (role, text) = row.map_err(|error| {
                        format!("cannot decode scoped continuity excerpt: {error}")
                    })?;
                    if role == "user" && recent_user_excerpt.is_none() {
                        recent_user_excerpt = Some(bounded_continuity_excerpt(&text));
                    } else if role == "assistant" && recent_assistant_excerpt.is_none() {
                        recent_assistant_excerpt = Some(bounded_continuity_excerpt(&text));
                    }
                    if recent_user_excerpt.is_some() && recent_assistant_excerpt.is_some() {
                        break;
                    }
                }
            } else {
                let recent_rows = recent_stmt
                    .query_map([candidate.continuity_id.as_str()], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|error| format!("cannot query continuity excerpts: {error}"))?;
                for row in recent_rows {
                    let (role, text) =
                        row.map_err(|error| format!("cannot decode continuity excerpt: {error}"))?;
                    if role == "user" && recent_user_excerpt.is_none() {
                        recent_user_excerpt = Some(bounded_continuity_excerpt(&text));
                    } else if role == "assistant" && recent_assistant_excerpt.is_none() {
                        recent_assistant_excerpt = Some(bounded_continuity_excerpt(&text));
                    }
                    if recent_user_excerpt.is_some() && recent_assistant_excerpt.is_some() {
                        break;
                    }
                }
            }

            result.push(ContinuitySearchCandidate {
                continuity_id: candidate.continuity_id,
                title: candidate.title,
                project_id: candidate.project_id,
                project_ref: candidate.project_ref,
                repo_id: candidate.repo_id,
                work_chain_id: candidate.work_chain_id,
                status: candidate.status,
                updated_at: candidate.updated_at,
                workspace_ids,
                recent_user_excerpt,
                recent_assistant_excerpt,
            });
        }
        Ok(result)
    }

    #[cfg(test)]
    pub fn continuity_for_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<String>, String> {
        self.continuity_for_conversation_scoped(conversation_id, None)
    }

    pub fn continuity_for_conversation_scoped(
        &self,
        conversation_id: &str,
        scope: Option<ContinuityAccountScope<'_>>,
    ) -> Result<Option<String>, String> {
        if let Some(scope) = scope {
            validate_continuity_account_scope(scope)?;
        }
        let mut stmt = self
            .conn
            .prepare(
                "SELECT DISTINCT b.continuity_id
                 FROM continuity_bindings b
                 JOIN continuity_chains c ON c.continuity_id = b.continuity_id
                 WHERE b.conversation_id = ?1 AND c.status = 'active'
                 ORDER BY c.updated_at DESC",
            )
            .map_err(|error| format!("cannot prepare continuity binding lookup: {error}"))?;
        let rows = stmt
            .query_map([conversation_id], |row| row.get::<_, String>(0))
            .map_err(|error| format!("cannot query continuity binding: {error}"))?;
        let mut raw_owner_ids = Vec::new();
        for row in rows {
            raw_owner_ids
                .push(row.map_err(|error| format!("cannot decode continuity binding: {error}"))?);
        }
        drop(stmt);

        let (owner_ids, owned_scope_filter) = if let Some(scope) = scope {
            let ContinuityChainPartition {
                owned,
                pure_legacy,
                foreign,
            } = partition_continuity_chains_for_scope(&self.conn, &raw_owner_ids, scope)?;
            if !owned.is_empty() {
                (owned, Some(scope))
            } else if foreign.is_empty() && !pure_legacy.is_empty() {
                (pure_legacy, None)
            } else {
                return Ok(None);
            }
        } else {
            (raw_owner_ids, None)
        };

        match owner_ids.as_slice() {
            [] => return Ok(None),
            [only] => return Ok(Some(only.clone())),
            _ => {}
        }
        if owner_ids.len() >= 9 {
            return Err("continuity_binding_ambiguous".to_owned());
        }
        if owned_scope_filter.is_none()
            && continuity_chains_have_conflicting_accounts(&self.conn, &owner_ids)?
        {
            return Err("continuity_binding_ambiguous".to_owned());
        }

        let mut legacy_stmt = self
            .conn
            .prepare(
                "SELECT c.continuity_id, c.project_id, b.first_bound_at,
                        MIN(t.observed_at), MAX(t.observed_at), COUNT(t.message_id)
                 FROM continuity_chains c
                 JOIN (
                     SELECT continuity_id, MIN(bound_at) AS first_bound_at
                     FROM continuity_bindings
                     WHERE conversation_id = ?1
                     GROUP BY continuity_id
                 ) b ON b.continuity_id = c.continuity_id
                 LEFT JOIN continuity_turns t
                   ON t.continuity_id = c.continuity_id
                  AND t.conversation_id = ?1
                  AND (?2 IS NULL OR (t.account_ref = ?2 AND (t.provider = ?3 OR t.provider = 'legacy')))
                 WHERE c.status = 'active'
                 GROUP BY c.continuity_id, c.project_id, b.first_bound_at
                 ORDER BY c.continuity_id",
            )
            .map_err(|error| format!("cannot prepare legacy continuity lookup: {error}"))?;
        let filter_account = owned_scope_filter.map(|value| value.account_ref);
        let filter_provider = owned_scope_filter.map(|value| value.provider);
        let legacy_rows = legacy_stmt
            .query_map(
                params![conversation_id, filter_account, filter_provider],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                        row.get::<_, i64>(5)?,
                    ))
                },
            )
            .map_err(|error| format!("cannot query legacy continuity segments: {error}"))?;
        let mut owners = Vec::with_capacity(owner_ids.len());
        for row in legacy_rows {
            let entry =
                row.map_err(|error| format!("cannot decode legacy continuity segment: {error}"))?;
            if owner_ids.contains(&entry.0) {
                owners.push(entry);
            }
        }
        if owners.len() != owner_ids.len() {
            return Err("continuity_binding_ambiguous".to_owned());
        }

        // Older extension builds could start a fresh chain for the same ChatGPT
        // conversation after a workspace transition. Resolve that legacy shape
        // only when persisted evidence proves strict succession; otherwise keep
        // the fail-closed ambiguity contract.
        let Some(expected_project) = owners[0].1.clone() else {
            return Err("continuity_binding_ambiguous".to_owned());
        };
        let mut segments = Vec::with_capacity(owners.len());
        for (continuity_id, project_id, first_bound_at, first_turn, last_turn, turn_count) in owners
        {
            if project_id.as_deref() != Some(expected_project.as_str()) || turn_count <= 0 {
                return Err("continuity_binding_ambiguous".to_owned());
            }
            let (Some(first_turn), Some(last_turn)) = (first_turn, last_turn) else {
                return Err("continuity_binding_ambiguous".to_owned());
            };
            if first_bound_at > first_turn || first_turn > last_turn {
                return Err("continuity_binding_ambiguous".to_owned());
            }
            segments.push((continuity_id, first_turn, last_turn));
        }
        segments.sort_by(|left, right| {
            left.1
                .cmp(&right.1)
                .then(left.2.cmp(&right.2))
                .then(left.0.cmp(&right.0))
        });
        if segments.windows(2).any(|window| window[0].2 >= window[1].1) {
            return Err("continuity_binding_ambiguous".to_owned());
        }
        Ok(segments.last().map(|segment| segment.0.clone()))
    }

    pub(crate) fn continuity_chain_matches_url_provider(
        &self,
        continuity_id: &str,
        url_provider: &str,
    ) -> Result<bool, String> {
        let has_any_provider: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM continuity_provider_bindings
                    WHERE continuity_id = ?1 AND provider <> '' AND provider <> 'legacy'
                ) OR EXISTS(
                    SELECT 1 FROM continuity_turns
                    WHERE continuity_id = ?1 AND provider <> '' AND provider <> 'legacy'
                ) OR EXISTS(
                    SELECT 1 FROM continuity_evidence
                    WHERE continuity_id = ?1
                      AND COALESCE(provider, '') <> '' AND COALESCE(provider, '') <> 'legacy'
                )",
                [continuity_id],
                |row| row.get::<_, i64>(0),
            )
            .map(|flag| flag != 0)
            .map_err(|error| format!("cannot inspect continuity chain provider: {error}"))?;
        if !has_any_provider {
            return Ok(true);
        }
        self.conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM continuity_provider_bindings
                    WHERE continuity_id = ?1 AND provider = ?2
                ) OR EXISTS(
                    SELECT 1 FROM continuity_turns
                    WHERE continuity_id = ?1 AND provider = ?2
                ) OR EXISTS(
                    SELECT 1 FROM continuity_evidence
                    WHERE continuity_id = ?1 AND provider = ?2
                )",
                params![continuity_id, url_provider],
                |row| row.get::<_, i64>(0),
            )
            .map(|flag| flag != 0)
            .map_err(|error| format!("cannot match continuity chain provider: {error}"))
    }

    pub(crate) fn continuity_chain_matches_auto_resume_evidence(
        &self,
        continuity_id: &str,
        expected_provider: Option<&str>,
        scope: Option<ContinuityAccountScope<'_>>,
    ) -> Result<bool, String> {
        let has_matching_provider = |provider: &str| -> Result<bool, String> {
            if provider.is_empty() || provider == "legacy" {
                return Ok(false);
            }
            self.conn
                .query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM continuity_provider_bindings
                        WHERE continuity_id = ?1 AND provider = ?2
                    ) OR EXISTS(
                        SELECT 1 FROM continuity_turns
                        WHERE continuity_id = ?1 AND provider = ?2
                    ) OR EXISTS(
                        SELECT 1 FROM continuity_evidence
                        WHERE continuity_id = ?1 AND provider = ?2
                    )",
                    params![continuity_id, provider],
                    |row| row.get::<_, i64>(0),
                )
                .map(|flag| flag != 0)
                .map_err(|error| format!("cannot inspect continuity provider evidence: {error}"))
        };
        if let Some(provider) = expected_provider {
            if !has_matching_provider(provider)? {
                return Ok(false);
            }
            if let Some(scope) = scope {
                if scope.provider != provider {
                    return Ok(false);
                }
                return continuity_chain_has_own_evidence(&self.conn, continuity_id, scope);
            }
            return Ok(true);
        }
        let has_structured_provider: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM continuity_provider_bindings
                    WHERE continuity_id = ?1 AND provider <> '' AND provider <> 'legacy'
                ) OR EXISTS(
                    SELECT 1 FROM continuity_turns
                    WHERE continuity_id = ?1 AND provider <> '' AND provider <> 'legacy'
                ) OR EXISTS(
                    SELECT 1 FROM continuity_evidence
                    WHERE continuity_id = ?1
                      AND COALESCE(provider, '') <> '' AND COALESCE(provider, '') <> 'legacy'
                )",
                [continuity_id],
                |row| row.get::<_, i64>(0),
            )
            .map(|flag| flag != 0)
            .map_err(|error| {
                format!("cannot inspect continuity structured provider evidence: {error}")
            })?;
        if !has_structured_provider {
            return Ok(false);
        }
        if let Some(scope) = scope {
            return continuity_chain_has_own_evidence(&self.conn, continuity_id, scope);
        }
        Ok(true)
    }

    /// #834: attach the durable continuity chain that owns one WebChat
    /// conversation when the conversation is already bound to a Herdr workspace
    /// through the dispatch or auto-bind path, without an explicit HUD/panel bind.
    ///
    /// Idempotent by construction, so a repeated dispatch, a concurrent attach and
    /// a late extension journal all converge on exactly one chain:
    ///
    /// - an existing single active owner of any supplied conversation identity is
    ///   reused instead of creating a second chain;
    /// - a new chain gets a deterministic id derived from the provider plus the
    ///   primary conversation identity, so a retry before the first binding row is
    ///   visible still cannot fork the chain;
    /// - every identity (primary plus aliases), the workspace binding and the
    ///   provider/session binding are inserted `OR IGNORE`, so re-attaching only
    ///   completes a partial binding set.
    ///
    /// Ambiguous ownership fails closed as `continuity_binding_ambiguous` rather
    /// than guessing or creating a duplicate chain.
    pub fn attach_continuity_for_conversation(
        &mut self,
        input: ContinuityAttachInput<'_>,
    ) -> Result<ContinuityAttachRecord, String> {
        let ContinuityAttachInput {
            conversation_id,
            conversation_aliases,
            provider,
            account_ref,
            space_ref,
            session_ref,
            workspace_id,
            project_id,
            title,
            observed_at,
        } = input;
        validate_work_memory_ref(conversation_id, 256, "conversation_id")?;
        for alias in conversation_aliases {
            validate_work_memory_ref(alias, 2048, "conversation_alias")?;
        }
        if let Some(value) = workspace_id {
            validate_work_memory_ref(value, 256, "workspace_id")?;
        }
        if let Some(value) = project_id {
            validate_work_memory_ref(value, 256, "project_id")?;
        }
        if let Some(value) = title {
            validate_work_memory_ref(value, 512, "title")?;
        }
        if observed_at < 0 {
            return Err("continuity_observed_at_invalid".to_owned());
        }
        match (provider, session_ref) {
            (Some(provider), Some(session_ref)) => {
                validate_provider_binding(provider, account_ref, space_ref, session_ref)?;
            }
            (None, None) => {}
            _ => return Err("continuity_provider_binding_incomplete".to_owned()),
        }
        let mut identities: Vec<&str> = Vec::with_capacity(conversation_aliases.len() + 1);
        identities.push(conversation_id);
        for alias in conversation_aliases {
            if !identities.contains(alias) {
                identities.push(alias);
            }
        }

        let scope = match (
            provider.map(str::trim).filter(|v| !v.is_empty()),
            account_ref.map(str::trim).filter(|v| !v.is_empty()),
        ) {
            (Some(provider), Some(account_ref)) => Some(ContinuityAccountScope {
                provider,
                account_ref,
                space_ref,
                session_ref,
            }),
            _ => None,
        };
        if let Some(scope) = scope {
            validate_continuity_account_scope(scope)?;
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin continuity attach: {error}"))?;
        let mut owners: Vec<String> = Vec::new();
        {
            let mut statement = tx
                .prepare(
                    "SELECT DISTINCT b.continuity_id
                     FROM continuity_bindings b
                     JOIN continuity_chains c ON c.continuity_id = b.continuity_id
                     WHERE b.conversation_id = ?1 AND c.status = 'active'
                     ORDER BY b.continuity_id",
                )
                .map_err(|error| format!("cannot prepare continuity attach lookup: {error}"))?;
            for identity in &identities {
                let rows = statement
                    .query_map([identity], |row| row.get::<_, String>(0))
                    .map_err(|error| format!("cannot query continuity attach lookup: {error}"))?;
                for row in rows {
                    owners.push(row.map_err(|error| {
                        format!("cannot decode continuity attach lookup: {error}")
                    })?);
                }
            }
        }
        if let (Some(provider), Some(session_ref)) = (provider, session_ref) {
            let mut prov_stmt = tx
                .prepare(
                    "SELECT DISTINCT b.continuity_id
                     FROM continuity_provider_bindings b
                     JOIN continuity_chains c ON c.continuity_id = b.continuity_id
                     WHERE b.provider = ?1 AND b.account_ref = ?2 AND b.session_ref = ?3
                       AND c.status = 'active'
                     ORDER BY b.continuity_id",
                )
                .map_err(|error| {
                    format!("cannot prepare continuity provider attach lookup: {error}")
                })?;
            let rows = prov_stmt
                .query_map(
                    params![provider, account_ref.unwrap_or(""), session_ref],
                    |row| row.get::<_, String>(0),
                )
                .map_err(|error| {
                    format!("cannot query continuity provider attach lookup: {error}")
                })?;
            for row in rows {
                owners.push(row.map_err(|error| {
                    format!("cannot decode continuity provider attach lookup: {error}")
                })?);
            }
        }
        owners.sort();
        owners.dedup();
        let (continuity_id, created) = if let Some(scope) = scope {
            let ContinuityChainPartition {
                owned,
                pure_legacy,
                foreign,
            } = partition_continuity_chains_for_scope(&tx, &owners, scope)?;
            if !owned.is_empty() {
                match owned.as_slice() {
                    [only] => (only.clone(), false),
                    _ => return Err("continuity_binding_ambiguous".to_owned()),
                }
            } else if foreign.is_empty() && !pure_legacy.is_empty() {
                match pure_legacy.as_slice() {
                    [only] => (only.clone(), false),
                    _ => return Err("continuity_binding_ambiguous".to_owned()),
                }
            } else {
                let digest = sha256_text(&format!(
                    "{}\n{}\n{}",
                    scope.provider, scope.account_ref, conversation_id
                ));
                let derived = format!("hc:auto:{}", &digest[..24]);
                let exists = tx
                    .query_row(
                        "SELECT 1 FROM continuity_chains WHERE continuity_id = ?1",
                        [&derived],
                        |_| Ok(()),
                    )
                    .optional()
                    .map_err(|error| format!("cannot inspect derived continuity chain: {error}"))?
                    .is_some();
                (derived, !exists)
            }
        } else {
            match owners.as_slice() {
                [] => {
                    // Deterministic id: the same conversation always derives the same
                    // chain, so an attach that races another attach cannot fork it.
                    let digest = sha256_text(&format!(
                        "{}\n{}",
                        provider.unwrap_or("webchat"),
                        conversation_id
                    ));
                    (format!("hc:auto:{}", &digest[..24]), true)
                }
                [only] => (only.clone(), false),
                _ => return Err("continuity_binding_ambiguous".to_owned()),
            }
        };
        tx.execute(
            "INSERT INTO continuity_chains (
                continuity_id, title, project_id, status, created_at, updated_at
             ) VALUES (?1, ?2, ?3, 'active', ?4, ?4)
             ON CONFLICT(continuity_id) DO UPDATE SET
                title = COALESCE(excluded.title, continuity_chains.title),
                project_id = COALESCE(excluded.project_id, continuity_chains.project_id),
                updated_at = MAX(continuity_chains.updated_at, excluded.updated_at)",
            params![continuity_id, title, project_id, observed_at],
        )
        .map_err(|error| format!("cannot upsert continuity chain: {error}"))?;
        let mut workspace_bound = false;
        for identity in &identities {
            let inserted = tx
                .execute(
                    "INSERT OR IGNORE INTO continuity_bindings (
                        continuity_id, conversation_id, workspace_id, bound_at
                     ) VALUES (?1, ?2, ?3, ?4)",
                    params![
                        continuity_id,
                        identity,
                        workspace_id.unwrap_or(""),
                        observed_at
                    ],
                )
                .map_err(|error| format!("cannot persist continuity binding: {error}"))?;
            if inserted == 1 && workspace_id.is_some() {
                workspace_bound = true;
            }
        }
        if let (Some(provider), Some(session_ref)) = (provider, session_ref) {
            tx.execute(
                "INSERT OR IGNORE INTO continuity_provider_bindings (
                    continuity_id, provider, account_ref, space_ref, session_ref, bound_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    continuity_id,
                    provider,
                    account_ref.unwrap_or(""),
                    space_ref.unwrap_or(""),
                    session_ref,
                    observed_at
                ],
            )
            .map_err(|error| format!("cannot persist continuity provider binding: {error}"))?;
        }
        tx.commit()
            .map_err(|error| format!("cannot commit continuity attach: {error}"))?;
        Ok(ContinuityAttachRecord {
            continuity_id,
            created,
            workspace_bound,
        })
    }

    #[cfg(test)]
    pub fn continuity_for_provider_session(
        &self,
        provider: &str,
        session_ref: &str,
    ) -> Result<Option<String>, String> {
        self.continuity_for_provider_session_scoped(provider, session_ref, None)
    }

    pub fn continuity_for_provider_session_scoped(
        &self,
        provider: &str,
        session_ref: &str,
        account_ref: Option<&str>,
    ) -> Result<Option<String>, String> {
        validate_work_memory_ref(provider, 64, "provider")?;
        validate_work_memory_ref(session_ref, 512, "session_ref")?;
        if let Some(account_ref) = account_ref {
            validate_work_memory_ref(account_ref, 256, "account_ref")?;
        }
        let mut stmt = self
            .conn
            .prepare(
                "SELECT DISTINCT b.continuity_id, b.account_ref
                 FROM continuity_provider_bindings b
                 JOIN continuity_chains c ON c.continuity_id = b.continuity_id
                 WHERE b.provider = ?1 AND b.session_ref = ?2 AND c.status = 'active'
                 ORDER BY c.updated_at DESC",
            )
            .map_err(|error| {
                format!("cannot prepare continuity provider session lookup: {error}")
            })?;
        let rows = stmt
            .query_map(params![provider, session_ref], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| format!("cannot query continuity provider session: {error}"))?;
        let mut owner_ids = Vec::new();
        for row in rows {
            let (continuity_id, row_account) =
                row.map_err(|error| format!("cannot decode continuity provider session: {error}"))?;
            if let Some(expected_account) = account_ref {
                if !row_account.is_empty() && row_account != expected_account {
                    continue;
                }
                let scope = ContinuityAccountScope {
                    provider,
                    account_ref: expected_account,
                    space_ref: None,
                    session_ref: Some(session_ref),
                };
                if row_account.is_empty()
                    && continuity_chain_has_foreign_evidence(&self.conn, &continuity_id, scope)?
                {
                    continue;
                }
            }
            if !owner_ids.contains(&continuity_id) {
                owner_ids.push(continuity_id);
            }
        }
        match owner_ids.as_slice() {
            [] => Ok(None),
            [only] => Ok(Some(only.clone())),
            _ => Err("continuity_binding_ambiguous".to_owned()),
        }
    }

    pub fn resolve_continuity_scope_for_session(
        &self,
        session_ref: &str,
    ) -> Result<Option<ResolvedContinuityScope>, String> {
        resolve_continuity_scope_for_session_conn(&self.conn, session_ref)
    }

    pub fn browser_session_ref_for_canonical_url_for_account(
        &self,
        canonical_url: &str,
        provider: &str,
        account_ref: &str,
    ) -> Result<Option<String>, String> {
        if canonical_url.is_empty()
            || canonical_url.len() > 2048
            || canonical_url != canonical_url.trim()
            || canonical_url.chars().any(char::is_control)
            || !canonical_url.starts_with("https://")
        {
            return Err("browser_canonical_url_invalid".to_owned());
        }
        validate_work_memory_ref(provider, 32, "provider")?;
        validate_work_memory_ref(account_ref, 256, "account_ref")?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT DISTINCT r.resource_ref
                 FROM browser_resource_locators l
                 JOIN browser_resources r ON r.resource_ref = l.resource_ref
                 WHERE l.canonical_url = ?1
                   AND r.kind = 'session'
                   AND r.provider = ?2",
            )
            .map_err(|error| {
                format!("cannot prepare account browser session URL lookup: {error}")
            })?;
        let refs = stmt
            .query_map(params![canonical_url, provider], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|error| format!("cannot query account browser session URL lookup: {error}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot read account browser session URL lookup: {error}"))?;
        let mut matched = Vec::new();
        for session_ref in refs {
            if let Some(scope) =
                resolve_continuity_scope_for_session_conn(&self.conn, &session_ref)?
                && scope.provider == provider
                && scope.account_ref == account_ref
            {
                matched.push(session_ref);
            }
        }
        match matched.len() {
            0 => Ok(None),
            1 => Ok(Some(matched.remove(0))),
            _ => Err("browser_canonical_url_ambiguous".to_owned()),
        }
    }

    pub fn bind_work_memory(&mut self, input: WorkMemoryBindingInput<'_>) -> Result<(), String> {
        validate_work_memory_partition(
            input.continuity_id,
            input.project_ref,
            input.repo_id,
            input.work_chain_id,
        )?;
        validate_provider_binding(
            input.provider,
            input.account_ref,
            input.space_ref,
            input.session_ref,
        )?;
        let account_ref = input.account_ref.unwrap_or("");
        let space_ref = input.space_ref.unwrap_or("");
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin work memory bind: {error}"))?;
        let partition_owner = tx
            .query_row(
                "SELECT continuity_id FROM continuity_chains
                 WHERE project_ref = ?1 AND repo_id = ?2 AND work_chain_id = ?3
                   AND continuity_id <> ?4
                 LIMIT 1",
                params![
                    input.project_ref,
                    input.repo_id,
                    input.work_chain_id,
                    input.continuity_id
                ],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| format!("cannot inspect work memory partition owner: {error}"))?;
        if partition_owner.is_some() {
            return Err("work_memory_partition_already_bound".to_owned());
        }
        tx.execute(
            "INSERT INTO continuity_chains (
                continuity_id, title, project_id, status, created_at, updated_at,
                project_ref, repo_id, work_chain_id
             ) VALUES (?1, NULL, NULL, 'active', ?5, ?5, ?2, ?3, ?4)
             ON CONFLICT(continuity_id) DO NOTHING",
            params![
                input.continuity_id,
                input.project_ref,
                input.repo_id,
                input.work_chain_id,
                input.bound_at
            ],
        )
        .map_err(|error| format!("cannot create work memory chain: {error}"))?;
        let existing = tx
            .query_row(
                "SELECT project_ref, repo_id, work_chain_id FROM continuity_chains WHERE continuity_id = ?1",
                [input.continuity_id],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .map_err(|error| format!("cannot read work memory partition: {error}"))?;
        if existing
            .0
            .as_deref()
            .is_some_and(|value| value != input.project_ref)
            || existing
                .1
                .as_deref()
                .is_some_and(|value| value != input.repo_id)
            || existing
                .2
                .as_deref()
                .is_some_and(|value| value != input.work_chain_id)
        {
            return Err("work_memory_partition_mismatch".to_owned());
        }
        tx.execute(
            "UPDATE continuity_chains SET
                project_ref = COALESCE(project_ref, ?2),
                repo_id = COALESCE(repo_id, ?3),
                work_chain_id = COALESCE(work_chain_id, ?4),
                updated_at = MAX(updated_at, ?5)
             WHERE continuity_id = ?1",
            params![
                input.continuity_id,
                input.project_ref,
                input.repo_id,
                input.work_chain_id,
                input.bound_at
            ],
        )
        .map_err(|error| format!("cannot bind work memory partition: {error}"))?;
        tx.execute(
            "INSERT OR IGNORE INTO continuity_provider_bindings (
                continuity_id, provider, account_ref, space_ref, session_ref, bound_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                input.continuity_id,
                input.provider,
                account_ref,
                space_ref,
                input.session_ref,
                input.bound_at
            ],
        )
        .map_err(|error| format!("cannot persist work memory provider binding: {error}"))?;
        tx.commit()
            .map_err(|error| format!("cannot commit work memory bind: {error}"))
    }

    pub fn append_work_memory_turn(
        &mut self,
        input: WorkMemoryTurnInput<'_>,
    ) -> Result<WorkMemoryTurnAppendRecord, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin work memory turn append: {error}"))?;
        let record = Self::append_work_memory_turn_tx(&tx, input)?;
        tx.commit()
            .map_err(|error| format!("cannot commit work memory turn: {error}"))?;
        Ok(record)
    }

    fn append_work_memory_turn_tx(
        tx: &rusqlite::Transaction<'_>,
        input: WorkMemoryTurnInput<'_>,
    ) -> Result<WorkMemoryTurnAppendRecord, String> {
        if !matches!(input.role, "user" | "assistant") {
            return Err("work_memory_role_invalid".to_owned());
        }
        if input.text.len() > 256 * 1024 || input.text.is_empty() {
            return Err("work_memory_turn_invalid".to_owned());
        }
        validate_provider_binding(
            input.provider,
            input.account_ref,
            input.space_ref,
            input.session_ref,
        )?;
        validate_work_memory_ref(input.provider_message_ref, 512, "provider_message_ref")?;
        let account_ref = input.account_ref.unwrap_or("");
        let space_ref = input.space_ref.unwrap_or("");
        let message_id = qualified_work_memory_message_id(
            input.continuity_id,
            input.provider,
            account_ref,
            space_ref,
            input.session_ref,
            input.provider_message_ref,
        );
        require_provider_binding(
            tx,
            input.continuity_id,
            input.provider,
            account_ref,
            space_ref,
            input.session_ref,
        )?;
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO continuity_turns (
                    continuity_id, conversation_id, message_id, role, text,
                    fingerprint, observed_at, provider, account_ref, space_ref,
                    provider_session_ref, provider_message_ref
                 ) VALUES (?1, ?5, ?7, ?8, ?9, ?10, ?11, ?2, ?3, ?4, ?5, ?6)",
                params![
                    input.continuity_id,
                    input.provider,
                    account_ref,
                    space_ref,
                    input.session_ref,
                    input.provider_message_ref,
                    message_id,
                    input.role,
                    input.text,
                    input.fingerprint,
                    input.observed_at
                ],
            )
            .map_err(|error| format!("cannot append work memory turn: {error}"))?;
        if inserted == 1 {
            tx.execute(
                "INSERT INTO continuity_memory_fts(continuity_id, source_kind, source_id, text)
                 VALUES (?1, 'turn', ?2, ?3)",
                params![input.continuity_id, message_id, input.text],
            )
            .map_err(|error| format!("cannot index work memory turn: {error}"))?;
            tx.execute(
                "UPDATE continuity_chains SET updated_at = MAX(updated_at, ?2) WHERE continuity_id = ?1",
                params![input.continuity_id, input.observed_at],
            )
            .map_err(|error| format!("cannot update work memory chain: {error}"))?;
        }
        Ok(WorkMemoryTurnAppendRecord {
            inserted: inserted == 1,
            message_id,
        })
    }

    pub fn append_work_memory_evidence(
        &mut self,
        input: WorkMemoryEvidenceInput<'_>,
    ) -> Result<WorkMemoryEvidenceAppendRecord, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin work memory evidence append: {error}"))?;
        let record = Self::append_work_memory_evidence_tx(&tx, input)?;
        tx.commit()
            .map_err(|error| format!("cannot commit work memory evidence: {error}"))?;
        Ok(record)
    }

    fn append_work_memory_evidence_tx(
        tx: &rusqlite::Transaction<'_>,
        input: WorkMemoryEvidenceInput<'_>,
    ) -> Result<WorkMemoryEvidenceAppendRecord, String> {
        validate_work_memory_ref(input.continuity_id, 160, "continuity_id")?;
        if !valid_work_memory_token(input.kind, 32)
            || input.content.is_empty()
            || input.content.len() > 256 * 1024
        {
            return Err("work_memory_evidence_invalid".to_owned());
        }
        if let Some(provider) = input.provider {
            let session_ref = input
                .session_ref
                .ok_or_else(|| "work_memory_evidence_session_required".to_owned())?;
            validate_provider_binding(provider, input.account_ref, input.space_ref, session_ref)?;
        }
        let portable_ref = input
            .portable_source
            .map(|source| validate_portable_source(source, input.content))
            .transpose()?;
        let content_sha = sha256_text(input.content);
        let identity = format!(
            "{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{:?}\0{:?}",
            input.continuity_id,
            input.kind,
            content_sha,
            input.provider.unwrap_or(""),
            input.account_ref.unwrap_or(""),
            input.space_ref.unwrap_or(""),
            input.session_ref.unwrap_or(""),
            portable_ref
                .as_ref()
                .map(|value| value.repo_id.as_str())
                .unwrap_or(""),
            portable_ref
                .as_ref()
                .map(|value| value.commit_sha.as_str())
                .unwrap_or(""),
            portable_ref
                .as_ref()
                .map(|value| value.repo_relative_path.as_str())
                .unwrap_or(""),
            portable_ref.as_ref().and_then(|value| value.line_start),
            portable_ref.as_ref().and_then(|value| value.line_end),
        );
        let evidence_id = format!("ev_{}", &sha256_text(&identity)[..32]);
        if let Some(provider) = input.provider {
            require_provider_binding(
                tx,
                input.continuity_id,
                provider,
                input.account_ref.unwrap_or(""),
                input.space_ref.unwrap_or(""),
                input.session_ref.unwrap_or(""),
            )?;
        } else {
            let exists = tx
                .query_row(
                    "SELECT 1 FROM continuity_chains WHERE continuity_id = ?1",
                    [input.continuity_id],
                    |_| Ok(()),
                )
                .optional()
                .map_err(|error| format!("cannot resolve work memory chain: {error}"))?;
            if exists.is_none() {
                return Err("work_memory_not_found".to_owned());
            }
        }
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO continuity_evidence (
                    continuity_id, evidence_id, kind, content, sha256,
                    provider, account_ref, space_ref, session_ref,
                    portable_repo_id, portable_commit_sha, portable_path,
                    portable_line_start, portable_line_end, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                params![
                    input.continuity_id,
                    evidence_id,
                    input.kind,
                    input.content,
                    content_sha,
                    input.provider,
                    input.account_ref,
                    input.space_ref,
                    input.session_ref,
                    portable_ref.as_ref().map(|value| value.repo_id.as_str()),
                    portable_ref.as_ref().map(|value| value.commit_sha.as_str()),
                    portable_ref
                        .as_ref()
                        .map(|value| value.repo_relative_path.as_str()),
                    portable_ref.as_ref().and_then(|value| value.line_start),
                    portable_ref.as_ref().and_then(|value| value.line_end),
                    input.created_at
                ],
            )
            .map_err(|error| format!("cannot append work memory evidence: {error}"))?;
        if inserted == 1 {
            tx.execute(
                "INSERT INTO continuity_memory_fts(continuity_id, source_kind, source_id, text)
                 VALUES (?1, 'evidence', ?2, ?3)",
                params![input.continuity_id, evidence_id, input.content],
            )
            .map_err(|error| format!("cannot index work memory evidence: {error}"))?;
            tx.execute(
                "UPDATE continuity_chains SET updated_at = MAX(updated_at, ?2) WHERE continuity_id = ?1",
                params![input.continuity_id, input.created_at],
            )
            .map_err(|error| format!("cannot update work memory chain: {error}"))?;
        }
        Ok(WorkMemoryEvidenceAppendRecord {
            evidence_id,
            sha256: content_sha,
            portable_ref,
        })
    }

    /// Bind a freshly created browser session into the single active Work
    /// Memory chain that already owns `work_chain_id`, so its later dispatch
    /// settlement can append the assistant turn. Never creates a chain: an
    /// unknown chain stays `work_memory_not_found`, and an ambiguous chain
    /// fails closed.
    pub fn bind_created_browser_session_work_chain(
        &mut self,
        work_chain_id: &str,
        provider: &str,
        account_ref: Option<&str>,
        space_ref: Option<&str>,
        session_ref: &str,
        bound_at: i64,
    ) -> Result<String, String> {
        if !valid_work_chain_id(work_chain_id) {
            return Err("work_memory_work_chain_id_invalid".to_owned());
        }
        validate_provider_binding(provider, account_ref, space_ref, session_ref)?;
        let mut ids = self
            .conn
            .prepare(
                "SELECT continuity_id FROM continuity_chains
                 WHERE work_chain_id = ?1 AND status = 'active'
                 ORDER BY continuity_id LIMIT 2",
            )
            .map_err(|error| format!("cannot resolve work chain: {error}"))?
            .query_map([work_chain_id], |row| row.get::<_, String>(0))
            .map_err(|error| format!("cannot query work chain: {error}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot read work chain: {error}"))?;
        let continuity_id = match ids.len() {
            0 => return Err("work_memory_not_found".to_owned()),
            1 => ids.remove(0),
            _ => return Err("work_memory_ambiguous".to_owned()),
        };
        self.conn
            .execute(
                "INSERT OR IGNORE INTO continuity_provider_bindings (
                    continuity_id, provider, account_ref, space_ref, session_ref, bound_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    continuity_id,
                    provider,
                    account_ref.unwrap_or(""),
                    space_ref.unwrap_or(""),
                    session_ref,
                    bound_at
                ],
            )
            .map_err(|error| format!("cannot persist work memory provider binding: {error}"))?;
        Ok(continuity_id)
    }

    pub fn append_browser_dispatch_work_memory_evidence(
        &mut self,
        work_chain_id: &str,
        provider: &str,
        session_ref: &str,
        content: &str,
        created_at: i64,
    ) -> Result<WorkMemoryEvidenceAppendRecord, String> {
        let (continuity_id, account_ref, space_ref) = resolve_browser_dispatch_work_memory_scope(
            &self.conn,
            work_chain_id,
            provider,
            session_ref,
        )?;
        self.append_work_memory_evidence(WorkMemoryEvidenceInput {
            continuity_id: &continuity_id,
            kind: "browser_dispatch",
            content,
            provider: Some(provider),
            account_ref: account_ref.as_deref(),
            space_ref: space_ref.as_deref(),
            session_ref: Some(session_ref),
            portable_source: None,
            created_at,
        })
    }

    /// Settle one already-applied `browser_dispatch.submit` with the exact
    /// finalized worker assistant turn.
    ///
    /// Matching is exact on provider, target session, accepted user-message ref,
    /// and expected/generation owner. No text similarity is ever consulted.
    ///
    /// When a matching Work Memory binding exists, the assistant text is
    /// persisted through Work Memory ([`Self::append_work_memory_turn`]) under
    /// the dispatch's Work Chain together with one deterministic
    /// `browser_result` evidence record. A missing optional Work Memory binding
    /// does not block dispatch settlement. The existing dispatch row stores the
    /// durable linkage so `browser_dispatch.status` can project settlement
    /// without a second result database. Replays are idempotent; a different
    /// assistant-message ref for an already-settled dispatch fails closed.
    #[allow(dead_code)] // consumer lands with the browser-adapter platform (#775)
    pub fn settle_browser_dispatch_result(
        &mut self,
        input: BrowserDispatchResultInput<'_>,
    ) -> Result<BrowserDispatchResultRecord, String> {
        self.settle_browser_dispatch_result_matching(None, input)
    }

    pub fn settle_browser_dispatch_result_for_dispatch(
        &mut self,
        dispatch_id: &str,
        input: BrowserDispatchResultInput<'_>,
    ) -> Result<BrowserDispatchResultRecord, String> {
        validate_browser_dispatch_id(dispatch_id)?;
        self.settle_browser_dispatch_result_matching(Some(dispatch_id), input)
    }

    fn settle_browser_dispatch_result_matching(
        &mut self,
        dispatch_id: Option<&str>,
        input: BrowserDispatchResultInput<'_>,
    ) -> Result<BrowserDispatchResultRecord, String> {
        validate_browser_token(input.provider, 32, "provider")?;
        validate_browser_resource_ref(input.session_ref)?;
        validate_browser_ref_text(
            input.accepted_user_message_ref,
            512,
            "accepted_user_message_ref",
        )?;
        validate_browser_ref_text(input.assistant_message_ref, 512, "assistant_message_ref")?;
        if input.expected_generation < 1 {
            return Err("browser_expected_generation_invalid".to_owned());
        }
        if input.assistant_text.is_empty() || input.assistant_text.len() > 256 * 1024 {
            return Err("browser_dispatch_result_text_invalid".to_owned());
        }
        if input.observed_at < 0 {
            return Err("browser_updated_at_invalid".to_owned());
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin browser dispatch settlement: {error}"))?;
        let dispatch = if let Some(dispatch_id) = dispatch_id {
            match read_browser_dispatch_by_ref(&tx, dispatch_id)? {
                Some(dispatch) => decode_browser_dispatch(dispatch)?,
                None => return Err("browser_dispatch_result_unmatched".to_owned()),
            }
        } else {
            match read_browser_dispatch_by_accepted_message(
                &tx,
                input.provider,
                input.session_ref,
                input.accepted_user_message_ref,
            )? {
                Some(dispatch) => decode_browser_dispatch(dispatch)?,
                None => return Err("browser_dispatch_result_unmatched".to_owned()),
            }
        };
        if dispatch.operation != "browser_dispatch.submit"
            || dispatch.provider != input.provider
            || dispatch.target_session_ref != input.session_ref
            || dispatch.accepted_user_message_ref.as_deref()
                != Some(input.accepted_user_message_ref)
            || dispatch.delivery_state != BrowserDeliveryState::Applied
            || dispatch.expected_generation != input.expected_generation
            || dispatch.generation_owner != Some(input.expected_generation)
        {
            return Err("browser_dispatch_result_unmatched".to_owned());
        }
        let session_account_ref = resolve_browser_result_session_account_lineage(
            &tx,
            &dispatch.endpoint_ref,
            &dispatch.provider,
            input.session_ref,
            dispatch.expected_generation,
        )?;
        if let Some(existing) = dispatch.result_assistant_message_ref.as_deref() {
            if existing == input.assistant_message_ref {
                return Ok(BrowserDispatchResultRecord {
                    turn_message_id: dispatch.result_turn_message_id.clone().unwrap_or_default(),
                    evidence_id: dispatch.result_evidence_id.clone().unwrap_or_default(),
                    dispatch,
                    replayed: true,
                });
            }
            return Err("browser_dispatch_result_conflict".to_owned());
        }

        let (turn_message_id, evidence_id) =
            if let Some(work_chain_id) = dispatch.work_chain_id.as_deref() {
                let work_memory_scope = match resolve_browser_dispatch_work_memory_scope(
                    &tx,
                    work_chain_id,
                    input.provider,
                    input.session_ref,
                ) {
                    Ok(scope) => Some(scope),
                    Err(error)
                        if matches!(
                            error.as_str(),
                            "work_memory_not_found" | "work_memory_provider_binding_missing"
                        ) =>
                    {
                        None
                    }
                    Err(error) => return Err(error),
                };

                if let Some((continuity_id, account_ref, space_ref)) = work_memory_scope {
                    if let Some(bound_account_ref) = account_ref.as_deref()
                        && bound_account_ref != session_account_ref.as_str()
                    {
                        return Err("browser_dispatch_result_account_mismatch".to_owned());
                    }
                    let turn = Self::append_work_memory_turn_tx(
                        &tx,
                        WorkMemoryTurnInput {
                            continuity_id: &continuity_id,
                            provider: input.provider,
                            account_ref: account_ref.as_deref(),
                            space_ref: space_ref.as_deref(),
                            session_ref: input.session_ref,
                            provider_message_ref: input.assistant_message_ref,
                            role: "assistant",
                            text: input.assistant_text,
                            fingerprint: None,
                            observed_at: input.observed_at,
                        },
                    )?;
                    let turn_message_id = turn.message_id;

                    let content = serde_json::json!({
                        "schema": "herdr.browser_result_evidence/v1",
                        "dispatch_id": dispatch.dispatch_id,
                        "provider": dispatch.provider,
                        "session_ref": dispatch.target_session_ref,
                        "expected_generation": dispatch.expected_generation,
                        "generation_owner": dispatch.generation_owner,
                        "accepted_user_message_ref": input.accepted_user_message_ref,
                        "assistant_message_ref": input.assistant_message_ref,
                        "turn_message_id": turn_message_id,
                        "work_chain_id": work_chain_id,
                        "lane_id": dispatch.lane_id,
                    })
                    .to_string();
                    let evidence = Self::append_work_memory_evidence_tx(
                        &tx,
                        WorkMemoryEvidenceInput {
                            continuity_id: &continuity_id,
                            kind: "browser_result",
                            content: &content,
                            provider: Some(input.provider),
                            account_ref: account_ref.as_deref(),
                            space_ref: space_ref.as_deref(),
                            session_ref: Some(input.session_ref),
                            portable_source: None,
                            created_at: input.observed_at,
                        },
                    )?;
                    (Some(turn_message_id), Some(evidence.evidence_id))
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            };

        let changed = tx
            .execute(
                "UPDATE browser_dispatches
                 SET result_assistant_message_ref = ?2, result_turn_message_id = ?3,
                     result_evidence_id = ?4, result_settled_at = ?5,
                     updated_at = MAX(updated_at, ?5)
                 WHERE dispatch_id = ?1 AND result_assistant_message_ref IS NULL AND delivery_state = 'applied'",
                params![
                    dispatch.dispatch_id,
                    input.assistant_message_ref,
                    turn_message_id.as_deref(),
                    evidence_id.as_deref(),
                    input.observed_at
                ],
            )
            .map_err(|error| format!("cannot settle browser dispatch result: {error}"))?;
        if changed != 1 {
            return Err("browser_dispatch_result_unmatched".to_owned());
        }
        let settled = read_browser_dispatch_by_ref(&tx, &dispatch.dispatch_id)?
            .ok_or_else(|| "browser_dispatch_not_found".to_owned())
            .and_then(decode_browser_dispatch)?;
        tx.commit()
            .map_err(|error| format!("cannot commit browser dispatch settlement: {error}"))?;
        Ok(BrowserDispatchResultRecord {
            dispatch: settled,
            turn_message_id: turn_message_id.unwrap_or_default(),
            evidence_id: evidence_id.unwrap_or_default(),
            replayed: false,
        })
    }

    pub fn browser_dispatch_result_answer(
        &self,
        dispatch: &BrowserDispatchRecord,
    ) -> Result<Option<String>, String> {
        if dispatch.operation != "browser_dispatch.submit"
            || dispatch.delivery_state != BrowserDeliveryState::Applied
        {
            return Ok(None);
        }
        let (
            Some(assistant_message_ref),
            Some(_settled_at),
            Some(work_chain_id),
            Some(evidence_id),
            Some(turn_message_id),
        ) = (
            dispatch.result_assistant_message_ref.as_deref(),
            dispatch.result_settled_at,
            dispatch.work_chain_id.as_deref(),
            dispatch.result_evidence_id.as_deref(),
            dispatch.result_turn_message_id.as_deref(),
        )
        else {
            return Ok(None);
        };

        if !valid_work_chain_id(work_chain_id) {
            return Ok(None);
        }
        let mut continuity_ids = self
            .conn
            .prepare(BROWSER_DISPATCH_ANSWER_SCOPE_SQL)
            .map_err(|error| format!("cannot prepare browser dispatch answer scope: {error}"))?
            .query_map(
                params![
                    dispatch.provider,
                    dispatch.target_session_ref,
                    work_chain_id
                ],
                |row| row.get::<_, String>(0),
            )
            .map_err(|error| format!("cannot query browser dispatch answer scope: {error}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot decode browser dispatch answer scope: {error}"))?;
        if continuity_ids.len() != 1 {
            return Ok(None);
        }
        let continuity_id = continuity_ids.remove(0);
        let has_ambiguous_sibling: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM continuity_chains
                     WHERE work_chain_id = ?1
                       AND status = 'active'
                       AND continuity_id <> ?2
                 )",
                params![work_chain_id, continuity_id],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|error| {
                format!("cannot check browser dispatch work chain ambiguity: {error}")
            })?
            != 0;
        if has_ambiguous_sibling {
            return Ok(None);
        }

        self.conn
            .query_row(
                "SELECT t.text
                 FROM continuity_evidence e
                 JOIN continuity_turns t
                   ON t.continuity_id = ?1
                 WHERE e.continuity_id = ?1
                   AND e.evidence_id = ?2
                   AND e.kind = 'browser_result'
                   AND e.provider = ?3
                   AND e.session_ref = ?4
                   AND t.message_id = ?5
                   AND t.role = 'assistant'
                   AND t.provider = ?3
                   AND t.provider_session_ref = ?4
                   AND t.provider_message_ref = ?6",
                params![
                    continuity_id,
                    evidence_id,
                    dispatch.provider,
                    dispatch.target_session_ref,
                    turn_message_id,
                    assistant_message_ref
                ],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| format!("cannot read browser result answer: {error}"))
    }

    pub fn put_work_memory_checkpoint(
        &mut self,
        input: WorkMemoryCheckpointInput<'_>,
    ) -> Result<WorkMemoryCheckpointRecord, String> {
        validate_work_memory_ref(input.continuity_id, 160, "continuity_id")?;
        if input.expected_checkpoint_revision < 0
            || input.summary.is_empty()
            || input.summary.len() > 8 * 1024
            || input.checkpoint_json.is_empty()
            || input.checkpoint_json.len() > 64 * 1024
            || !matches!(
                serde_json::from_str::<serde_json::Value>(input.checkpoint_json),
                Ok(serde_json::Value::Object(_))
            )
            || input.through_message_id.is_none() && input.through_evidence_id.is_none()
        {
            return Err("work_memory_checkpoint_invalid".to_owned());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin work memory checkpoint: {error}"))?;
        let current = tx
            .query_row(
                "SELECT checkpoint_revision FROM continuity_chains
                 WHERE continuity_id = ?1 AND project_ref IS NOT NULL
                   AND repo_id IS NOT NULL AND work_chain_id IS NOT NULL",
                [input.continuity_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(|error| format!("cannot read work memory checkpoint revision: {error}"))?
            .ok_or_else(|| "work_memory_not_found".to_owned())?;
        if current != input.expected_checkpoint_revision {
            return Err(format!(
                "work_memory_checkpoint_revision_conflict:{current}"
            ));
        }
        if let Some(message_id) = input.through_message_id {
            validate_work_memory_ref(message_id, 128, "through_message_id")?;
            let exists = tx
                .query_row(
                    "SELECT 1 FROM continuity_turns
                     WHERE continuity_id = ?1 AND message_id = ?2",
                    params![input.continuity_id, message_id],
                    |_| Ok(()),
                )
                .optional()
                .map_err(|error| format!("cannot verify work memory checkpoint turn: {error}"))?;
            if exists.is_none() {
                return Err("work_memory_checkpoint_turn_not_found".to_owned());
            }
        }
        if let Some(evidence_id) = input.through_evidence_id {
            if !valid_local_evidence_id(evidence_id) {
                return Err("work_memory_checkpoint_evidence_invalid".to_owned());
            }
            let exists = tx
                .query_row(
                    "SELECT 1 FROM continuity_evidence
                     WHERE continuity_id = ?1 AND evidence_id = ?2",
                    params![input.continuity_id, evidence_id],
                    |_| Ok(()),
                )
                .optional()
                .map_err(|error| {
                    format!("cannot verify work memory checkpoint evidence: {error}")
                })?;
            if exists.is_none() {
                return Err("work_memory_checkpoint_evidence_not_found".to_owned());
            }
        }
        let revision = current + 1;
        let checkpoint_id = format!("wmcp:{revision}");
        let checkpoint_sha256 = sha256_text(input.checkpoint_json);
        tx.execute(
            "INSERT INTO continuity_checkpoints (
                continuity_id, checkpoint_id, through_message_id, summary,
                anchors_json, created_at, checkpoint_revision, checkpoint_json,
                checkpoint_sha256, verified, through_evidence_id
             ) VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, ?8, 1, ?9)",
            params![
                input.continuity_id,
                checkpoint_id,
                input.through_message_id,
                input.summary,
                input.created_at,
                revision,
                input.checkpoint_json,
                checkpoint_sha256,
                input.through_evidence_id
            ],
        )
        .map_err(|error| format!("cannot write work memory checkpoint: {error}"))?;
        tx.execute(
            "UPDATE continuity_chains SET checkpoint_revision = ?2,
                updated_at = MAX(updated_at, ?3) WHERE continuity_id = ?1",
            params![input.continuity_id, revision, input.created_at],
        )
        .map_err(|error| format!("cannot advance work memory checkpoint: {error}"))?;
        tx.commit()
            .map_err(|error| format!("cannot commit work memory checkpoint: {error}"))?;
        Ok(WorkMemoryCheckpointRecord {
            revision,
            summary: input.summary.to_owned(),
            checkpoint_json: input.checkpoint_json.to_owned(),
            sha256: checkpoint_sha256,
            through_message_id: input.through_message_id.map(str::to_owned),
            through_evidence_id: input.through_evidence_id.map(str::to_owned),
            created_at: input.created_at,
        })
    }

    pub fn work_memory_resume_by_partition(
        &self,
        project_ref: &str,
        repo_id: &str,
        work_chain_id: &str,
        max_turns: usize,
    ) -> Result<Option<WorkMemoryResumeRecord>, String> {
        validate_work_memory_partition_identity(project_ref, repo_id, work_chain_id)?;
        let continuity_id = self
            .conn
            .query_row(
                "SELECT continuity_id FROM continuity_chains
                 WHERE project_ref = ?1 AND repo_id = ?2 AND work_chain_id = ?3
                   AND status = 'active'",
                params![project_ref, repo_id, work_chain_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| format!("cannot resolve work memory partition: {error}"))?;
        match continuity_id {
            Some(continuity_id) => self.work_memory_resume(&continuity_id, max_turns),
            None => Ok(None),
        }
    }

    pub fn work_memory_resume(
        &self,
        continuity_id: &str,
        max_turns: usize,
    ) -> Result<Option<WorkMemoryResumeRecord>, String> {
        let chain = self
            .conn
            .query_row(
                "SELECT project_ref, repo_id, work_chain_id, checkpoint_revision,
                        retention_policy, updated_at
                 FROM continuity_chains WHERE continuity_id = ?1 AND status = 'active'",
                [continuity_id],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, i64>(5)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| format!("cannot read work memory chain: {error}"))?;
        let Some((
            project_ref,
            repo_id,
            work_chain_id,
            checkpoint_revision,
            retention_policy,
            updated_at,
        )) = chain
        else {
            return Ok(None);
        };
        let (Some(project_ref), Some(repo_id), Some(work_chain_id)) =
            (project_ref, repo_id, work_chain_id)
        else {
            return Err("work_memory_partition_unbound".to_owned());
        };
        let checkpoint = self
            .conn
            .query_row(
                "SELECT checkpoint_revision, summary, checkpoint_json,
                        checkpoint_sha256, through_message_id, through_evidence_id, created_at
                 FROM continuity_checkpoints
                 WHERE continuity_id = ?1 AND verified = 1 AND checkpoint_revision > 0
                 ORDER BY checkpoint_revision DESC LIMIT 1",
                [continuity_id],
                |row| {
                    Ok(WorkMemoryCheckpointRecord {
                        revision: row.get(0)?,
                        summary: row.get(1)?,
                        checkpoint_json: row
                            .get::<_, Option<String>>(2)?
                            .unwrap_or_else(|| "{}".to_owned()),
                        sha256: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                        through_message_id: row.get(4)?,
                        through_evidence_id: row.get(5)?,
                        created_at: row.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(|error| format!("cannot read work memory checkpoint: {error}"))?;
        if checkpoint_revision > 0 {
            let Some(checkpoint) = checkpoint.as_ref() else {
                return Err("work_memory_checkpoint_missing".to_owned());
            };
            if checkpoint.revision != checkpoint_revision
                || sha256_text(&checkpoint.checkpoint_json) != checkpoint.sha256
                || !matches!(
                    serde_json::from_str::<serde_json::Value>(&checkpoint.checkpoint_json),
                    Ok(serde_json::Value::Object(_))
                )
            {
                return Err("work_memory_checkpoint_corrupt".to_owned());
            }
        }
        let requested_turns = max_turns.clamp(1, 64);
        let limit = i64::try_from(requested_turns.saturating_add(1)).unwrap_or(65);
        let mut turn_stmt = self
            .conn
            .prepare(
                "SELECT provider, account_ref, space_ref,
                        CASE WHEN provider_session_ref <> '' THEN provider_session_ref ELSE conversation_id END,
                        COALESCE(provider_message_ref, message_id), role, text, observed_at
                 FROM continuity_turns WHERE continuity_id = ?1
                 ORDER BY observed_at DESC LIMIT ?2",
            )
            .map_err(|error| format!("cannot prepare work memory turns: {error}"))?;
        let rows = turn_stmt
            .query_map(params![continuity_id, limit], |row| {
                Ok(WorkMemoryTurnRecord {
                    provider: row.get(0)?,
                    account_ref: row.get(1)?,
                    space_ref: row.get(2)?,
                    session_ref: row.get(3)?,
                    provider_message_ref: row.get(4)?,
                    role: row.get(5)?,
                    text: row.get(6)?,
                    observed_at: row.get(7)?,
                })
            })
            .map_err(|error| format!("cannot query work memory turns: {error}"))?;
        let mut turns = rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot decode work memory turn: {error}"))?;
        let mut turns_truncated = turns.len() > requested_turns;
        if turns_truncated {
            turns.truncate(requested_turns);
        }
        turns.reverse();
        let mut turn_bytes = turns.iter().map(|turn| turn.text.len()).sum::<usize>();
        while turns.len() > 1 && turn_bytes > 64 * 1024 {
            turns_truncated = true;
            turn_bytes = turn_bytes.saturating_sub(turns[0].text.len());
            turns.remove(0);
        }
        let mut evidence_stmt = self
            .conn
            .prepare(
                "SELECT evidence_id, kind, content, sha256, provider, session_ref,
                        portable_repo_id, portable_commit_sha, portable_path,
                        portable_line_start, portable_line_end, created_at
                 FROM continuity_evidence WHERE continuity_id = ?1
                 ORDER BY created_at DESC LIMIT 25",
            )
            .map_err(|error| format!("cannot prepare work memory evidence: {error}"))?;
        let evidence_rows = evidence_stmt
            .query_map([continuity_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<i64>>(9)?,
                    row.get::<_, Option<i64>>(10)?,
                    row.get::<_, i64>(11)?,
                ))
            })
            .map_err(|error| format!("cannot query work memory evidence: {error}"))?;
        let mut raw_evidence = evidence_rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot decode work memory evidence: {error}"))?;
        let mut evidence_truncated = raw_evidence.len() > 24;
        if evidence_truncated {
            raw_evidence.truncate(24);
        }
        let mut evidence = Vec::with_capacity(raw_evidence.len());
        for (
            evidence_id,
            kind,
            content,
            sha256,
            provider,
            session_ref,
            portable_repo_id,
            portable_commit_sha,
            portable_path,
            portable_line_start,
            portable_line_end,
            created_at,
        ) in raw_evidence
        {
            let portable_ref = normalize_stored_portable_ref(
                portable_repo_id,
                portable_commit_sha,
                portable_path,
                portable_line_start,
                portable_line_end,
                &sha256,
            )?;
            evidence.push(WorkMemoryEvidenceRecord {
                evidence_id,
                kind,
                content,
                sha256,
                provider,
                session_ref,
                portable_ref,
                created_at,
            });
        }
        evidence.reverse();
        let mut evidence_bytes = evidence
            .iter()
            .map(|item| item.content.len())
            .sum::<usize>();
        while evidence.len() > 1 && evidence_bytes > 64 * 1024 {
            evidence_truncated = true;
            evidence_bytes = evidence_bytes.saturating_sub(evidence[0].content.len());
            evidence.remove(0);
        }
        let evidence_refs = evidence
            .iter()
            .filter_map(|item| item.portable_ref.clone())
            .collect();
        Ok(Some(WorkMemoryResumeRecord {
            continuity_id: continuity_id.to_owned(),
            project_ref,
            repo_id,
            work_chain_id,
            checkpoint_revision,
            retention_policy,
            checkpoint,
            turns,
            turns_truncated,
            evidence,
            evidence_truncated,
            evidence_refs,
            updated_at,
        }))
    }

    #[allow(dead_code)] // consumer lands with the browser-adapter platform (#775)
    pub fn work_memory_search(
        &self,
        project_ref: &str,
        repo_id: &str,
        work_chain_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<WorkMemorySearchHit>, String> {
        validate_work_memory_partition_identity(project_ref, repo_id, work_chain_id)?;
        let query = work_memory_fts_query(query)?;
        let continuity_id = self
            .conn
            .query_row(
                "SELECT continuity_id FROM continuity_chains
                 WHERE project_ref = ?1 AND repo_id = ?2 AND work_chain_id = ?3
                   AND status = 'active'",
                params![project_ref, repo_id, work_chain_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| format!("cannot resolve work memory partition: {error}"))?;
        let Some(continuity_id) = continuity_id else {
            return Ok(Vec::new());
        };
        let limit = i64::try_from(limit.clamp(1, 20)).unwrap_or(20);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT source_kind, source_id,
                        snippet(continuity_memory_fts, 3, '', '', '…', 24)
                 FROM continuity_memory_fts
                 WHERE continuity_memory_fts MATCH ?1 AND continuity_id = ?2
                 ORDER BY rank
                 LIMIT ?3",
            )
            .map_err(|error| format!("cannot prepare work memory search: {error}"))?;
        let rows = stmt
            .query_map(params![query, continuity_id, limit], |row| {
                Ok(WorkMemorySearchHit {
                    source_kind: row.get(0)?,
                    source_id: row.get(1)?,
                    excerpt: row.get(2)?,
                })
            })
            .map_err(|error| format!("cannot query work memory search: {error}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot decode work memory search: {error}"))
    }

    pub fn work_memory_search_page(
        &self,
        project_ref: &str,
        repo_id: &str,
        work_chain_id: &str,
        query: &str,
        options: WorkMemorySearchPageOptions<'_>,
    ) -> Result<Option<WorkMemorySearchPage>, String> {
        validate_work_memory_partition_identity(project_ref, repo_id, work_chain_id)?;
        let query = work_memory_fts_query(query)?;
        let partition = self
            .conn
            .query_row(
                "SELECT continuity_id, checkpoint_revision FROM continuity_chains
                 WHERE project_ref = ?1 AND repo_id = ?2 AND work_chain_id = ?3
                   AND status = 'active'",
                params![project_ref, repo_id, work_chain_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()
            .map_err(|error| format!("cannot resolve work memory partition: {error}"))?;
        let Some((continuity_id, current_checkpoint_revision)) = partition else {
            return Ok(None);
        };

        let current_max_fts_rowid = self
            .conn
            .query_row(
                "SELECT COALESCE(MAX(rowid), 0) FROM continuity_memory_fts
                 WHERE continuity_id = ?1",
                [&continuity_id],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|error| format!("cannot read work memory search boundary: {error}"))?;

        let boundary = match options.expected_boundary {
            Some(boundary) => {
                if boundary.continuity_id != continuity_id {
                    return Err("work_memory_cursor_partition_mismatch".to_owned());
                }
                if boundary.max_fts_rowid < 0 || current_max_fts_rowid < boundary.max_fts_rowid {
                    return Err("work_memory_cursor_boundary_unavailable".to_owned());
                }
                if boundary.checkpoint_revision > 0 {
                    let checkpoint_exists = self
                        .conn
                        .query_row(
                            "SELECT 1 FROM continuity_checkpoints
                             WHERE continuity_id = ?1 AND checkpoint_revision = ?2
                               AND verified = 1",
                            params![continuity_id, boundary.checkpoint_revision],
                            |_| Ok(()),
                        )
                        .optional()
                        .map_err(|error| {
                            format!("cannot validate work memory cursor checkpoint: {error}")
                        })?;
                    if checkpoint_exists.is_none() {
                        return Err("work_memory_cursor_boundary_unavailable".to_owned());
                    }
                }
                if let Some(evidence_id) = boundary.through_evidence_id.as_deref() {
                    let evidence_exists = self
                        .conn
                        .query_row(
                            "SELECT 1 FROM continuity_memory_fts
                             WHERE continuity_id = ?1 AND source_kind = 'evidence'
                               AND source_id = ?2 AND rowid <= ?3",
                            params![continuity_id, evidence_id, boundary.max_fts_rowid],
                            |_| Ok(()),
                        )
                        .optional()
                        .map_err(|error| {
                            format!("cannot validate work memory cursor evidence: {error}")
                        })?;
                    if evidence_exists.is_none() {
                        return Err("work_memory_cursor_boundary_unavailable".to_owned());
                    }
                }
                boundary.clone()
            }
            None => {
                let through_evidence_id = self
                    .conn
                    .query_row(
                        "SELECT source_id FROM continuity_memory_fts
                         WHERE continuity_id = ?1 AND source_kind = 'evidence'
                           AND rowid <= ?2
                         ORDER BY rowid DESC LIMIT 1",
                        params![continuity_id, current_max_fts_rowid],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|error| {
                        format!("cannot read work memory evidence boundary: {error}")
                    })?;
                WorkMemorySearchBoundary {
                    continuity_id: continuity_id.clone(),
                    checkpoint_revision: current_checkpoint_revision,
                    through_evidence_id,
                    max_fts_rowid: current_max_fts_rowid,
                }
            }
        };

        let limit = options.limit.clamp(1, 20);
        let sql_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(21);
        let sql_offset =
            i64::try_from(options.offset).map_err(|_| "work_memory_cursor_invalid".to_owned())?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT source_kind, source_id,
                        snippet(continuity_memory_fts, 3, '', '', '…', 24)
                 FROM continuity_memory_fts
                 WHERE continuity_memory_fts MATCH ?1 AND continuity_id = ?2
                   AND rowid <= ?3
                 ORDER BY rowid DESC
                 LIMIT ?4 OFFSET ?5",
            )
            .map_err(|error| format!("cannot prepare stable work memory search: {error}"))?;
        let rows = stmt
            .query_map(
                params![
                    query,
                    continuity_id,
                    boundary.max_fts_rowid,
                    sql_limit,
                    sql_offset
                ],
                |row| {
                    Ok(WorkMemorySearchHit {
                        source_kind: row.get(0)?,
                        source_id: row.get(1)?,
                        excerpt: row.get(2)?,
                    })
                },
            )
            .map_err(|error| format!("cannot query stable work memory search: {error}"))?;
        let mut hits = rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot decode stable work memory search: {error}"))?;
        let has_more = hits.len() > limit;
        if has_more {
            hits.truncate(limit);
        }

        let has_portable_source_claims = self
            .conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1
                    FROM continuity_memory_fts AS f
                    JOIN continuity_evidence AS e
                      ON e.continuity_id = f.continuity_id
                     AND e.evidence_id = f.source_id
                    WHERE continuity_memory_fts MATCH ?1
                      AND f.continuity_id = ?2
                      AND f.source_kind = 'evidence'
                      AND f.rowid <= ?3
                      AND e.portable_repo_id IS NOT NULL
                      AND e.portable_commit_sha IS NOT NULL
                      AND e.portable_path IS NOT NULL
                 )",
                params![query, continuity_id, boundary.max_fts_rowid],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|error| format!("cannot inspect work memory source coverage: {error}"))?
            != 0;

        Ok(Some(WorkMemorySearchPage {
            next_offset: options.offset.saturating_add(hits.len()),
            hits,
            boundary,
            has_more,
            has_portable_source_claims,
        }))
    }

    pub fn register_browser_endpoint(
        &mut self,
        input: BrowserEndpointRegistrationInput<'_>,
    ) -> Result<BrowserEndpointRecord, String> {
        validate_browser_device_id(input.device_id)?;
        validate_browser_profile_seed(input.profile_seed)?;
        validate_browser_token(input.browser_family, 32, "browser_family")?;
        validate_browser_ref_text(input.extension_version, 64, "extension_version")?;
        if input.observed_at < 0 {
            return Err("browser_observed_at_invalid".to_owned());
        }
        let endpoint_ref = browser_opaque_ref(
            "bep_",
            &["browser-endpoint-v1", input.device_id, input.profile_seed],
        );
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin browser endpoint transaction: {error}"))?;
        let existing = tx
            .query_row(
                "SELECT device_id, browser_family FROM browser_endpoints WHERE endpoint_ref = ?1",
                params![endpoint_ref],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|error| format!("cannot inspect browser endpoint identity: {error}"))?;
        if let Some((device_id, _browser_family)) = existing {
            if device_id != input.device_id {
                return Err("browser_endpoint_identity_conflict".to_owned());
            }
            // Registration observes identity, never grants legacy WebChat consent.
            // Preserve both explicit deny and allow for schema-15 epoch-4 rollback.
            tx.execute(
                "UPDATE browser_endpoints
                 SET browser_family = ?2,
                     extension_version = ?3,
                     last_observed_at = MAX(last_observed_at, ?4)
                 WHERE endpoint_ref = ?1",
                params![
                    endpoint_ref,
                    input.browser_family,
                    input.extension_version,
                    input.observed_at,
                ],
            )
            .map_err(|error| format!("cannot update browser endpoint: {error}"))?;
        } else {
            // Explicit 0 preserves epoch-4 deny regardless of whether the
            // installed table's historical migration default is 0 or 1.
            tx.execute(
                "INSERT INTO browser_endpoints(
                    endpoint_ref, device_id, browser_family, extension_version,
                    webchat_control_allowed, tool_bridge_allowed,
                    tool_bridge_mutation_allowed, consent_revision,
                    first_observed_at, last_observed_at
                 ) VALUES (?1, ?2, ?3, ?4, 0, 0, 0, 0, ?5, ?5)",
                params![
                    endpoint_ref,
                    input.device_id,
                    input.browser_family,
                    input.extension_version,
                    input.observed_at,
                ],
            )
            .map_err(|error| format!("cannot insert browser endpoint: {error}"))?;
        }
        tx.commit()
            .map_err(|error| format!("cannot commit browser endpoint: {error}"))?;
        self.browser_endpoint(&endpoint_ref)?
            .ok_or_else(|| "browser_endpoint_not_found".to_owned())
    }

    pub fn set_browser_endpoint_consent(
        &mut self,
        input: BrowserEndpointConsentInput<'_>,
    ) -> Result<BrowserEndpointRecord, String> {
        validate_browser_endpoint_ref(input.endpoint_ref)?;
        if input.expected_revision < 0 {
            return Err("browser_consent_expected_revision_invalid".to_owned());
        }
        if input.tool_bridge_mutation_allowed && !input.tool_bridge_allowed {
            return Err("browser_consent_hierarchy_invalid".to_owned());
        }
        if input.observed_at < 0 {
            return Err("browser_observed_at_invalid".to_owned());
        }
        // The WebChat switch was retired in 1.1. Its compatibility payload field
        // is not a user grant: Tool Bridge changes must preserve the epoch-4 flag.
        let changed = self
            .conn
            .execute(
                "UPDATE browser_endpoints
                 SET tool_bridge_allowed = ?2,
                     tool_bridge_mutation_allowed = ?3,
                     consent_revision = consent_revision + 1,
                     last_observed_at = MAX(last_observed_at, ?4)
                 WHERE endpoint_ref = ?1 AND consent_revision = ?5",
                params![
                    input.endpoint_ref,
                    i64::from(input.tool_bridge_allowed),
                    i64::from(input.tool_bridge_mutation_allowed),
                    input.observed_at,
                    input.expected_revision,
                ],
            )
            .map_err(|error| format!("cannot update browser endpoint consent: {error}"))?;
        if changed == 0 {
            if self.browser_endpoint(input.endpoint_ref)?.is_none() {
                return Err("browser_endpoint_not_found".to_owned());
            }
            return Err("browser_consent_cas_conflict".to_owned());
        }
        self.browser_endpoint(input.endpoint_ref)?
            .ok_or_else(|| "browser_endpoint_not_found".to_owned())
    }

    pub fn browser_endpoint(
        &self,
        endpoint_ref: &str,
    ) -> Result<Option<BrowserEndpointRecord>, String> {
        validate_browser_endpoint_ref(endpoint_ref)?;
        self.conn
            .query_row(
                "SELECT endpoint_ref, device_id, browser_family, extension_version,
                        webchat_control_allowed, tool_bridge_allowed,
                        tool_bridge_mutation_allowed, consent_revision, first_observed_at, last_observed_at
                 FROM browser_endpoints WHERE endpoint_ref = ?1",
                params![endpoint_ref],
                decode_browser_endpoint,
            )
            .optional()
            .map_err(|error| format!("cannot inspect browser endpoint: {error}"))
    }

    pub fn browser_endpoints(&self, limit: usize) -> Result<Vec<BrowserEndpointRecord>, String> {
        let limit = i64::try_from(limit.clamp(1, 64)).unwrap_or(64);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT endpoint_ref, device_id, browser_family, extension_version,
                        webchat_control_allowed, tool_bridge_allowed,
                        tool_bridge_mutation_allowed, consent_revision, first_observed_at, last_observed_at
                 FROM browser_endpoints
                 ORDER BY last_observed_at DESC, endpoint_ref
                 LIMIT ?1",
            )
            .map_err(|error| format!("cannot prepare browser endpoint list: {error}"))?;
        let rows = stmt
            .query_map(params![limit], decode_browser_endpoint)
            .map_err(|error| format!("cannot list browser endpoints: {error}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot decode browser endpoints: {error}"))
    }

    pub fn observe_browser_provider(
        &mut self,
        input: BrowserProviderObservationInput<'_>,
    ) -> Result<BrowserProviderStateRecord, String> {
        validate_browser_endpoint_ref(input.endpoint_ref)?;
        validate_browser_token(input.provider, 32, "provider")?;
        if input.adapter_protocol_version < 1 {
            return Err("browser_adapter_protocol_version_invalid".to_owned());
        }
        if input.observation_generation < 1 {
            return Err("browser_observation_generation_invalid".to_owned());
        }
        if input.observed_at < 0 {
            return Err("browser_observed_at_invalid".to_owned());
        }
        let capabilities_json = normalize_browser_capabilities(input.capabilities_json)?;
        if self.browser_endpoint(input.endpoint_ref)?.is_none() {
            return Err("browser_endpoint_not_found".to_owned());
        }
        let existing = self
            .conn
            .query_row(
                "SELECT adapter_protocol_version, observation_generation, capabilities_json, observed_at
                 FROM browser_provider_state WHERE endpoint_ref = ?1 AND provider = ?2",
                params![input.endpoint_ref, input.provider],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| format!("cannot inspect browser provider state: {error}"))?;
        if let Some((protocol, generation, current_capabilities, observed_at)) = existing {
            if input.observation_generation < generation
                || input.observation_generation == generation
                    && (input.adapter_protocol_version != protocol
                        || capabilities_json != current_capabilities)
            {
                return Err("stale_capability_generation".to_owned());
            }
            if input.observation_generation == generation {
                return Ok(BrowserProviderStateRecord {
                    endpoint_ref: input.endpoint_ref.to_owned(),
                    provider: input.provider.to_owned(),
                    adapter_protocol_version: protocol,
                    observation_generation: generation,
                    capabilities_json: current_capabilities,
                    observed_at,
                });
            }
        }
        self.conn
            .execute(
                "INSERT INTO browser_provider_state(
                    endpoint_ref, provider, adapter_protocol_version,
                    observation_generation, capabilities_json, observed_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(endpoint_ref, provider) DO UPDATE SET
                    adapter_protocol_version = excluded.adapter_protocol_version,
                    observation_generation = excluded.observation_generation,
                    capabilities_json = excluded.capabilities_json,
                    observed_at = excluded.observed_at",
                params![
                    input.endpoint_ref,
                    input.provider,
                    input.adapter_protocol_version,
                    input.observation_generation,
                    capabilities_json,
                    input.observed_at,
                ],
            )
            .map_err(|error| format!("cannot store browser provider state: {error}"))?;
        self.browser_provider_state(input.endpoint_ref, input.provider)?
            .ok_or_else(|| "browser_provider_state_not_found".to_owned())
    }

    pub fn browser_provider_state(
        &self,
        endpoint_ref: &str,
        provider: &str,
    ) -> Result<Option<BrowserProviderStateRecord>, String> {
        validate_browser_endpoint_ref(endpoint_ref)?;
        validate_browser_token(provider, 32, "provider")?;
        self.conn
            .query_row(
                "SELECT endpoint_ref, provider, adapter_protocol_version,
                        observation_generation, capabilities_json, observed_at
                 FROM browser_provider_state WHERE endpoint_ref = ?1 AND provider = ?2",
                params![endpoint_ref, provider],
                decode_browser_provider_state,
            )
            .optional()
            .map_err(|error| format!("cannot inspect browser provider state: {error}"))
    }

    pub fn browser_provider_states(
        &self,
        endpoint_ref: &str,
    ) -> Result<Vec<BrowserProviderStateRecord>, String> {
        validate_browser_endpoint_ref(endpoint_ref)?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT endpoint_ref, provider, adapter_protocol_version,
                        observation_generation, capabilities_json, observed_at
                 FROM browser_provider_state WHERE endpoint_ref = ?1 ORDER BY provider",
            )
            .map_err(|error| format!("cannot prepare browser provider list: {error}"))?;
        let rows = stmt
            .query_map(params![endpoint_ref], decode_browser_provider_state)
            .map_err(|error| format!("cannot list browser provider states: {error}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot decode browser provider states: {error}"))
    }

    pub fn observe_browser_resource(
        &mut self,
        input: BrowserResourceObservationInput<'_>,
    ) -> Result<BrowserResourceRecord, String> {
        validate_browser_endpoint_ref(input.endpoint_ref)?;
        validate_browser_token(input.provider, 32, "provider")?;
        validate_browser_resource_kind(input.kind)?;
        if input.observation_generation < 1 {
            return Err("browser_observation_generation_invalid".to_owned());
        }
        if input.observed_at < 0 {
            return Err("browser_observed_at_invalid".to_owned());
        }
        validate_browser_native_identity(input.native_identity)?;
        if let Some(label) = input.display_label {
            validate_browser_ref_text(label, 256, "display_label")?;
        }
        let provider_state = self
            .browser_provider_state(input.endpoint_ref, input.provider)?
            .ok_or_else(|| "browser_capability_unknown".to_owned())?;
        if provider_state.observation_generation != input.observation_generation {
            return Err("stale_capability_generation".to_owned());
        }
        let parent_ref = input.parent_ref.unwrap_or("");
        validate_browser_resource_parent(
            &self.conn,
            input.endpoint_ref,
            input.provider,
            input.kind,
            parent_ref,
            input.observation_generation,
        )?;
        let native_identity_sha256 = sha256_text(input.native_identity);
        let resource_ref = browser_opaque_ref(
            "br_",
            &[
                "browser-resource-v1",
                input.endpoint_ref,
                input.provider,
                input.kind,
                parent_ref,
                input.native_identity,
            ],
        );
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin browser resource transaction: {error}"))?;
        let existing_ref = tx
            .query_row(
                "SELECT resource_ref FROM browser_resources
                 WHERE endpoint_ref = ?1 AND provider = ?2 AND kind = ?3
                   AND parent_ref = ?4 AND native_identity_sha256 = ?5",
                params![
                    input.endpoint_ref,
                    input.provider,
                    input.kind,
                    parent_ref,
                    native_identity_sha256,
                ],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| format!("cannot inspect browser resource identity: {error}"))?;
        if let Some(existing_ref) = existing_ref {
            if existing_ref != resource_ref {
                return Err("browser_resource_identity_conflict".to_owned());
            }
            tx.execute(
                "UPDATE browser_resources
                 SET display_label = COALESCE(?2, display_label),
                     observation_generation = ?3,
                     last_observed_at = MAX(last_observed_at, ?4)
                 WHERE resource_ref = ?1",
                params![
                    resource_ref,
                    input.display_label,
                    input.observation_generation,
                    input.observed_at,
                ],
            )
            .map_err(|error| format!("cannot update browser resource: {error}"))?;
        } else {
            tx.execute(
                "INSERT INTO browser_resources(
                    resource_ref, endpoint_ref, provider, kind, parent_ref,
                    native_identity_sha256, display_label, observation_generation,
                    first_observed_at, last_observed_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
                params![
                    resource_ref,
                    input.endpoint_ref,
                    input.provider,
                    input.kind,
                    parent_ref,
                    native_identity_sha256,
                    input.display_label,
                    input.observation_generation,
                    input.observed_at,
                ],
            )
            .map_err(|error| format!("cannot insert browser resource: {error}"))?;
        }
        tx.commit()
            .map_err(|error| format!("cannot commit browser resource: {error}"))?;
        self.browser_resource(&resource_ref)?
            .ok_or_else(|| "browser_resource_not_found".to_owned())
    }

    /// The account resource a browser resource belongs to (itself for an
    /// account), following at most a few parent links.
    fn browser_account_ancestor(
        &self,
        resource: &BrowserResourceRecord,
    ) -> Result<Option<String>, String> {
        let mut current = resource.clone();
        for _ in 0..4 {
            if current.kind == "account" {
                return Ok(Some(current.resource_ref));
            }
            let Some(parent_ref) = current.parent_ref.as_deref() else {
                return Ok(None);
            };
            let Some(parent) = self.browser_resource(parent_ref)? else {
                return Ok(None);
            };
            current = parent;
        }
        Ok(None)
    }

    pub fn upsert_browser_resource_locator(
        &mut self,
        resource_ref: &str,
        canonical_url: &str,
        observation_generation: i64,
        observed_at: i64,
    ) -> Result<BrowserResourceLocatorRecord, String> {
        validate_browser_resource_ref(resource_ref)?;
        if canonical_url.is_empty()
            || canonical_url.len() > 2048
            || canonical_url != canonical_url.trim()
            || canonical_url.chars().any(char::is_control)
            || !canonical_url.starts_with("https://")
        {
            return Err("browser_canonical_url_invalid".to_owned());
        }
        if observation_generation < 1 {
            return Err("browser_observation_generation_invalid".to_owned());
        }
        if observed_at < 0 {
            return Err("browser_observed_at_invalid".to_owned());
        }
        let resource = self
            .browser_resource(resource_ref)?
            .ok_or_else(|| "browser_resource_not_found".to_owned())?;
        if !matches!(resource.kind.as_str(), "account" | "space" | "session") {
            return Err("browser_resource_kind_mismatch".to_owned());
        }
        let provider_state = self
            .browser_provider_state(&resource.endpoint_ref, &resource.provider)?
            .ok_or_else(|| "browser_capability_unknown".to_owned())?;
        if provider_state.observation_generation != observation_generation
            || resource.observation_generation != observation_generation
        {
            return Err("stale_capability_generation".to_owned());
        }
        self.conn
            .execute(
                "INSERT INTO browser_resource_locators(
                    resource_ref, canonical_url, observation_generation, observed_at
                 ) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(resource_ref) DO UPDATE SET
                    canonical_url = excluded.canonical_url,
                    observation_generation = excluded.observation_generation,
                    observed_at = MAX(browser_resource_locators.observed_at, excluded.observed_at)",
                params![
                    resource_ref,
                    canonical_url,
                    observation_generation,
                    observed_at
                ],
            )
            .map_err(|error| format!("cannot store browser resource locator: {error}"))?;
        // A locator can only be written for a current-generation session, so this
        // write may be the first current observation of this URL after an account
        // identity change. Converge the URL here instead of waiting for the next
        // process restart: the historical session is now provably not the page in
        // front of the user. The just-written locator is current and is never a
        // retirement candidate.
        retire_stale_browser_session_locators_in(&self.conn)?;
        if resource.kind == "session" {
            // #740: one conversation (same endpoint, provider and native
            // identity) can be observed under two parents inside one
            // generation, e.g. first under a Project space inferred from a
            // transient sidebar label, then under the account. Both rows are
            // current, so the URL lookup would be ambiguous for a single
            // conversation. This newer observation supersedes the other
            // parent's locator; a sibling observed later than this write is
            // left alone (it will retire this one on its next observation).
            // Different conversations never share a native identity, so they
            // stay ambiguous as before.
            let candidates = {
                let mut statement = self
                    .conn
                    .prepare(REPARENTED_BROWSER_SESSION_LOCATOR_CANDIDATES_SQL)
                    .map_err(|error| {
                        format!("cannot prepare reparented browser session locators: {error}")
                    })?;
                statement
                    .query_map(
                        params![
                            resource_ref,
                            resource.endpoint_ref,
                            resource.provider,
                            resource.native_identity_sha256,
                            resource.parent_ref.as_deref().unwrap_or(""),
                            observation_generation,
                            observed_at,
                        ],
                        |row| row.get::<_, String>(0),
                    )
                    .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
                    .map_err(|error| {
                        format!("cannot read reparented browser session locators: {error}")
                    })?
            };
            if !candidates.is_empty() {
                // Only a sibling under the same account is the same
                // conversation; two accounts in one profile stay ambiguous.
                let account = self.browser_account_ancestor(&resource)?;
                for candidate in candidates {
                    let Some(sibling) = self.browser_resource(&candidate)? else {
                        continue;
                    };
                    if account.is_none() || self.browser_account_ancestor(&sibling)? != account {
                        continue;
                    }
                    let tx = self.conn.transaction().map_err(|error| {
                        format!("cannot begin reparented browser session retirement: {error}")
                    })?;
                    tx.execute(
                        "DELETE FROM browser_resource_locators WHERE resource_ref = ?1",
                        params![candidate],
                    )
                    .map_err(|error| {
                        format!("cannot retire reparented browser session locator: {error}")
                    })?;
                    // The retired row is the same conversation, so its latest
                    // source-turn evidence moves to the current session instead
                    // of lingering as a second row with the same digest, which
                    // would keep resolution ambiguous until it expired (#740).
                    // The newer observation wins; nothing crosses accounts,
                    // since the candidate passed the account-ancestor check.
                    tx.execute(
                        "INSERT INTO browser_source_turns(
                             session_ref, expected_generation, user_text_sha256, observed_at
                         )
                         SELECT ?1, expected_generation, user_text_sha256, observed_at
                         FROM browser_source_turns
                         WHERE session_ref = ?2
                         ON CONFLICT(session_ref) DO UPDATE SET
                             expected_generation = excluded.expected_generation,
                             user_text_sha256 = excluded.user_text_sha256,
                             observed_at = excluded.observed_at
                         WHERE excluded.observed_at > browser_source_turns.observed_at",
                        params![resource_ref, candidate],
                    )
                    .map_err(|error| {
                        format!("cannot carry reparented browser source turn: {error}")
                    })?;
                    tx.execute(
                        "DELETE FROM browser_source_turns WHERE session_ref = ?1",
                        params![candidate],
                    )
                    .map_err(|error| {
                        format!("cannot retire reparented browser source turn: {error}")
                    })?;
                    tx.commit().map_err(|error| {
                        format!("cannot commit reparented browser session retirement: {error}")
                    })?;
                }
            }
        }
        self.browser_resource_locator(resource_ref)?
            .ok_or_else(|| "browser_resource_locator_not_found".to_owned())
    }

    pub fn browser_resource_locator(
        &self,
        resource_ref: &str,
    ) -> Result<Option<BrowserResourceLocatorRecord>, String> {
        validate_browser_resource_ref(resource_ref)?;
        self.conn
            .query_row(
                "SELECT resource_ref, canonical_url, observation_generation, observed_at
                 FROM browser_resource_locators WHERE resource_ref = ?1",
                params![resource_ref],
                |row| {
                    Ok(BrowserResourceLocatorRecord {
                        resource_ref: row.get(0)?,
                        canonical_url: row.get(1)?,
                        observation_generation: row.get(2)?,
                        observed_at: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(|error| format!("cannot inspect browser resource locator: {error}"))
    }

    /// Adapter-scoped canonical URL -> session lookup (#692 slice 2).
    ///
    /// Same fail-closed ambiguity contract as the ChatGPT-scoped variant
    /// below, but admits every provider named by the caller-supplied
    /// adapter set (the Runtime passes the WebChat adapter registry's
    /// providers, so the registry stays the single authority). An empty
    /// provider set resolves nothing.
    pub fn browser_session_ref_for_canonical_url_for_adapters(
        &self,
        canonical_url: &str,
        providers: &[&str],
    ) -> Result<Option<String>, String> {
        if canonical_url.is_empty()
            || canonical_url.len() > 2048
            || canonical_url != canonical_url.trim()
            || canonical_url.chars().any(char::is_control)
            || !canonical_url.starts_with("https://")
        {
            return Err("browser_canonical_url_invalid".to_owned());
        }
        // Provider names come from the Runtime's adapter registry. They are
        // bound into the query as parameters (never interpolated), and any
        // malformed name fails closed instead of being silently dropped.
        if providers.is_empty() {
            return Ok(None);
        }
        for provider in providers {
            if provider.is_empty()
                || provider.len() > 32
                || provider.chars().any(|ch| {
                    !(ch.is_ascii_lowercase()
                        || ch.is_ascii_digit()
                        || matches!(ch, '.' | '_' | '-'))
                })
            {
                return Err("browser_adapter_provider_invalid".to_owned());
            }
        }
        // Same fail-closed ambiguity contract as the ChatGPT-scoped variant:
        // an exact canonical URL must map to exactly one session across the
        // admitted adapter providers; any second distinct session is
        // ambiguous regardless of recency.
        let placeholders = std::iter::repeat_n("?", providers.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT r.resource_ref
             FROM browser_resource_locators l
             JOIN browser_resources r ON r.resource_ref = l.resource_ref
             WHERE l.canonical_url = ?1
               AND r.kind = 'session'
               AND r.provider IN ({placeholders})
             GROUP BY r.resource_ref
             LIMIT 2"
        );
        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|error| format!("cannot prepare browser session URL lookup: {error}"))?;
        let mut params: Vec<&str> = Vec::with_capacity(providers.len() + 1);
        params.push(canonical_url);
        params.extend(providers.iter().copied());
        let mut refs = stmt
            .query_map(rusqlite::params_from_iter(params), |row| {
                row.get::<_, String>(0)
            })
            .map_err(|error| format!("cannot query browser session URL lookup: {error}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot read browser session URL lookup: {error}"))?;
        match refs.len() {
            0 => Ok(None),
            1 => Ok(Some(refs.remove(0))),
            _ => Err("browser_canonical_url_ambiguous".to_owned()),
        }
    }

    pub fn browser_session_ref_for_canonical_url(
        &self,
        canonical_url: &str,
    ) -> Result<Option<String>, String> {
        if canonical_url.is_empty()
            || canonical_url.len() > 2048
            || canonical_url != canonical_url.trim()
            || canonical_url.chars().any(char::is_control)
            || !canonical_url.starts_with("https://")
        {
            return Err("browser_canonical_url_invalid".to_owned());
        }
        // One canonical conversation URL may be observed by more than one browser
        // session on this device (for example after a browser profile or DEV
        // identity switch). A single exact canonical URL must map to exactly one
        // session resource_ref; if any second distinct session shares the URL it is
        // ambiguous regardless of how recent each observation is. The runtime must
        // never pick by recency or arbitrary order, so any count above one is
        // fail-closed rather than a newest-wins choice.
        let mut stmt = self
            .conn
            .prepare(
                "SELECT r.resource_ref
                 FROM browser_resource_locators l
                 JOIN browser_resources r ON r.resource_ref = l.resource_ref
                 WHERE l.canonical_url = ?1
                   AND r.kind = 'session'
                   AND r.provider = 'chatgpt'
                 GROUP BY r.resource_ref
                 LIMIT 2",
            )
            .map_err(|error| format!("cannot prepare browser session URL lookup: {error}"))?;
        let mut refs = stmt
            .query_map([canonical_url], |row| row.get::<_, String>(0))
            .map_err(|error| format!("cannot query browser session URL lookup: {error}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot read browser session URL lookup: {error}"))?;
        match refs.len() {
            0 => Ok(None),
            1 => Ok(Some(refs.remove(0))),
            _ => Err("browser_canonical_url_ambiguous".to_owned()),
        }
    }

    /// Current-generation canonical URL -> session lookup used by
    /// `source_turn.observe`.
    ///
    /// One canonical conversation URL legitimately accumulates historical
    /// sessions on this device: after an account identity change the same
    /// Project and conversations are re-registered under a new account-scoped
    /// space on the same endpoint. Their locators are retired by
    /// `retire_stale_browser_session_locators` once the current generation is
    /// observed for the URL, but a stale registration can still be present in
    /// the window before that sweep runs, and the strict global lookup above
    /// must stay fail-closed for archive and dispatch callers. This scoped
    /// variant therefore keeps only sessions whose locator and resource
    /// observation generations both equal their own endpoint/provider's current
    /// `browser_provider_state` generation. Zero current sessions is no match,
    /// several current sessions stay ambiguous, and there is no recency or
    /// largest-generation fallback.
    pub fn browser_current_generation_source_session_ref(
        &self,
        canonical_url: &str,
    ) -> Result<Option<String>, String> {
        self.browser_current_generation_source_session_ref_in(canonical_url, None)
    }

    /// Endpoint-scoped form of the current-generation lookup above (#734).
    ///
    /// After a device re-enrollment the same ChatGPT conversation can hold a
    /// current locator on an endpoint derived from the retired `device_id` and
    /// another one on the endpoint derived from the live `device_id`. Endpoints
    /// and locators have no TTL, so the stale endpoint keeps shadowing the live
    /// one in the global lookup and every `source_turn.observe` for that URL
    /// failed closed. This variant resolves the URL only among the current
    /// sessions of the reporting endpoint, which is the only page the user can
    /// actually be looking at. Zero in-scope sessions is still no match (the
    /// caller decides whether to fall back), several in-scope sessions stay
    /// ambiguous, and nothing is deleted or retired.
    pub fn browser_current_generation_source_session_ref_for_endpoint(
        &self,
        canonical_url: &str,
        endpoint_ref: &str,
    ) -> Result<Option<String>, String> {
        validate_browser_endpoint_ref(endpoint_ref)?;
        self.browser_current_generation_source_session_ref_in(canonical_url, Some(endpoint_ref))
    }

    fn browser_current_generation_source_session_ref_in(
        &self,
        canonical_url: &str,
        endpoint_ref: Option<&str>,
    ) -> Result<Option<String>, String> {
        if canonical_url.is_empty()
            || canonical_url.len() > 2048
            || canonical_url != canonical_url.trim()
            || canonical_url.chars().any(char::is_control)
            || !canonical_url.starts_with("https://")
        {
            return Err("browser_canonical_url_invalid".to_owned());
        }
        // A stale registration is not an ambiguity: it cannot be the page the
        // user is looking at. A session whose endpoint/provider has no provider
        // state row can never be current, so the inner join drops it. The
        // optional endpoint filter is bound as a parameter (NULL keeps the
        // global contract) so an in-scope lookup can never interpolate a ref.
        let mut stmt = self
            .conn
            .prepare(
                "SELECT r.resource_ref
                 FROM browser_resource_locators l
                 JOIN browser_resources r ON r.resource_ref = l.resource_ref
                 JOIN browser_provider_state p
                   ON p.endpoint_ref = r.endpoint_ref AND p.provider = r.provider
                 WHERE l.canonical_url = ?1
                   AND r.kind = 'session'
                   AND r.provider = 'chatgpt'
                   AND (?2 IS NULL OR r.endpoint_ref = ?2)
                   AND l.observation_generation = p.observation_generation
                   AND r.observation_generation = p.observation_generation
                 GROUP BY r.resource_ref
                 LIMIT 2",
            )
            .map_err(|error| format!("cannot prepare browser session URL lookup: {error}"))?;
        let mut refs = stmt
            .query_map(params![canonical_url, endpoint_ref], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|error| format!("cannot query browser session URL lookup: {error}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot read browser session URL lookup: {error}"))?;
        match refs.len() {
            0 => Ok(None),
            1 => Ok(Some(refs.remove(0))),
            _ => Err("browser_canonical_url_ambiguous".to_owned()),
        }
    }

    /// Drop the canonical-URL locators of historical sessions so they stop
    /// participating in canonical-URL resolution.
    ///
    /// The predicate is documented on
    /// `RETIRE_STALE_BROWSER_SESSION_LOCATORS_SQL`. Only disposable locator rows
    /// are deleted, never `browser_resources`, so dispatches, archive intents and
    /// continuity keep their provider-identity rows. The statement is idempotent:
    /// running it again removes nothing and every canonical-URL lookup answer is
    /// unchanged.
    #[allow(dead_code)] // consumer lands with the browser-adapter platform (#775)
    pub fn retire_stale_browser_session_locators(&mut self) -> Result<usize, String> {
        retire_stale_browser_session_locators_in(&self.conn)
    }

    /// Persist one fail-closed correlation between an opaque MCP caller session
    /// and an already-observed browser session. The caller session itself is
    /// never stored. A key already bound to another browser session is a
    /// conflict, so late or ambiguous observations cannot silently retarget a
    /// future mutation.
    #[allow(dead_code)] // consumer lands with the browser-adapter platform (#775)
    pub fn bind_browser_caller_session(
        &mut self,
        principal_ref: &str,
        provider: &str,
        caller_session_id: &str,
        session_ref: &str,
        observed_at: i64,
    ) -> Result<(), String> {
        validate_browser_ref_text(principal_ref, 256, "caller_principal_ref")?;
        validate_browser_token(provider, 32, "provider")?;
        validate_browser_ref_text(caller_session_id, 256, "caller_session")?;
        validate_browser_resource_ref(session_ref)?;
        if observed_at < 0 {
            return Err("browser_observed_at_invalid".to_owned());
        }
        let session = self
            .browser_resource(session_ref)?
            .ok_or_else(|| "browser_resource_not_found".to_owned())?;
        if session.kind != "session" || session.provider != provider {
            return Err("browser_resource_kind_mismatch".to_owned());
        }
        let caller_session_sha256 = sha256_text(caller_session_id);
        let existing = self
            .conn
            .query_row(
                "SELECT session_ref FROM browser_caller_sessions
                 WHERE principal_ref = ?1 AND provider = ?2 AND caller_session_sha256 = ?3",
                params![principal_ref, provider, caller_session_sha256],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| format!("cannot inspect browser caller session binding: {error}"))?;
        if existing
            .as_deref()
            .is_some_and(|value| value != session_ref)
        {
            return Err("browser_caller_session_conflict".to_owned());
        }
        let existing_cross_device = self
            .conn
            .query_row(
                "SELECT session_ref FROM browser_cross_device_caller_sessions
                 WHERE principal_ref = ?1 AND provider = ?2 AND caller_session_sha256 = ?3",
                params![principal_ref, provider, caller_session_sha256],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| {
                format!("cannot inspect cross-device browser caller session binding: {error}")
            })?;
        if existing_cross_device.is_some() {
            return Err("browser_caller_session_conflict".to_owned());
        }
        self.conn
            .execute(
                "INSERT INTO browser_caller_sessions(
                    principal_ref, provider, caller_session_sha256, session_ref,
                    first_bound_at, last_bound_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?5)
                 ON CONFLICT(principal_ref, provider, caller_session_sha256) DO UPDATE SET
                    last_bound_at = MAX(browser_caller_sessions.last_bound_at, excluded.last_bound_at)",
                params![
                    principal_ref,
                    provider,
                    caller_session_sha256,
                    session_ref,
                    observed_at
                ],
            )
            .map_err(|error| format!("cannot bind browser caller session: {error}"))?;
        Ok(())
    }

    /// Re-target one opaque caller-session correlation only when the new
    /// browser session is backed by the exact, fresh source-turn evidence that
    /// triggered the current operation. ChatGPT may reuse one opaque Connector
    /// session across multiple conversations, so an older durable correlation
    /// cannot override a newer exact user-turn identity.
    // Keep each identity/freshness fence explicit at this transaction boundary;
    // collapsing them into an opaque options bag would make the security checks
    // easier to omit at the single caller without reducing state ownership.
    #[allow(clippy::too_many_arguments)]
    pub fn rebind_browser_caller_session_from_source_turn(
        &mut self,
        principal_ref: &str,
        provider: &str,
        caller_session_id: &str,
        session_ref: &str,
        source_user_text_sha256: &str,
        expected_generation: i64,
        observed_at: i64,
    ) -> Result<(), String> {
        validate_browser_ref_text(principal_ref, 256, "caller_principal_ref")?;
        validate_browser_token(provider, 32, "provider")?;
        validate_browser_ref_text(caller_session_id, 256, "caller_session")?;
        validate_browser_resource_ref(session_ref)?;
        validate_browser_digest(source_user_text_sha256, "source_user_text_sha256")?;
        if expected_generation < 1 || observed_at < 0 {
            return Err("browser_current_turn_invalid".to_owned());
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin browser caller-session rebind: {error}"))?;
        let evidence = tx
            .query_row(
                "SELECT r.kind, r.provider, r.observation_generation,
                        s.expected_generation,
                        CASE WHEN s.canonical_user_text_sha256 = s.user_text_sha256
                             THEN s.user_text_sha256 ELSE '' END,
                        s.observed_at
                 FROM browser_resources r
                 JOIN browser_source_turns s ON s.session_ref = r.resource_ref
                 WHERE r.resource_ref = ?1",
                params![session_ref],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, i64>(5)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| {
                format!("cannot inspect browser caller-session rebind evidence: {error}")
            })?
            .ok_or_else(|| "browser_current_turn_not_found".to_owned())?;
        let (
            kind,
            resource_provider,
            resource_generation,
            source_generation,
            source_digest,
            source_observed_at,
        ) = evidence;
        if kind != "session" || resource_provider != provider {
            return Err("browser_resource_kind_mismatch".to_owned());
        }
        if resource_generation != expected_generation || source_generation != expected_generation {
            return Err("browser_current_turn_stale".to_owned());
        }
        if source_digest != source_user_text_sha256
            || source_observed_at > observed_at
            || source_observed_at < observed_at.saturating_sub(BROWSER_SOURCE_TURN_RETENTION_MS)
        {
            return Err("browser_current_turn_not_found".to_owned());
        }

        let caller_session_sha256 = sha256_text(caller_session_id);
        let existing_cross_device = tx
            .query_row(
                "SELECT session_ref FROM browser_cross_device_caller_sessions
                 WHERE principal_ref = ?1 AND provider = ?2 AND caller_session_sha256 = ?3",
                params![principal_ref, provider, caller_session_sha256],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| {
                format!("cannot inspect cross-device browser caller-session rebind: {error}")
            })?;
        if existing_cross_device.is_some() {
            return Err("browser_caller_session_conflict".to_owned());
        }
        tx.execute(
            "INSERT INTO browser_caller_sessions(
                principal_ref, provider, caller_session_sha256, session_ref,
                first_bound_at, last_bound_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT(principal_ref, provider, caller_session_sha256) DO UPDATE SET
                session_ref = excluded.session_ref,
                last_bound_at = MAX(browser_caller_sessions.last_bound_at, excluded.last_bound_at)",
            params![
                principal_ref,
                provider,
                caller_session_sha256,
                session_ref,
                observed_at
            ],
        )
        .map_err(|error| format!("cannot rebind browser caller session: {error}"))?;
        tx.commit()
            .map_err(|error| format!("cannot commit browser caller-session rebind: {error}"))?;
        Ok(())
    }

    /// Persist or update a cross-device caller-session correlation backed by
    /// verified `relayed_source_turn` evidence (#775 / #921).
    #[allow(clippy::too_many_arguments)]
    pub fn rebind_cross_device_browser_caller_session(
        &mut self,
        principal_ref: &str,
        provider: &str,
        caller_session_id: &str,
        session_ref: &str,
        owning_device_id: &str,
        source_user_text_sha256: &str,
        expected_generation: i64,
        observed_at: i64,
    ) -> Result<(), String> {
        validate_browser_ref_text(principal_ref, 256, "caller_principal_ref")?;
        validate_browser_token(provider, 32, "provider")?;
        validate_browser_ref_text(caller_session_id, 256, "caller_session")?;
        validate_browser_ref_text(session_ref, 96, "session_ref")?;
        validate_browser_ref_text(owning_device_id, 128, "owning_device_id")?;
        validate_browser_digest(source_user_text_sha256, "source_user_text_sha256")?;
        if expected_generation < 1 || observed_at < 0 {
            return Err("browser_current_turn_invalid".to_owned());
        }

        let caller_session_sha256 = sha256_text(caller_session_id);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                format!("cannot begin cross-device browser caller-session rebind: {error}")
            })?;
        let existing_local = tx
            .query_row(
                "SELECT session_ref FROM browser_caller_sessions
                 WHERE principal_ref = ?1 AND provider = ?2 AND caller_session_sha256 = ?3",
                params![principal_ref, provider, caller_session_sha256],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| {
                format!("cannot inspect local browser caller-session binding: {error}")
            })?;
        if existing_local.is_some() {
            return Err("browser_caller_session_conflict".to_owned());
        }
        let existing_cross = tx
            .query_row(
                "SELECT session_ref, owning_device_id, expected_generation
                 FROM browser_cross_device_caller_sessions
                 WHERE principal_ref = ?1 AND provider = ?2 AND caller_session_sha256 = ?3",
                params![principal_ref, provider, caller_session_sha256],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| {
                format!("cannot inspect cross-device browser caller-session binding: {error}")
            })?;
        if let Some((bound_session_ref, bound_device_id, bound_generation)) = existing_cross {
            if bound_session_ref != session_ref || bound_device_id != owning_device_id {
                return Err("browser_caller_session_conflict".to_owned());
            }
            if expected_generation < bound_generation {
                return Err("browser_current_turn_stale".to_owned());
            }
        }
        tx.execute(
            "INSERT INTO browser_cross_device_caller_sessions(
                principal_ref, provider, caller_session_sha256, session_ref,
                owning_device_id, source_user_text_sha256, expected_generation,
                first_bound_at, last_bound_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
             ON CONFLICT(principal_ref, provider, caller_session_sha256) DO UPDATE SET
                source_user_text_sha256 = excluded.source_user_text_sha256,
                expected_generation = excluded.expected_generation,
                last_bound_at = MAX(browser_cross_device_caller_sessions.last_bound_at, excluded.last_bound_at)",
            params![
                principal_ref,
                provider,
                caller_session_sha256,
                session_ref,
                owning_device_id,
                source_user_text_sha256,
                expected_generation,
                observed_at,
            ],
        )
        .map_err(|error| format!("cannot rebind cross-device browser caller session: {error}"))?;
        tx.commit().map_err(|error| {
            format!("cannot commit cross-device browser caller-session rebind: {error}")
        })?;
        Ok(())
    }

    pub fn resolve_browser_caller_session(
        &self,
        principal_ref: &str,
        provider: &str,
        caller_session_id: &str,
    ) -> Result<Option<String>, String> {
        Ok(self
            .resolve_browser_caller_session_qualified(principal_ref, provider, caller_session_id)?
            .map(|(session_ref, _)| session_ref))
    }

    /// Resolve a caller-session mapping to `(session_ref, owning_device_id)`
    /// where `owning_device_id == None` denotes a local-device browser session
    /// and `Some(device_id)` denotes a cross-device browser session (#775 / #921).
    pub fn resolve_browser_caller_session_qualified(
        &self,
        principal_ref: &str,
        provider: &str,
        caller_session_id: &str,
    ) -> Result<Option<(String, Option<String>)>, String> {
        validate_browser_ref_text(principal_ref, 256, "caller_principal_ref")?;
        validate_browser_token(provider, 32, "provider")?;
        validate_browser_ref_text(caller_session_id, 256, "caller_session")?;
        let caller_session_sha256 = sha256_text(caller_session_id);
        if let Some(session_ref) = self
            .conn
            .query_row(
                "SELECT session_ref FROM browser_caller_sessions
                 WHERE principal_ref = ?1 AND provider = ?2 AND caller_session_sha256 = ?3",
                params![principal_ref, provider, caller_session_sha256],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| format!("cannot resolve browser caller session: {error}"))?
        {
            return Ok(Some((session_ref, None)));
        }
        self.conn
            .query_row(
                "SELECT session_ref, owning_device_id FROM browser_cross_device_caller_sessions
                 WHERE principal_ref = ?1 AND provider = ?2 AND caller_session_sha256 = ?3",
                params![principal_ref, provider, caller_session_sha256],
                |row| Ok((row.get::<_, String>(0)?, Some(row.get::<_, String>(1)?))),
            )
            .optional()
            .map_err(|error| format!("cannot resolve cross-device browser caller session: {error}"))
    }

    /// Persist the device-qualified parent session for an agent task (#775 / #921).
    /// `parent_session_device_id == None` means local device (backward-compatible NULL).
    pub fn record_agent_task_parent_session(
        &mut self,
        task_id: &str,
        parent_session_ref: Option<&str>,
        parent_session_device_id: Option<&str>,
        updated_at: i64,
    ) -> Result<(), String> {
        validate_browser_ref_text(task_id, 128, "task_id")?;
        if let Some(session_ref) = parent_session_ref {
            validate_browser_ref_text(session_ref, 96, "parent_session_ref")?;
        }
        if let Some(device_id) = parent_session_device_id {
            validate_browser_ref_text(device_id, 128, "parent_session_device_id")?;
        }
        self.conn
            .execute(
                "INSERT INTO agent_tasks (
                    task_id, parent_session_ref, parent_session_device_id, updated_at
                 ) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(task_id) DO UPDATE SET
                    parent_session_ref = COALESCE(agent_tasks.parent_session_ref, excluded.parent_session_ref),
                    parent_session_device_id = COALESCE(agent_tasks.parent_session_device_id, excluded.parent_session_device_id),
                    updated_at = MAX(agent_tasks.updated_at, excluded.updated_at)",
                params![
                    task_id,
                    parent_session_ref,
                    parent_session_device_id,
                    updated_at
                ],
            )
            .map_err(|error| format!("cannot record agent task parent session: {error}"))?;
        Ok(())
    }

    /// Read `(parent_session_ref, parent_session_device_id)` for one agent task.
    #[allow(clippy::type_complexity)]
    pub fn agent_task_parent_session(
        &self,
        task_id: &str,
    ) -> Result<Option<(Option<String>, Option<String>)>, String> {
        validate_browser_ref_text(task_id, 128, "task_id")?;
        self.conn
            .query_row(
                "SELECT parent_session_ref, parent_session_device_id
                 FROM agent_tasks
                 WHERE task_id = ?1",
                params![task_id],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| format!("cannot read agent task parent session: {error}"))
    }

    /// Read `parent_session_device_id` when a task was bound to a cross-device parent session.
    pub fn agent_task_parent_session_device_id(
        &self,
        task_id: &str,
    ) -> Result<Option<String>, String> {
        Ok(self
            .agent_task_parent_session(task_id)?
            .and_then(|(_, device_id)| device_id))
    }

    /// Build a non-secret `relayed_source_turn_candidate` metadata projection for
    /// one observed browser session turn so Phase 2 Edge relay (#775) can forward
    /// bounded digest evidence without raw prompt text.
    ///
    /// `owning_device_id` is populated from the local device's configured
    /// `edge_device_id` (or the registered browser endpoint's `device_id`); when
    /// neither is configured locally it is set to `null` so Edge can populate it
    /// from the authenticated source-device Link session.
    pub fn relayed_source_turn_candidate(
        &mut self,
        session_ref: &str,
        owning_device_id: Option<&str>,
        now_ms: i64,
        ttl_ms: i64,
    ) -> Result<Option<serde_json::Value>, String> {
        validate_browser_resource_ref(session_ref)?;
        if now_ms < 0 || ttl_ms <= 0 || ttl_ms > BROWSER_SOURCE_TURN_RETENTION_MS {
            return Err("browser_current_turn_invalid".to_owned());
        }
        self.prune_browser_source_turns(now_ms)?;
        let row = self
            .conn
            .query_row(
                "SELECT r.provider, r.endpoint_ref, r.observation_generation,
                        s.expected_generation,
                        CASE WHEN s.canonical_user_text_sha256 = s.user_text_sha256
                             THEN s.user_text_sha256 ELSE '' END,
                        s.observed_at,
                        e.device_id
                 FROM browser_resources r
                 JOIN browser_source_turns s ON s.session_ref = r.resource_ref
                 LEFT JOIN browser_endpoints e ON e.endpoint_ref = r.endpoint_ref
                 WHERE r.resource_ref = ?1 AND r.kind = 'session' AND s.observed_at <= ?2",
                params![session_ref, now_ms],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, Option<String>>(6)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| format!("cannot read relayed source turn candidate: {error}"))?;
        let Some((
            provider,
            endpoint_ref,
            resource_generation,
            expected_generation,
            user_text_sha256,
            observed_at,
            endpoint_device_id,
        )) = row
        else {
            return Ok(None);
        };
        if user_text_sha256.is_empty() || resource_generation != expected_generation {
            return Ok(None);
        }
        let expires_at = observed_at.saturating_add(ttl_ms);
        if now_ms > expires_at {
            return Ok(None);
        }
        let resolved_owning_device_id =
            owning_device_id
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    endpoint_device_id
                        .as_deref()
                        .filter(|value| !value.is_empty())
                });
        Ok(Some(serde_json::json!({
            "owning_device_id": resolved_owning_device_id,
            "session_ref": session_ref,
            "endpoint_ref": endpoint_ref,
            "provider": provider,
            "user_text_sha256": user_text_sha256,
            "observation_generation": expected_generation,
            "expected_generation": expected_generation,
            "observed_at": observed_at,
            "expires_at": expires_at,
            "ttl_ms": ttl_ms,
        })))
    }

    /// Persist the latest observed user turn for one browser session.
    ///
    /// Only the caller-computed SHA-256 of the canonical user text is accepted;
    /// plaintext never reaches the database. One row is kept per session, and a
    /// late-arriving older observation must not overwrite a newer one. The
    /// retention window is enforced by deleting expired rows first.
    pub fn observe_browser_source_turn(
        &mut self,
        session_ref: &str,
        expected_generation: i64,
        user_text_sha256: &str,
        observed_at: i64,
    ) -> Result<(), String> {
        validate_browser_resource_ref(session_ref)?;
        if expected_generation < 1 || observed_at < 0 || !is_browser_digest(user_text_sha256) {
            return Err("browser_current_turn_invalid".to_owned());
        }
        self.prune_browser_source_turns(observed_at)?;
        write_browser_source_turn(
            &self.conn,
            session_ref,
            expected_generation,
            user_text_sha256,
            observed_at,
        )
    }

    /// Resolve exactly one session from a user-text digest.
    ///
    /// Zero durable matches is `not_found`; more than one session sharing the
    /// same digest is `ambiguous` (the caller must not guess). Expired rows are
    /// pruned before lookup, and future-dated observations stay hidden until
    /// their observed time catches up with the caller clock.
    pub fn resolve_browser_source_turn(
        &mut self,
        user_text_sha256: &str,
        now: i64,
    ) -> Result<(String, i64), String> {
        if now < 0 || !is_browser_digest(user_text_sha256) {
            return Err("browser_current_turn_invalid".to_owned());
        }
        self.prune_browser_source_turns(now)?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_ref, expected_generation
                 FROM browser_source_turns
                 WHERE user_text_sha256 = ?1 AND canonical_user_text_sha256 = ?1
                   AND observed_at <= ?2
                 ORDER BY session_ref
                 LIMIT 2",
            )
            .map_err(|error| format!("cannot prepare browser source turn lookup: {error}"))?;
        let mut matches = stmt
            .query_map(params![user_text_sha256, now], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|error| format!("cannot query browser source turn lookup: {error}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot read browser source turn lookup: {error}"))?;
        match matches.len() {
            0 => Err("browser_current_turn_not_found".to_owned()),
            1 => Ok(matches.pop().unwrap()),
            _ => Err("browser_current_turn_ambiguous".to_owned()),
        }
    }

    /// #771: remember that one exact user turn was delivered while no session
    /// row existed for its conversation, so a later dispatch of the same turn
    /// can report `source_session_not_registered` instead of the generic
    /// `source_turn_not_found`.
    ///
    /// This is bounded, in-memory diagnostic evidence: it never stamps a task,
    /// never writes a binding, and expires after
    /// `BROWSER_UNREGISTERED_SOURCE_TURN_TTL_MS`. Expired or evicted evidence
    /// simply falls back to the generic reason.
    pub fn record_unregistered_browser_source_turn(
        &mut self,
        provider: &str,
        user_text_sha256: &str,
        recorded_at: i64,
    ) -> Result<(), String> {
        validate_browser_token(provider, 32, "provider")?;
        if recorded_at < 0 || !is_browser_digest(user_text_sha256) {
            return Err("browser_current_turn_invalid".to_owned());
        }
        self.prune_unregistered_browser_source_turns(recorded_at);
        self.unregistered_source_turns
            .retain(|turn| turn.provider != provider || turn.user_text_sha256 != user_text_sha256);
        self.unregistered_source_turns.push(UnregisteredSourceTurn {
            provider: provider.to_owned(),
            user_text_sha256: user_text_sha256.to_owned(),
            recorded_at,
        });
        while self.unregistered_source_turns.len() > BROWSER_UNREGISTERED_SOURCE_TURN_CAPACITY {
            self.unregistered_source_turns.remove(0);
        }
        Ok(())
    }

    /// #771: whether this exact turn was recently delivered for a conversation
    /// that had no registered session. Only the dispatch diagnostic reads it.
    ///
    /// The key is provider plus canonical turn digest — the rejected observe
    /// payload carries no endpoint or conversation, and Edge's session id is not
    /// a `browser_resources` key — so another conversation's rejected turn with
    /// the same canonical text also matches inside the TTL. That alias can only
    /// change a `parent_session.reason`; it can never stamp or bind a task.
    pub fn browser_source_turn_unregistered(
        &mut self,
        provider: &str,
        user_text_sha256: &str,
        now: i64,
    ) -> bool {
        if now < 0 || !is_browser_digest(user_text_sha256) {
            return false;
        }
        self.prune_unregistered_browser_source_turns(now);
        self.unregistered_source_turns
            .iter()
            .any(|turn| turn.provider == provider && turn.user_text_sha256 == user_text_sha256)
    }

    fn prune_unregistered_browser_source_turns(&mut self, now: i64) {
        let oldest = now.saturating_sub(BROWSER_UNREGISTERED_SOURCE_TURN_TTL_MS);
        self.unregistered_source_turns
            .retain(|turn| turn.recorded_at >= oldest);
    }

    /// Return the latest canonical source-turn digest for one already-resolved
    /// browser session. The caller must establish ownership of `session_ref`
    /// through a durable caller-session mapping before using this method.
    pub fn latest_browser_source_turn_sha256(
        &mut self,
        session_ref: &str,
        now: i64,
    ) -> Result<Option<String>, String> {
        validate_browser_resource_ref(session_ref)?;
        if now < 0 {
            return Err("browser_current_turn_invalid".to_owned());
        }
        self.prune_browser_source_turns(now)?;
        self.conn
            .query_row(
                "SELECT CASE WHEN canonical_user_text_sha256 = user_text_sha256
                        THEN user_text_sha256 ELSE '' END
                 FROM browser_source_turns
                 WHERE session_ref = ?1 AND observed_at <= ?2",
                params![session_ref, now],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map(|digest| digest.filter(|value| !value.is_empty()))
            .map_err(|error| format!("cannot read latest browser source turn: {error}"))
    }

    pub fn reserve_browser_session_archive_intent(
        &mut self,
        session_ref: &str,
        source_user_text_sha256: &str,
        request_digest: &str,
        idempotency_key_digest: &str,
        requested_generation: i64,
        created_at: i64,
    ) -> Result<BrowserSessionArchiveIntentReservation, String> {
        validate_browser_resource_ref(session_ref)?;
        validate_browser_digest(source_user_text_sha256, "source_user_text_sha256")?;
        validate_browser_digest(request_digest, "request_digest")?;
        validate_browser_digest(idempotency_key_digest, "idempotency_key_digest")?;
        if requested_generation < 1 || created_at < 0 {
            return Err("browser_archive_intent_invalid".to_owned());
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin browser archive intent reservation: {error}"))?;
        let (endpoint_ref, provider, kind, resource_generation) = tx
            .query_row(
                "SELECT endpoint_ref, provider, kind, observation_generation
                 FROM browser_resources WHERE resource_ref = ?1",
                params![session_ref],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| format!("cannot read browser archive session: {error}"))?
            .ok_or_else(|| "browser_resource_not_found".to_owned())?;
        if kind != "session" || provider != "chatgpt" {
            return Err("browser_resource_kind_mismatch".to_owned());
        }
        if resource_generation != requested_generation {
            return Err("stale_capability_generation".to_owned());
        }
        require_current_browser_generation(&tx, &endpoint_ref, &provider, requested_generation)?;
        let source_digest = tx
            .query_row(
                "SELECT CASE WHEN canonical_user_text_sha256 = user_text_sha256
                        THEN user_text_sha256 ELSE '' END
                 FROM browser_source_turns WHERE session_ref = ?1",
                params![session_ref],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| format!("cannot read browser archive source turn: {error}"))?;
        if source_digest.as_deref() != Some(source_user_text_sha256) {
            return Err("browser_current_turn_not_found".to_owned());
        }

        let by_idempotency = tx
            .query_row(
                "SELECT archive_ref, endpoint_ref, provider, session_ref,
                        source_user_text_sha256, request_digest, idempotency_key_digest,
                        state, requested_generation, execution_generation, claim_attempt,
                        created_at, updated_at, claimed_at, completed_at
                 FROM browser_session_archive_intents
                 WHERE endpoint_ref = ?1 AND provider = ?2 AND idempotency_key_digest = ?3",
                params![endpoint_ref, provider, idempotency_key_digest],
                decode_browser_session_archive_intent_row,
            )
            .optional()
            .map_err(|error| format!("cannot read existing browser archive intent: {error}"))?;
        if let Some(existing) = by_idempotency {
            if existing.session_ref != session_ref
                || existing.source_user_text_sha256 != source_user_text_sha256
                || existing.request_digest != request_digest
            {
                return Err("browser_archive_intent_idempotency_conflict".to_owned());
            }
            tx.commit().map_err(|error| {
                format!("cannot commit existing browser archive intent lookup: {error}")
            })?;
            return Ok(BrowserSessionArchiveIntentReservation::Existing(existing));
        }

        let by_turn = tx
            .query_row(
                "SELECT archive_ref, endpoint_ref, provider, session_ref,
                        source_user_text_sha256, request_digest, idempotency_key_digest,
                        state, requested_generation, execution_generation, claim_attempt,
                        created_at, updated_at, claimed_at, completed_at
                 FROM browser_session_archive_intents
                 WHERE session_ref = ?1 AND source_user_text_sha256 = ?2",
                params![session_ref, source_user_text_sha256],
                decode_browser_session_archive_intent_row,
            )
            .optional()
            .map_err(|error| format!("cannot read browser archive intent by turn: {error}"))?;
        if let Some(existing) = by_turn {
            if existing.request_digest != request_digest {
                return Err("browser_archive_intent_turn_conflict".to_owned());
            }
            tx.commit()
                .map_err(|error| format!("cannot commit browser archive turn dedupe: {error}"))?;
            return Ok(BrowserSessionArchiveIntentReservation::Existing(existing));
        }

        let archive_ref = browser_opaque_ref(
            "bar_",
            &[
                "browser-session-archive-v1",
                session_ref,
                source_user_text_sha256,
            ],
        );
        tx.execute(
            "INSERT INTO browser_session_archive_intents(
                 archive_ref, endpoint_ref, provider, session_ref,
                 source_user_text_sha256, request_digest, idempotency_key_digest,
                 state, requested_generation, execution_generation, claim_attempt,
                 created_at, updated_at, claimed_at, completed_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, NULL, 0, ?9, ?9, NULL, NULL)",
            params![
                archive_ref,
                endpoint_ref,
                provider,
                session_ref,
                source_user_text_sha256,
                request_digest,
                idempotency_key_digest,
                requested_generation,
                created_at,
            ],
        )
        .map_err(|error| format!("cannot reserve browser archive intent: {error}"))?;
        let record = tx
            .query_row(
                "SELECT archive_ref, endpoint_ref, provider, session_ref,
                        source_user_text_sha256, request_digest, idempotency_key_digest,
                        state, requested_generation, execution_generation, claim_attempt,
                        created_at, updated_at, claimed_at, completed_at
                 FROM browser_session_archive_intents WHERE archive_ref = ?1",
                params![archive_ref],
                decode_browser_session_archive_intent_row,
            )
            .map_err(|error| format!("cannot read reserved browser archive intent: {error}"))?;
        tx.commit().map_err(|error| {
            format!("cannot commit browser archive intent reservation: {error}")
        })?;
        Ok(BrowserSessionArchiveIntentReservation::Reserved(record))
    }

    pub fn claim_browser_session_archive_intent(
        &mut self,
        session_ref: &str,
        claimed_at: i64,
    ) -> Result<Option<BrowserSessionArchiveIntentRecord>, String> {
        validate_browser_resource_ref(session_ref)?;
        if claimed_at < 0 {
            return Err("browser_archive_intent_invalid".to_owned());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin browser archive intent claim: {error}"))?;
        // `claimed` is strictly pre-actuation. The extension must durably arm
        // the attempt (claimed -> uncertain) before it may send the browser
        // command. A worker that disappears before that arm point therefore
        // leaves a safely reclaimable lease; an armed/uncertain attempt is
        // never reclaimed or replayed.
        let stale_before = claimed_at.saturating_sub(BROWSER_ARCHIVE_CLAIM_LEASE_MS);
        tx.execute(
            "UPDATE browser_session_archive_intents
             SET state = 'pending', execution_generation = NULL,
                 claimed_at = NULL, updated_at = ?1
             WHERE session_ref = ?2 AND state = 'claimed'
               AND claimed_at IS NOT NULL AND claimed_at <= ?3",
            params![claimed_at, session_ref, stale_before],
        )
        .map_err(|error| format!("cannot reclaim stale browser archive claim: {error}"))?;
        let source_digest = tx
            .query_row(
                "SELECT CASE WHEN canonical_user_text_sha256 = user_text_sha256
                        THEN user_text_sha256 ELSE '' END
                 FROM browser_source_turns WHERE session_ref = ?1",
                params![session_ref],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| format!("cannot read browser archive claim source turn: {error}"))?;
        let Some(source_digest) = source_digest else {
            tx.commit().map_err(|error| {
                format!("cannot commit empty browser archive intent claim: {error}")
            })?;
            return Ok(None);
        };
        let pending = tx
            .query_row(
                "SELECT archive_ref, endpoint_ref, provider, session_ref,
                        source_user_text_sha256, request_digest, idempotency_key_digest,
                        state, requested_generation, execution_generation, claim_attempt,
                        created_at, updated_at, claimed_at, completed_at
                 FROM browser_session_archive_intents
                 WHERE session_ref = ?1 AND source_user_text_sha256 = ?2 AND state = 'pending'",
                params![session_ref, source_digest],
                decode_browser_session_archive_intent_row,
            )
            .optional()
            .map_err(|error| format!("cannot read pending browser archive intent: {error}"))?;
        let Some(pending) = pending else {
            tx.commit().map_err(|error| {
                format!("cannot commit no-op browser archive intent claim: {error}")
            })?;
            return Ok(None);
        };
        let (kind, resource_generation) = tx
            .query_row(
                "SELECT r.kind, r.observation_generation
                 FROM browser_resources r
                 WHERE r.resource_ref = ?1 AND r.endpoint_ref = ?2 AND r.provider = ?3",
                params![session_ref, pending.endpoint_ref, pending.provider],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()
            .map_err(|error| format!("cannot read browser archive claim resource: {error}"))?
            .ok_or_else(|| "browser_resource_not_found".to_owned())?;
        if kind != "session" {
            return Err("browser_resource_kind_mismatch".to_owned());
        }
        require_current_browser_generation(
            &tx,
            &pending.endpoint_ref,
            &pending.provider,
            resource_generation,
        )?;
        let locator_generation = tx
            .query_row(
                "SELECT observation_generation FROM browser_resource_locators WHERE resource_ref = ?1",
                params![session_ref],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(|error| format!("cannot read browser archive claim locator: {error}"))?
            .ok_or_else(|| "browser_resource_locator_not_found".to_owned())?;
        if locator_generation != resource_generation {
            return Err("stale_capability_generation".to_owned());
        }
        let changed = tx
            .execute(
                "UPDATE browser_session_archive_intents
                 SET state = 'claimed', execution_generation = ?1,
                     claim_attempt = claim_attempt + 1,
                     claimed_at = ?2, updated_at = ?2
                 WHERE archive_ref = ?3 AND state = 'pending'",
                params![resource_generation, claimed_at, pending.archive_ref],
            )
            .map_err(|error| format!("cannot claim browser archive intent: {error}"))?;
        if changed != 1 {
            return Err("browser_archive_intent_claim_raced".to_owned());
        }
        let claimed = tx
            .query_row(
                "SELECT archive_ref, endpoint_ref, provider, session_ref,
                        source_user_text_sha256, request_digest, idempotency_key_digest,
                        state, requested_generation, execution_generation, claim_attempt,
                        created_at, updated_at, claimed_at, completed_at
                 FROM browser_session_archive_intents WHERE archive_ref = ?1",
                params![pending.archive_ref],
                decode_browser_session_archive_intent_row,
            )
            .map_err(|error| format!("cannot read claimed browser archive intent: {error}"))?;
        tx.commit()
            .map_err(|error| format!("cannot commit browser archive intent claim: {error}"))?;
        Ok(Some(claimed))
    }

    /// Durably fence an archive attempt immediately before browser actuation.
    ///
    /// Once this transition commits the attempt is deliberately no-replay: a
    /// crash after this point cannot prove whether the provider click happened,
    /// so recovery leaves it `uncertain`. Positive completion may still promote
    /// the exact attempt to `applied`; an explicit no-delivery response may put
    /// it back to `pending` for a later bounded trigger.
    pub fn begin_browser_session_archive_intent(
        &mut self,
        archive_ref: &str,
        execution_generation: i64,
        claim_attempt: i64,
        begun_at: i64,
    ) -> Result<BrowserSessionArchiveIntentRecord, String> {
        validate_browser_archive_ref(archive_ref)?;
        if execution_generation < 1 || claim_attempt < 1 || begun_at < 0 {
            return Err("browser_archive_intent_invalid".to_owned());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin browser archive actuation fence: {error}"))?;
        let current = tx
            .query_row(
                "SELECT archive_ref, endpoint_ref, provider, session_ref,
                        source_user_text_sha256, request_digest, idempotency_key_digest,
                        state, requested_generation, execution_generation, claim_attempt,
                        created_at, updated_at, claimed_at, completed_at
                 FROM browser_session_archive_intents WHERE archive_ref = ?1",
                params![archive_ref],
                decode_browser_session_archive_intent_row,
            )
            .optional()
            .map_err(|error| format!("cannot read browser archive actuation fence: {error}"))?
            .ok_or_else(|| "browser_archive_intent_not_found".to_owned())?;
        if current.execution_generation != Some(execution_generation)
            || current.claim_attempt != claim_attempt
        {
            return Err("browser_archive_intent_claim_conflict".to_owned());
        }
        if matches!(current.state.as_str(), "uncertain" | "applied") {
            return Err("browser_archive_intent_already_begun".to_owned());
        }
        if current.state != "claimed" {
            return Err("browser_archive_intent_not_claimed".to_owned());
        }
        let changed = tx
            .execute(
                "UPDATE browser_session_archive_intents
                 SET state = 'uncertain', updated_at = ?1
                 WHERE archive_ref = ?2 AND state = 'claimed'
                   AND execution_generation = ?3 AND claim_attempt = ?4",
                params![begun_at, archive_ref, execution_generation, claim_attempt],
            )
            .map_err(|error| format!("cannot fence browser archive actuation: {error}"))?;
        if changed != 1 {
            return Err("browser_archive_intent_begin_raced".to_owned());
        }
        let begun = tx
            .query_row(
                "SELECT archive_ref, endpoint_ref, provider, session_ref,
                        source_user_text_sha256, request_digest, idempotency_key_digest,
                        state, requested_generation, execution_generation, claim_attempt,
                        created_at, updated_at, claimed_at, completed_at
                 FROM browser_session_archive_intents WHERE archive_ref = ?1",
                params![archive_ref],
                decode_browser_session_archive_intent_row,
            )
            .map_err(|error| format!("cannot read begun browser archive intent: {error}"))?;
        tx.commit()
            .map_err(|error| format!("cannot commit browser archive actuation fence: {error}"))?;
        Ok(begun)
    }

    pub fn complete_browser_session_archive_intent(
        &mut self,
        archive_ref: &str,
        execution_generation: i64,
        claim_attempt: i64,
        delivery_state: BrowserDeliveryState,
        completed_at: i64,
    ) -> Result<BrowserSessionArchiveIntentRecord, String> {
        validate_browser_archive_ref(archive_ref)?;
        if execution_generation < 1 || claim_attempt < 1 || completed_at < 0 {
            return Err("browser_archive_intent_invalid".to_owned());
        }
        let (next_state, retryable) = match delivery_state {
            BrowserDeliveryState::Applied => ("applied", false),
            BrowserDeliveryState::Uncertain => ("uncertain", false),
            BrowserDeliveryState::NotApplied
            | BrowserDeliveryState::Rejected
            | BrowserDeliveryState::BrowserOffline
            | BrowserDeliveryState::ResourceUnavailable => ("pending", true),
            BrowserDeliveryState::Stopped => {
                return Err("browser_archive_intent_delivery_state_invalid".to_owned());
            }
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin browser archive intent completion: {error}"))?;
        let current = tx
            .query_row(
                "SELECT archive_ref, endpoint_ref, provider, session_ref,
                        source_user_text_sha256, request_digest, idempotency_key_digest,
                        state, requested_generation, execution_generation, claim_attempt,
                        created_at, updated_at, claimed_at, completed_at
                 FROM browser_session_archive_intents WHERE archive_ref = ?1",
                params![archive_ref],
                decode_browser_session_archive_intent_row,
            )
            .optional()
            .map_err(|error| format!("cannot read browser archive intent completion: {error}"))?
            .ok_or_else(|| "browser_archive_intent_not_found".to_owned())?;
        if current.execution_generation != Some(execution_generation)
            || current.claim_attempt != claim_attempt
        {
            return Err("browser_archive_intent_claim_conflict".to_owned());
        }
        if current.state == "applied" {
            tx.commit().map_err(|error| {
                format!("cannot commit replayed browser archive completion: {error}")
            })?;
            return Ok(current);
        }
        if !matches!(current.state.as_str(), "claimed" | "uncertain") {
            return Err("browser_archive_intent_not_claimed".to_owned());
        }
        // `claimed` is pre-actuation and may only return to pending. Any
        // terminal result must first pass through begin_* so a crash at the
        // browser boundary is durably no-replay.
        if current.state == "claimed" && !retryable {
            return Err("browser_archive_intent_not_begun".to_owned());
        }
        let changed = if retryable {
            tx.execute(
                "UPDATE browser_session_archive_intents
                 SET state = 'pending', execution_generation = NULL,
                     claimed_at = NULL, completed_at = NULL, updated_at = ?1
                 WHERE archive_ref = ?2 AND state IN ('claimed', 'uncertain')
                   AND execution_generation = ?3 AND claim_attempt = ?4",
                params![
                    completed_at,
                    archive_ref,
                    execution_generation,
                    claim_attempt
                ],
            )
        } else if next_state == "applied" {
            tx.execute(
                "UPDATE browser_session_archive_intents
                 SET state = 'applied', completed_at = ?1, updated_at = ?1
                 WHERE archive_ref = ?2 AND state = 'uncertain'
                   AND execution_generation = ?3 AND claim_attempt = ?4",
                params![
                    completed_at,
                    archive_ref,
                    execution_generation,
                    claim_attempt
                ],
            )
        } else {
            tx.execute(
                "UPDATE browser_session_archive_intents
                 SET completed_at = ?1, updated_at = ?1
                 WHERE archive_ref = ?2 AND state = 'uncertain'
                   AND execution_generation = ?3 AND claim_attempt = ?4",
                params![
                    completed_at,
                    archive_ref,
                    execution_generation,
                    claim_attempt
                ],
            )
        }
        .map_err(|error| format!("cannot complete browser archive intent: {error}"))?;
        if changed != 1 {
            return Err("browser_archive_intent_completion_raced".to_owned());
        }
        let completed = tx
            .query_row(
                "SELECT archive_ref, endpoint_ref, provider, session_ref,
                        source_user_text_sha256, request_digest, idempotency_key_digest,
                        state, requested_generation, execution_generation, claim_attempt,
                        created_at, updated_at, claimed_at, completed_at
                 FROM browser_session_archive_intents WHERE archive_ref = ?1",
                params![archive_ref],
                decode_browser_session_archive_intent_row,
            )
            .map_err(|error| format!("cannot read completed browser archive intent: {error}"))?;
        tx.commit()
            .map_err(|error| format!("cannot commit browser archive intent completion: {error}"))?;
        Ok(completed)
    }

    fn prune_browser_source_turns(&mut self, reference_at: i64) -> Result<(), String> {
        self.conn
            .execute(
                "DELETE FROM browser_source_turns WHERE observed_at < ?1",
                params![reference_at.saturating_sub(BROWSER_SOURCE_TURN_RETENTION_MS)],
            )
            .map_err(|error| format!("cannot prune browser source turns: {error}"))?;
        Ok(())
    }

    pub fn reserve_browser_session(
        &mut self,
        input: BrowserSessionReservationInput<'_>,
    ) -> Result<BrowserSessionReservation, String> {
        validate_browser_endpoint_ref(input.endpoint_ref)?;
        validate_browser_token(input.provider, 32, "provider")?;
        validate_browser_resource_ref(input.account_ref)?;
        if let Some(space_ref) = input.space_ref {
            validate_browser_resource_ref(space_ref)?;
        }
        validate_browser_ref_text(input.display_label, 256, "display_label")?;
        validate_browser_digest(input.idempotency_key_digest, "idempotency_key_digest")?;
        validate_browser_digest(input.request_digest, "request_digest")?;
        if input.expected_generation < 1 {
            return Err("browser_expected_generation_invalid".to_owned());
        }
        if input.created_at < 0 || input.expires_at <= input.created_at {
            return Err("browser_session_reservation_time_invalid".to_owned());
        }
        let account = self
            .browser_resource(input.account_ref)?
            .ok_or_else(|| "browser_resource_not_found".to_owned())?;
        if account.kind != "account"
            || account.endpoint_ref != input.endpoint_ref
            || account.provider != input.provider
            || account.observation_generation != input.expected_generation
        {
            return Err("browser_resource_scope_mismatch".to_owned());
        }
        if let Some(space_ref) = input.space_ref {
            let space = self
                .browser_resource(space_ref)?
                .ok_or_else(|| "browser_resource_not_found".to_owned())?;
            if space.kind != "space"
                || space.endpoint_ref != input.endpoint_ref
                || space.provider != input.provider
                || space.parent_ref.as_deref() != Some(input.account_ref)
                || space.observation_generation != input.expected_generation
            {
                return Err("browser_resource_scope_mismatch".to_owned());
            }
        }
        let provider_state = self
            .browser_provider_state(input.endpoint_ref, input.provider)?
            .ok_or_else(|| "browser_capability_unknown".to_owned())?;
        if provider_state.observation_generation != input.expected_generation {
            return Err("stale_capability_generation".to_owned());
        }
        let reservation_ref = browser_opaque_ref(
            "bsr_",
            &[
                "browser-session-reservation-v1",
                input.endpoint_ref,
                input.provider,
                input.idempotency_key_digest,
            ],
        );
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin browser session reservation: {error}"))?;
        if let Some(mut existing) = read_browser_session_reservation_by_key(
            &tx,
            input.endpoint_ref,
            input.provider,
            input.idempotency_key_digest,
        )? {
            if existing.request_digest.as_deref() != Some(input.request_digest)
                || existing.account_ref != input.account_ref
                || existing.space_ref.as_deref() != input.space_ref
                || existing.display_label != input.display_label
                || existing.expected_generation != input.expected_generation
            {
                return Err("browser_session_idempotency_conflict".to_owned());
            }
            if existing.state == "pending" && existing.expires_at <= input.created_at {
                tx.execute(
                    "UPDATE browser_session_reservations
                     SET state = 'expired', updated_at = MAX(updated_at, ?2)
                     WHERE reservation_ref = ?1 AND state = 'pending'",
                    params![existing.reservation_ref, input.created_at],
                )
                .map_err(|error| format!("cannot expire browser session reservation: {error}"))?;
                existing = read_browser_session_reservation_by_ref(&tx, &reservation_ref)?
                    .ok_or_else(|| "browser_session_reservation_not_found".to_owned())?;
            }
            tx.commit().map_err(|error| {
                format!("cannot commit existing browser session reservation: {error}")
            })?;
            return Ok(BrowserSessionReservation::Existing(existing));
        }
        tx.execute(
            "INSERT INTO browser_session_reservations(
                reservation_ref, endpoint_ref, provider, account_ref, space_ref,
                display_label, expected_generation, idempotency_key_digest,
                request_digest, delivery_state, state, session_ref, created_at, updated_at, expires_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'not_applied', 'pending', NULL, ?10, ?10, ?11)",
            params![
                reservation_ref,
                input.endpoint_ref,
                input.provider,
                input.account_ref,
                input.space_ref,
                input.display_label,
                input.expected_generation,
                input.idempotency_key_digest,
                input.request_digest,
                input.created_at,
                input.expires_at,
            ],
        )
        .map_err(|error| format!("cannot reserve browser session: {error}"))?;
        let record = read_browser_session_reservation_by_ref(&tx, &reservation_ref)?
            .ok_or_else(|| "browser_session_reservation_not_found".to_owned())?;
        tx.commit()
            .map_err(|error| format!("cannot commit browser session reservation: {error}"))?;
        Ok(BrowserSessionReservation::Reserved(record))
    }

    pub fn browser_session_reservation(
        &self,
        reservation_ref: &str,
    ) -> Result<Option<BrowserSessionReservationRecord>, String> {
        validate_browser_session_reservation_ref(reservation_ref)?;
        self.conn
            .query_row(
                "SELECT reservation_ref, endpoint_ref, provider, account_ref, space_ref,
                        display_label, expected_generation, idempotency_key_digest,
                        request_digest, delivery_state, state, session_ref, created_at, updated_at,
                        expires_at, accepted_user_message_ref
                 FROM browser_session_reservations WHERE reservation_ref = ?1",
                params![reservation_ref],
                decode_browser_session_reservation,
            )
            .optional()
            .map_err(|error| format!("cannot inspect browser session reservation: {error}"))
    }

    /// Update one session reservation's delivery state and durably record the
    /// exact accepted provider user-message ref as soon as provider acceptance is
    /// proven. An exact accepted ref may coexist with `uncertain` while Browser
    /// Registry materialization catches up; it does not make the reservation
    /// applied by itself. Once the same reservation is strictly materialized, the
    /// caller may atomically promote it to `applied` without re-actuating. A
    /// different accepted ref for an already-recorded reservation fails closed.
    pub fn update_browser_session_reservation_delivery(
        &mut self,
        reservation_ref: &str,
        expected_generation: i64,
        delivery_state: BrowserDeliveryState,
        accepted_user_message_ref: Option<&str>,
        updated_at: i64,
    ) -> Result<BrowserSessionReservationRecord, String> {
        validate_browser_session_reservation_ref(reservation_ref)?;
        if expected_generation < 1 {
            return Err("browser_expected_generation_invalid".to_owned());
        }
        if updated_at < 0 {
            return Err("browser_updated_at_invalid".to_owned());
        }
        if let Some(accepted) = accepted_user_message_ref {
            validate_browser_ref_text(accepted, 512, "accepted_user_message_ref")?;
            if !matches!(
                delivery_state,
                BrowserDeliveryState::Applied | BrowserDeliveryState::Uncertain
            ) {
                return Err("browser_session_accepted_message_not_applied".to_owned());
            }
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin browser session delivery update: {error}"))?;
        let current = read_browser_session_reservation_by_ref(&tx, reservation_ref)?
            .ok_or_else(|| "browser_session_reservation_not_found".to_owned())?;
        if current.expected_generation != expected_generation {
            return Err("stale_capability_generation".to_owned());
        }
        require_current_browser_generation(
            &tx,
            &current.endpoint_ref,
            &current.provider,
            expected_generation,
        )?;
        if matches!(current.state.as_str(), "cancelled" | "expired") {
            return Err("browser_session_reservation_not_pending".to_owned());
        }
        if let Some(accepted) = accepted_user_message_ref
            && current
                .accepted_user_message_ref
                .as_deref()
                .is_some_and(|existing| existing != accepted)
        {
            return Err("browser_session_accepted_message_conflict".to_owned());
        }
        let effective_accepted = accepted_user_message_ref
            .map(str::to_owned)
            .or_else(|| current.accepted_user_message_ref.clone());
        tx.execute(
            "UPDATE browser_session_reservations
             SET delivery_state = ?2, accepted_user_message_ref = ?3,
                 updated_at = MAX(updated_at, ?4)
             WHERE reservation_ref = ?1",
            params![
                reservation_ref,
                delivery_state.as_str(),
                effective_accepted,
                updated_at
            ],
        )
        .map_err(|error| format!("cannot update browser session delivery state: {error}"))?;
        let record = read_browser_session_reservation_by_ref(&tx, reservation_ref)?
            .ok_or_else(|| "browser_session_reservation_not_found".to_owned())?;
        tx.commit()
            .map_err(|error| format!("cannot commit browser session delivery update: {error}"))?;
        Ok(record)
    }

    /// Record the first user turn of a proven `session.create` as its new
    /// session's current source-turn evidence (#846).
    ///
    /// A herdr-created conversation is opened as a background/owned tab, so it
    /// never runs the visible-tab DOM turn watcher that reports
    /// `source_turn.observe`. Without this row a ChatGPT-side
    /// `agent.task.dispatch` carrying that very turn answers
    /// `source_turn_not_found`, so no parent session is bound, #837 never
    /// attaches an `hc:auto:*` continuity chain, and 接力 stays unavailable for
    /// exactly the dispatch-bound case #834/#837 targeted.
    ///
    /// The create's own settlement is what makes the write trustworthy:
    /// `applied` delivery already required the exact accepted provider message
    /// plus the runtime-re-verified text digest of the created message, and a
    /// materialized reservation names the session that message landed in. Every
    /// fence is re-checked here inside one transaction. A refused fence writes
    /// nothing and reports `Ok(false)`, so a conversation whose evidence cannot
    /// be proven simply stays unbindable instead of binding unproven evidence.
    ///
    /// `observed_at` is monotonic per session: a later observation always wins,
    /// so a late create settlement can never overwrite fresher turn evidence.
    pub fn record_browser_session_create_source_turn(
        &mut self,
        reservation_ref: &str,
        source_turn: BrowserDispatchSourceTurn<'_>,
    ) -> Result<bool, String> {
        validate_browser_session_reservation_ref(reservation_ref)?;
        validate_browser_resource_ref(source_turn.session_ref)?;
        if !is_browser_digest(source_turn.user_text_sha256) || source_turn.observed_at < 0 {
            return Err("browser_current_turn_invalid".to_owned());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin browser create source turn: {error}"))?;
        let reservation = read_browser_session_reservation_by_ref(&tx, reservation_ref)?
            .ok_or_else(|| "browser_session_reservation_not_found".to_owned())?;
        let fenced = reservation.state == "materialized"
            && reservation.delivery_state == BrowserDeliveryState::Applied.as_str()
            && reservation.session_ref.as_deref() == Some(source_turn.session_ref)
            && require_current_browser_generation(
                &tx,
                &reservation.endpoint_ref,
                &reservation.provider,
                reservation.expected_generation,
            )
            .is_ok()
            && require_browser_session_target(
                &tx,
                &reservation.endpoint_ref,
                &reservation.provider,
                source_turn.session_ref,
                reservation.expected_generation,
            )
            .is_ok()
            && require_browser_session_account_lineage(
                &tx,
                &reservation.endpoint_ref,
                &reservation.provider,
                source_turn.session_ref,
                reservation.expected_generation,
            )
            .is_ok();
        if !fenced {
            tx.commit()
                .map_err(|error| format!("cannot commit browser create source turn: {error}"))?;
            return Ok(false);
        }
        write_browser_source_turn(
            &tx,
            source_turn.session_ref,
            reservation.expected_generation,
            source_turn.user_text_sha256,
            source_turn.observed_at,
        )?;
        tx.commit()
            .map_err(|error| format!("cannot commit browser create source turn: {error}"))?;
        Ok(true)
    }

    pub fn materialize_browser_session_reservation(
        &mut self,
        reservation_ref: &str,
        session_ref: &str,
        updated_at: i64,
    ) -> Result<BrowserSessionReservationRecord, String> {
        validate_browser_session_reservation_ref(reservation_ref)?;
        validate_browser_resource_ref(session_ref)?;
        if updated_at < 0 {
            return Err("browser_updated_at_invalid".to_owned());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin browser session materialization: {error}"))?;
        let reservation = read_browser_session_reservation_by_ref(&tx, reservation_ref)?
            .ok_or_else(|| "browser_session_reservation_not_found".to_owned())?;
        if reservation.state == "materialized" {
            if reservation.session_ref.as_deref() != Some(session_ref) {
                return Err("browser_session_materialization_conflict".to_owned());
            }
            tx.commit().map_err(|error| {
                format!("cannot commit existing browser session materialization: {error}")
            })?;
            return Ok(reservation);
        }
        if reservation.state != "pending" {
            return Err("browser_session_reservation_not_pending".to_owned());
        }
        if reservation.expires_at <= updated_at {
            return Err("browser_session_reservation_expired".to_owned());
        }
        require_current_browser_generation(
            &tx,
            &reservation.endpoint_ref,
            &reservation.provider,
            reservation.expected_generation,
        )?;
        let session = tx
            .query_row(
                "SELECT endpoint_ref, provider, kind, parent_ref, observation_generation
                 FROM browser_resources WHERE resource_ref = ?1",
                params![session_ref],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| format!("cannot inspect materialized browser session: {error}"))?
            .ok_or_else(|| "browser_resource_not_found".to_owned())?;
        let expected_parent = reservation
            .space_ref
            .as_deref()
            .unwrap_or(&reservation.account_ref);
        if session.0 != reservation.endpoint_ref
            || session.1 != reservation.provider
            || session.2 != "session"
            || session.3 != expected_parent
            || session.4 != reservation.expected_generation
        {
            return Err("browser_session_materialization_scope_mismatch".to_owned());
        }
        let locator_generation = tx
            .query_row(
                "SELECT observation_generation FROM browser_resource_locators WHERE resource_ref = ?1",
                params![session_ref],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(|error| format!("cannot inspect materialized browser session locator: {error}"))?;
        if locator_generation != Some(reservation.expected_generation) {
            return Err("browser_session_materialization_locator_missing".to_owned());
        }
        tx.execute(
            "UPDATE browser_resources
             SET display_label = COALESCE(display_label, ?2)
             WHERE resource_ref = ?1",
            params![session_ref, reservation.display_label],
        )
        .map_err(|error| format!("cannot project browser session display label: {error}"))?;
        let changed = tx
            .execute(
                "UPDATE browser_session_reservations
                 SET state = 'materialized', session_ref = ?2, updated_at = MAX(updated_at, ?3)
                 WHERE reservation_ref = ?1 AND state = 'pending'",
                params![reservation_ref, session_ref, updated_at],
            )
            .map_err(|error| format!("cannot materialize browser session reservation: {error}"))?;
        if changed != 1 {
            return Err("browser_session_materialization_raced".to_owned());
        }
        let materialized = read_browser_session_reservation_by_ref(&tx, reservation_ref)?
            .ok_or_else(|| "browser_session_reservation_not_found".to_owned())?;
        tx.commit()
            .map_err(|error| format!("cannot commit browser session materialization: {error}"))?;
        Ok(materialized)
    }

    pub fn browser_resource(
        &self,
        resource_ref: &str,
    ) -> Result<Option<BrowserResourceRecord>, String> {
        validate_browser_resource_ref(resource_ref)?;
        self.conn
            .query_row(
                "SELECT resource_ref, endpoint_ref, provider, kind, parent_ref,
                        native_identity_sha256, display_label, observation_generation,
                        first_observed_at, last_observed_at
                 FROM browser_resources WHERE resource_ref = ?1",
                params![resource_ref],
                decode_browser_resource,
            )
            .optional()
            .map_err(|error| format!("cannot inspect browser resource: {error}"))
    }

    pub fn browser_resources(
        &self,
        endpoint_ref: Option<&str>,
        provider: Option<&str>,
        kind: Option<&str>,
        parent_ref: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BrowserResourceRecord>, String> {
        if let Some(value) = endpoint_ref {
            validate_browser_endpoint_ref(value)?;
        }
        if let Some(value) = provider {
            validate_browser_token(value, 32, "provider")?;
        }
        if let Some(value) = kind {
            validate_browser_resource_kind(value)?;
        }
        if let Some(value) = parent_ref {
            validate_browser_resource_ref(value)?;
        }
        let limit = i64::try_from(limit.clamp(1, 64)).unwrap_or(64);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT resource_ref, endpoint_ref, provider, kind, parent_ref,
                        native_identity_sha256, display_label, observation_generation,
                        first_observed_at, last_observed_at
                 FROM browser_resources
                 WHERE (?1 IS NULL OR endpoint_ref = ?1)
                   AND (?2 IS NULL OR provider = ?2)
                   AND (?3 IS NULL OR kind = ?3)
                   AND (?4 IS NULL OR parent_ref = ?4)
                 ORDER BY last_observed_at DESC, resource_ref
                 LIMIT ?5",
            )
            .map_err(|error| format!("cannot prepare browser resource list: {error}"))?;
        let rows = stmt
            .query_map(
                params![endpoint_ref, provider, kind, parent_ref, limit],
                decode_browser_resource,
            )
            .map_err(|error| format!("cannot list browser resources: {error}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot decode browser resources: {error}"))
    }

    pub fn resolve_browser_resource(
        &self,
        input: BrowserResourceResolveInput<'_>,
    ) -> Result<BrowserResourceRecord, String> {
        validate_browser_endpoint_ref(input.endpoint_ref)?;
        validate_browser_token(input.provider, 32, "provider")?;
        validate_browser_resource_kind(input.kind)?;
        if let Some(parent_ref) = input.parent_ref {
            validate_browser_resource_ref(parent_ref)?;
        }
        if let Some(label) = input.display_label {
            validate_browser_ref_text(label, 256, "display_label")?;
        }
        let provider_state = self
            .browser_provider_state(input.endpoint_ref, input.provider)?
            .ok_or_else(|| "browser_capability_unknown".to_owned())?;
        if input
            .expected_observation_generation
            .is_some_and(|expected| expected != provider_state.observation_generation)
        {
            return Err("stale_capability_generation".to_owned());
        }
        let parent_ref = input.parent_ref.unwrap_or("");
        let mut stmt = self
            .conn
            .prepare(
                "SELECT resource_ref, endpoint_ref, provider, kind, parent_ref,
                        native_identity_sha256, display_label, observation_generation,
                        first_observed_at, last_observed_at
                 FROM browser_resources
                 WHERE endpoint_ref = ?1 AND provider = ?2 AND kind = ?3
                   AND parent_ref = ?4
                   AND (?5 IS NULL OR display_label = ?5)
                   AND observation_generation = ?6
                 ORDER BY resource_ref
                 LIMIT 2",
            )
            .map_err(|error| format!("cannot prepare browser resource resolution: {error}"))?;
        let rows = stmt
            .query_map(
                params![
                    input.endpoint_ref,
                    input.provider,
                    input.kind,
                    parent_ref,
                    input.display_label,
                    provider_state.observation_generation,
                ],
                decode_browser_resource,
            )
            .map_err(|error| format!("cannot resolve browser resource: {error}"))?;
        let matches = rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot decode browser resource resolution: {error}"))?;
        match matches.as_slice() {
            [] => Err("browser_resource_not_found".to_owned()),
            [record] => Ok(record.clone()),
            _ => Err("browser_resource_ambiguous".to_owned()),
        }
    }

    pub fn reserve_browser_dispatch(
        &mut self,
        input: BrowserDispatchReserveInput<'_>,
    ) -> Result<BrowserDispatchReservation, String> {
        validate_browser_endpoint_ref(input.endpoint_ref)?;
        validate_browser_token(input.provider, 32, "provider")?;
        validate_browser_token(input.operation, 64, "dispatch_operation")?;
        validate_browser_resource_ref(input.target_session_ref)?;
        validate_browser_digest(input.request_digest, "request_digest")?;
        validate_browser_digest(input.message_digest, "message_digest")?;
        if let Some(canonical_digest) = input.message_canonical_digest {
            validate_browser_digest(canonical_digest, "message_canonical_digest")?;
        }
        validate_browser_digest(input.idempotency_key_digest, "idempotency_key_digest")?;
        if let Some(parent_dispatch_id) = input.parent_dispatch_id {
            validate_browser_dispatch_id(parent_dispatch_id)?;
        }
        let (
            authorization_principal_ref,
            authorization_connector_id,
            authorization_grant_generation,
        ) = match input.authorization {
            Some(authorization) => {
                if !authorization.connector_id.starts_with("conn_")
                    || authorization.connector_id.len() < 13
                    || authorization.connector_id.len() > 133
                    || !authorization.connector_id[5..]
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
                    || authorization.principal_ref
                        != format!("connector:{}", authorization.connector_id)
                    || authorization.principal_ref.len() > 160
                    || authorization.grant_generation < 1
                {
                    return Err("browser_dispatch_authorization_invalid".to_owned());
                }
                (
                    Some(authorization.principal_ref),
                    Some(authorization.connector_id),
                    Some(authorization.grant_generation),
                )
            }
            None => (None, None, None),
        };
        if input.expected_generation < 1 {
            return Err("browser_expected_generation_invalid".to_owned());
        }
        if input.created_at < 0 {
            return Err("browser_created_at_invalid".to_owned());
        }
        if let Some(reasoning_effort) = input.reasoning_effort
            && !matches!(reasoning_effort, "economy" | "balanced" | "thorough")
        {
            return Err("browser_reasoning_effort_invalid".to_owned());
        }
        let required_apps_json = normalize_browser_required_apps(input.required_apps)?;
        if let Some(work_chain_id) = input.work_chain_id {
            validate_browser_work_chain_id(work_chain_id)?;
        }
        if let Some(lane_id) = input.lane_id {
            validate_browser_lane_id(lane_id)?;
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin browser dispatch reservation: {error}"))?;
        let dispatch_id = browser_opaque_ref(
            "bd_",
            &[
                "browser-dispatch-v1",
                input.endpoint_ref,
                input.provider,
                input.operation,
                input.idempotency_key_digest,
            ],
        );
        if let Some(existing) = read_browser_dispatch_by_scope(
            &tx,
            input.endpoint_ref,
            input.provider,
            input.operation,
            input.idempotency_key_digest,
        )? {
            if existing.dispatch_id != dispatch_id
                || existing.target_session_ref != input.target_session_ref
                || existing.request_digest != input.request_digest
                || existing.message_digest != input.message_digest
                // A legacy row has no canonical digest. It is not a conflict for
                // the same request to start supplying one: the legacy row is kept
                // and reconciles raw-only rather than being treated as a
                // different request.
                || existing
                    .message_canonical_digest
                    .as_deref()
                    .is_some_and(|existing| Some(existing) != input.message_canonical_digest)
                || existing.reasoning_effort.as_deref() != input.reasoning_effort
                || existing.required_apps_json != required_apps_json
                || existing.expected_generation != input.expected_generation
                || existing.parent_dispatch_id.as_deref() != input.parent_dispatch_id
                || existing.authorization_principal_ref.as_deref() != authorization_principal_ref
                || existing.authorization_connector_id.as_deref() != authorization_connector_id
                || existing.authorization_grant_generation != authorization_grant_generation
                || existing.work_chain_id.as_deref() != input.work_chain_id
                || existing.lane_id.as_deref() != input.lane_id
            {
                return Err("browser_dispatch_idempotency_conflict".to_owned());
            }
            let record = decode_browser_dispatch(existing)?;
            tx.commit().map_err(|error| {
                format!("cannot commit existing browser dispatch reservation: {error}")
            })?;
            return Ok(BrowserDispatchReservation::Existing(record));
        }
        require_current_browser_generation(
            &tx,
            input.endpoint_ref,
            input.provider,
            input.expected_generation,
        )?;
        require_browser_session_target(
            &tx,
            input.endpoint_ref,
            input.provider,
            input.target_session_ref,
            input.expected_generation,
        )?;
        if let Some(parent_dispatch_id) = input.parent_dispatch_id {
            let parent = read_browser_dispatch_by_ref(&tx, parent_dispatch_id)?
                .ok_or_else(|| "browser_parent_dispatch_not_found".to_owned())?;
            if parent.endpoint_ref != input.endpoint_ref
                || parent.provider != input.provider
                || parent.target_session_ref != input.target_session_ref
                || parent.expected_generation != input.expected_generation
            {
                return Err("browser_parent_dispatch_scope_mismatch".to_owned());
            }
        }
        tx.execute(
            "INSERT INTO browser_dispatches(
                    dispatch_id, endpoint_ref, provider, operation,
                    target_session_ref, request_digest, message_digest,
                    reasoning_effort, required_apps_json, expected_generation,
                    idempotency_key_digest, parent_dispatch_id,
                    authorization_principal_ref, authorization_connector_id,
                    authorization_grant_generation, delivery_state, generation_owner,
                    work_chain_id, lane_id, created_at, updated_at,
                    message_canonical_digest
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                    ?13, ?14, ?15, 'not_applied', NULL, ?16, ?17, ?18, ?18, ?19
                 )",
            params![
                dispatch_id,
                input.endpoint_ref,
                input.provider,
                input.operation,
                input.target_session_ref,
                input.request_digest,
                input.message_digest,
                input.reasoning_effort,
                required_apps_json,
                input.expected_generation,
                input.idempotency_key_digest,
                input.parent_dispatch_id,
                authorization_principal_ref,
                authorization_connector_id,
                authorization_grant_generation,
                input.work_chain_id,
                input.lane_id,
                input.created_at,
                input.message_canonical_digest,
            ],
        )
        .map_err(|error| format!("cannot reserve browser dispatch: {error}"))?;
        let record = read_browser_dispatch_by_ref(&tx, &dispatch_id)?
            .ok_or_else(|| "browser dispatch reservation has no authoritative row".to_owned())
            .and_then(decode_browser_dispatch)?;
        tx.commit()
            .map_err(|error| format!("cannot commit browser dispatch reservation: {error}"))?;
        Ok(BrowserDispatchReservation::Reserved(record))
    }

    pub fn browser_dispatch(
        &self,
        dispatch_id: &str,
    ) -> Result<Option<BrowserDispatchRecord>, String> {
        validate_browser_dispatch_id(dispatch_id)?;
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|error| format!("cannot begin browser dispatch read: {error}"))?;
        let record = read_browser_dispatch_by_ref(&tx, dispatch_id)?
            .map(decode_browser_dispatch)
            .transpose()?;
        tx.commit()
            .map_err(|error| format!("cannot commit browser dispatch read: {error}"))?;
        Ok(record)
    }

    /// Recover the latest unfinished, proven assignment for a reopened browser
    /// session. This reads the existing dispatch ledger; it creates no job.
    pub fn pending_browser_dispatch_for_session(
        &self,
        session_ref: &str,
    ) -> Result<Option<BrowserDispatchRecord>, String> {
        validate_browser_resource_ref(session_ref)?;
        let dispatch_id: Option<String> = self
            .conn
            .query_row(
                "SELECT dispatch_id FROM browser_dispatches
             WHERE target_session_ref = ?1 AND operation = 'browser_dispatch.submit'
               AND delivery_state = 'applied' AND accepted_user_message_ref IS NOT NULL
               AND result_settled_at IS NULL
             ORDER BY created_at DESC, dispatch_id DESC LIMIT 1",
                params![session_ref],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| format!("cannot read pending browser dispatch: {error}"))?;
        match dispatch_id {
            Some(dispatch_id) => self.browser_dispatch(&dispatch_id),
            None => Ok(None),
        }
    }

    /// Digests of recent prior `uncertain` `browser_dispatch.submit` rows on
    /// `session_ref`, excluding `exclude_dispatch_id` and non-`uncertain`
    /// (`resource_unavailable` / `rejected`) rows. Used only to clear a
    /// residual composer draft that provably matches a prior uncertain Herdr
    /// automation dispatch on the same session.
    pub fn unaccepted_browser_dispatch_digests_for_session(
        &self,
        session_ref: &str,
        exclude_dispatch_id: &str,
        limit: usize,
    ) -> Result<Vec<(String, Option<String>)>, String> {
        validate_browser_resource_ref(session_ref)?;
        validate_browser_dispatch_id(exclude_dispatch_id)?;
        let limit = i64::try_from(limit.clamp(1, 16)).unwrap_or(8);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT message_digest, message_canonical_digest
                 FROM browser_dispatches
                 WHERE target_session_ref = ?1
                   AND dispatch_id != ?2
                   AND operation = 'browser_dispatch.submit'
                   AND delivery_state = 'uncertain'
                 ORDER BY created_at DESC, dispatch_id DESC
                 LIMIT ?3",
            )
            .map_err(|error| format!("cannot prepare unaccepted dispatch digest query: {error}"))?;
        let rows = stmt
            .query_map(params![session_ref, exclude_dispatch_id, limit], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .map_err(|error| format!("cannot read unaccepted dispatch digests: {error}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot decode unaccepted dispatch digests: {error}"))
    }

    /// Whether another already-applied `browser_dispatch.submit` on the same
    /// session already owns `accepted_user_message_ref`. Prevents live DOM
    /// reconciliation from attributing an older applied turn to a newer
    /// uncertain dispatch with identical message text.
    pub fn browser_session_has_other_applied_dispatch_with_message_ref(
        &self,
        session_ref: &str,
        exclude_dispatch_id: &str,
        accepted_user_message_ref: &str,
    ) -> Result<bool, String> {
        validate_browser_resource_ref(session_ref)?;
        validate_browser_dispatch_id(exclude_dispatch_id)?;
        validate_browser_ref_text(accepted_user_message_ref, 512, "accepted_user_message_ref")?;
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM browser_dispatches
                 WHERE target_session_ref = ?1
                   AND dispatch_id != ?2
                   AND operation = 'browser_dispatch.submit'
                   AND delivery_state = 'applied'
                   AND accepted_user_message_ref = ?3
                 LIMIT 1",
                params![session_ref, exclude_dispatch_id, accepted_user_message_ref],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| format!("cannot inspect applied dispatch message ref: {error}"))?;
        Ok(found.is_some())
    }

    /// Read-only fanout view: every dispatch already recorded for one work
    /// chain, oldest first, bounded. Reads the existing dispatch ledger only.
    pub fn browser_dispatches_for_work_chain(
        &self,
        work_chain_id: &str,
        limit: usize,
    ) -> Result<Vec<BrowserDispatchRecord>, String> {
        validate_browser_work_chain_id(work_chain_id)?;
        let ids = self
            .conn
            .prepare(
                "SELECT dispatch_id FROM browser_dispatches
                 WHERE work_chain_id = ?1
                 ORDER BY created_at ASC, dispatch_id ASC LIMIT ?2",
            )
            .map_err(|error| format!("cannot prepare fanout read: {error}"))?
            .query_map(params![work_chain_id, limit as i64], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|error| format!("cannot read fanout dispatches: {error}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot decode fanout dispatches: {error}"))?;
        let mut records = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(record) = self.browser_dispatch(&id)? {
                records.push(record);
            }
        }
        Ok(records)
    }

    pub fn latest_browser_dispatch_for_session(
        &self,
        session_ref: &str,
    ) -> Result<Option<BrowserDispatchRecord>, String> {
        validate_browser_resource_ref(session_ref)?;
        let dispatch_id: Option<String> = self
            .conn
            .query_row(
                "SELECT dispatch_id FROM browser_dispatches
                 WHERE target_session_ref = ?1 AND operation = 'browser_dispatch.submit'
                 ORDER BY created_at DESC, dispatch_id DESC LIMIT 1",
                params![session_ref],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| format!("cannot read latest browser dispatch: {error}"))?;
        match dispatch_id {
            Some(dispatch_id) => self.browser_dispatch(&dispatch_id),
            None => Ok(None),
        }
    }

    /// Durably record the exact accepted provider user-message ref for one
    /// already-applied `browser_dispatch.submit`. Generation-fenced and
    /// idempotent: the same ref replays cleanly, a different ref for an
    /// already-recorded dispatch fails closed.
    pub fn record_browser_dispatch_accepted_message(
        &mut self,
        dispatch_id: &str,
        expected_generation: i64,
        accepted_user_message_ref: &str,
        updated_at: i64,
    ) -> Result<BrowserDispatchRecord, String> {
        validate_browser_dispatch_id(dispatch_id)?;
        validate_browser_ref_text(accepted_user_message_ref, 512, "accepted_user_message_ref")?;
        if expected_generation < 1 {
            return Err("browser_expected_generation_invalid".to_owned());
        }
        if updated_at < 0 {
            return Err("browser_updated_at_invalid".to_owned());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin browser dispatch message record: {error}"))?;
        let current = read_browser_dispatch_by_ref(&tx, dispatch_id)?
            .ok_or_else(|| "browser_dispatch_not_found".to_owned())?;
        if current.expected_generation != expected_generation {
            return Err("stale_capability_generation".to_owned());
        }
        if current.delivery_state != BrowserDeliveryState::Applied.as_str()
            || current.generation_owner != Some(expected_generation)
            || current.operation != "browser_dispatch.submit"
        {
            return Err("browser_dispatch_not_applied".to_owned());
        }
        if let Some(existing) = current.accepted_user_message_ref.as_deref() {
            if existing == accepted_user_message_ref {
                let record = decode_browser_dispatch(current)?;
                tx.commit().map_err(|error| {
                    format!("cannot commit existing browser dispatch message record: {error}")
                })?;
                return Ok(record);
            }
            return Err("browser_dispatch_accepted_message_conflict".to_owned());
        }
        let changed = tx
            .execute(
                "UPDATE browser_dispatches
                 SET accepted_user_message_ref = ?2, updated_at = MAX(updated_at, ?3)
                 WHERE dispatch_id = ?1 AND expected_generation = ?4
                   AND accepted_user_message_ref IS NULL",
                params![
                    dispatch_id,
                    accepted_user_message_ref,
                    updated_at,
                    expected_generation
                ],
            )
            .map_err(|error| format!("cannot record browser dispatch accepted message: {error}"))?;
        if changed != 1 {
            return Err("browser_dispatch_message_raced".to_owned());
        }
        let record = read_browser_dispatch_by_ref(&tx, dispatch_id)?
            .ok_or_else(|| "browser_dispatch_not_found".to_owned())
            .and_then(decode_browser_dispatch)?;
        tx.commit()
            .map_err(|error| format!("cannot commit browser dispatch message record: {error}"))?;
        Ok(record)
    }

    pub fn update_browser_dispatch(
        &mut self,
        input: BrowserDispatchUpdateInput<'_>,
    ) -> Result<BrowserDispatchRecord, String> {
        validate_browser_dispatch_id(input.dispatch_id)?;
        if input.expected_generation < 1 {
            return Err("browser_expected_generation_invalid".to_owned());
        }
        if input
            .generation_owner
            .is_some_and(|owner| owner != input.expected_generation)
        {
            return Err("browser_generation_owner_mismatch".to_owned());
        }
        if input.updated_at < 0 {
            return Err("browser_updated_at_invalid".to_owned());
        }
        if let Some(accepted) = input.accepted_user_message_ref {
            validate_browser_ref_text(accepted, 512, "accepted_user_message_ref")?;
            if input.delivery_state != BrowserDeliveryState::Applied {
                return Err("browser_dispatch_accepted_message_not_applied".to_owned());
            }
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin browser dispatch update: {error}"))?;
        let current = read_browser_dispatch_by_ref(&tx, input.dispatch_id)?
            .ok_or_else(|| "browser_dispatch_not_found".to_owned())?;
        require_current_browser_generation(
            &tx,
            &current.endpoint_ref,
            &current.provider,
            input.expected_generation,
        )?;
        if current.expected_generation != input.expected_generation {
            return Err("stale_capability_generation".to_owned());
        }
        if current.delivery_state == BrowserDeliveryState::Stopped.as_str()
            || (current.result_assistant_message_ref.is_some()
                && current.result_settled_at.is_some())
        {
            return Err("browser_dispatch_already_settled".to_owned());
        }
        if let Some(accepted) = input.accepted_user_message_ref
            && current
                .accepted_user_message_ref
                .as_deref()
                .is_some_and(|existing| existing != accepted)
        {
            return Err("browser_dispatch_accepted_message_conflict".to_owned());
        }
        let changed = tx
            .execute(
                "UPDATE browser_dispatches
                 SET delivery_state = ?2, generation_owner = ?3,
                     accepted_user_message_ref = COALESCE(?6, accepted_user_message_ref),
                     updated_at = MAX(updated_at, ?4)
                 WHERE dispatch_id = ?1
                   AND expected_generation = ?5
                   AND delivery_state != 'stopped'
                   AND result_assistant_message_ref IS NULL
                   AND result_settled_at IS NULL",
                params![
                    input.dispatch_id,
                    input.delivery_state.as_str(),
                    input.generation_owner,
                    input.updated_at,
                    input.expected_generation,
                    input.accepted_user_message_ref,
                ],
            )
            .map_err(|error| format!("cannot update browser dispatch: {error}"))?;
        if changed != 1 {
            return Err("stale_capability_generation".to_owned());
        }
        let record = read_browser_dispatch_by_ref(&tx, input.dispatch_id)?
            .ok_or_else(|| "browser_dispatch_not_found".to_owned())
            .and_then(decode_browser_dispatch)?;
        tx.commit()
            .map_err(|error| format!("cannot commit browser dispatch update: {error}"))?;
        Ok(record)
    }

    pub fn settle_uncertain_browser_dispatch(
        &mut self,
        input: BrowserDispatchUpdateInput<'_>,
    ) -> Result<BrowserDispatchRecord, String> {
        self.settle_browser_dispatch(input, None)
    }

    /// Settle one uncertain dispatch and, for a proven `applied`
    /// `browser_dispatch.submit`, record the delivered user turn as its target
    /// session's source-turn evidence in the same transaction.
    ///
    /// The evidence and the settlement become visible together, so a later
    /// WebChat dispatch can never observe an applied submit whose trusted turn is
    /// still missing. Every evidence fence (submit operation, exact target
    /// session, session/provider generation, account lineage) is checked inside
    /// that transaction. When a fence refuses, nothing is settled and nothing is
    /// written: the returned record is the still-`uncertain` row the
    /// pre-actuation claim recorded, so the response can state `uncertain`
    /// instead of a rejection the store does not hold.
    pub fn settle_browser_dispatch_with_source_turn(
        &mut self,
        input: BrowserDispatchUpdateInput<'_>,
        source_turn: BrowserDispatchSourceTurn<'_>,
    ) -> Result<BrowserDispatchRecord, String> {
        self.settle_browser_dispatch(input, Some(source_turn))
    }

    fn settle_browser_dispatch(
        &mut self,
        input: BrowserDispatchUpdateInput<'_>,
        source_turn: Option<BrowserDispatchSourceTurn<'_>>,
    ) -> Result<BrowserDispatchRecord, String> {
        validate_browser_dispatch_id(input.dispatch_id)?;
        if input.expected_generation < 1 {
            return Err("browser_expected_generation_invalid".to_owned());
        }
        if input.delivery_state == BrowserDeliveryState::Uncertain {
            return Err("browser_dispatch_settlement_not_terminal".to_owned());
        }
        if input
            .generation_owner
            .is_some_and(|owner| owner != input.expected_generation)
        {
            return Err("browser_generation_owner_mismatch".to_owned());
        }
        if input.updated_at < 0 {
            return Err("browser_updated_at_invalid".to_owned());
        }
        if let Some(accepted) = input.accepted_user_message_ref {
            validate_browser_ref_text(accepted, 512, "accepted_user_message_ref")?;
        }
        if let Some(source_turn) = source_turn {
            if input.delivery_state != BrowserDeliveryState::Applied {
                return Err("browser_dispatch_source_turn_not_applied".to_owned());
            }
            validate_browser_resource_ref(source_turn.session_ref)?;
            if !is_browser_digest(source_turn.user_text_sha256) || source_turn.observed_at < 0 {
                return Err("browser_current_turn_invalid".to_owned());
            }
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin browser dispatch settlement: {error}"))?;
        let current = read_browser_dispatch_by_ref(&tx, input.dispatch_id)?
            .ok_or_else(|| "browser_dispatch_not_found".to_owned())?;
        if current.expected_generation != input.expected_generation {
            return Err("stale_capability_generation".to_owned());
        }
        let current_record = decode_browser_dispatch(current)?;
        if current_record.delivery_state != BrowserDeliveryState::Uncertain {
            if current_record.delivery_state == input.delivery_state
                && current_record.generation_owner == input.generation_owner
            {
                tx.commit().map_err(|error| {
                    format!("cannot commit existing browser dispatch settlement: {error}")
                })?;
                return Ok(current_record);
            }
            return Err("browser_dispatch_already_settled".to_owned());
        }

        if let Some(source_turn) = source_turn {
            // A refused evidence fence must leave no trace of success anywhere:
            // the dispatch keeps the `uncertain` state its pre-actuation claim
            // already recorded, no source turn is written, and the caller gets
            // that exact record back. Reporting a rejection-style error instead
            // would contradict the stored row and invite a fresh idempotency key
            // that could deliver a second time; instead the same key stays the
            // way to check the outcome.
            let fenced = current_record.operation == "browser_dispatch.submit"
                && current_record.target_session_ref == source_turn.session_ref
                && require_browser_session_target(
                    &tx,
                    &current_record.endpoint_ref,
                    &current_record.provider,
                    source_turn.session_ref,
                    input.expected_generation,
                )
                .is_ok()
                && require_browser_session_account_lineage(
                    &tx,
                    &current_record.endpoint_ref,
                    &current_record.provider,
                    source_turn.session_ref,
                    input.expected_generation,
                )
                .is_ok()
                && require_current_browser_generation(
                    &tx,
                    &current_record.endpoint_ref,
                    &current_record.provider,
                    input.expected_generation,
                )
                .is_ok();
            if !fenced {
                tx.commit()
                    .map_err(|error| format!("cannot commit browser dispatch: {error}"))?;
                return Ok(current_record);
            }
        }

        let changed = tx
            .execute(
                "UPDATE browser_dispatches
                 SET delivery_state = ?2, generation_owner = ?3,
                     accepted_user_message_ref = COALESCE(?6, accepted_user_message_ref),
                     updated_at = MAX(updated_at, ?4)
                 WHERE dispatch_id = ?1 AND expected_generation = ?5
                   AND delivery_state = 'uncertain'",
                params![
                    input.dispatch_id,
                    input.delivery_state.as_str(),
                    input.generation_owner,
                    input.updated_at,
                    input.expected_generation,
                    input.accepted_user_message_ref,
                ],
            )
            .map_err(|error| format!("cannot settle browser dispatch: {error}"))?;
        if changed != 1 {
            return Err("browser_dispatch_settlement_raced".to_owned());
        }
        if let Some(source_turn) = source_turn {
            write_browser_source_turn(
                &tx,
                source_turn.session_ref,
                input.expected_generation,
                source_turn.user_text_sha256,
                source_turn.observed_at,
            )?;
        }
        let record = read_browser_dispatch_by_ref(&tx, input.dispatch_id)?
            .ok_or_else(|| "browser_dispatch_not_found".to_owned())
            .and_then(decode_browser_dispatch)?;
        tx.commit()
            .map_err(|error| format!("cannot commit browser dispatch settlement: {error}"))?;
        Ok(record)
    }

    pub fn mark_browser_dispatch_stopped_from_child(
        &mut self,
        stop_dispatch_id: &str,
        updated_at: i64,
    ) -> Result<BrowserDispatchRecord, String> {
        validate_browser_dispatch_id(stop_dispatch_id)?;
        if updated_at < 0 {
            return Err("browser_updated_at_invalid".to_owned());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin browser stop parent update: {error}"))?;
        let stop = read_browser_dispatch_by_ref(&tx, stop_dispatch_id)?
            .ok_or_else(|| "browser_dispatch_not_found".to_owned())?;
        let parent_dispatch_id = stop
            .parent_dispatch_id
            .as_deref()
            .ok_or_else(|| "browser_stop_parent_missing".to_owned())?;
        if stop.operation != "browser_dispatch.stop" || stop.delivery_state != "stopped" {
            return Err("browser_stop_not_confirmed".to_owned());
        }
        let parent = read_browser_dispatch_by_ref(&tx, parent_dispatch_id)?
            .ok_or_else(|| "browser_parent_dispatch_not_found".to_owned())?;
        if parent.operation != "browser_dispatch.submit"
            || parent.endpoint_ref != stop.endpoint_ref
            || parent.provider != stop.provider
            || parent.target_session_ref != stop.target_session_ref
            || parent.expected_generation != stop.expected_generation
            || parent.generation_owner != Some(stop.expected_generation)
        {
            return Err("browser_stop_parent_scope_mismatch".to_owned());
        }
        let parent_state = BrowserDeliveryState::parse(&parent.delivery_state)?;
        if parent_state == BrowserDeliveryState::Stopped {
            let record = decode_browser_dispatch(parent)?;
            tx.commit().map_err(|error| {
                format!("cannot commit existing browser stop parent update: {error}")
            })?;
            return Ok(record);
        }
        if parent_state != BrowserDeliveryState::Applied {
            return Err("browser_dispatch_not_stoppable".to_owned());
        }
        if parent.result_assistant_message_ref.is_some() && parent.result_settled_at.is_some() {
            let record = decode_browser_dispatch(parent)?;
            tx.commit().map_err(|error| {
                format!("cannot commit settled browser stop parent check: {error}")
            })?;
            return Ok(record);
        }
        let changed = tx
            .execute(
                "UPDATE browser_dispatches
                 SET delivery_state = 'stopped', updated_at = MAX(updated_at, ?2)
                 WHERE dispatch_id = ?1
                   AND delivery_state = 'applied'
                   AND result_assistant_message_ref IS NULL
                   AND result_settled_at IS NULL",
                params![parent_dispatch_id, updated_at],
            )
            .map_err(|error| format!("cannot mark browser dispatch stopped: {error}"))?;
        if changed != 1 {
            return Err("browser_dispatch_stop_parent_raced".to_owned());
        }
        let record = read_browser_dispatch_by_ref(&tx, parent_dispatch_id)?
            .ok_or_else(|| "browser_parent_dispatch_not_found".to_owned())
            .and_then(decode_browser_dispatch)?;
        tx.commit()
            .map_err(|error| format!("cannot commit browser stop parent update: {error}"))?;
        Ok(record)
    }
}

fn decode_browser_session_reservation(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<BrowserSessionReservationRecord> {
    Ok(BrowserSessionReservationRecord {
        reservation_ref: row.get(0)?,
        endpoint_ref: row.get(1)?,
        provider: row.get(2)?,
        account_ref: row.get(3)?,
        space_ref: row.get(4)?,
        display_label: row.get(5)?,
        expected_generation: row.get(6)?,
        idempotency_key_digest: row.get(7)?,
        request_digest: row.get(8)?,
        delivery_state: row.get(9)?,
        accepted_user_message_ref: row.get(15)?,
        state: row.get(10)?,
        session_ref: row.get(11)?,
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
        expires_at: row.get(14)?,
    })
}

const BROWSER_SESSION_RESERVATION_SELECT: &str = "SELECT reservation_ref, endpoint_ref, provider,
            account_ref, space_ref, display_label, expected_generation,
            idempotency_key_digest, request_digest, delivery_state, state, session_ref,
            created_at, updated_at, expires_at, accepted_user_message_ref
     FROM browser_session_reservations";

fn read_browser_session_reservation_by_ref(
    conn: &Connection,
    reservation_ref: &str,
) -> Result<Option<BrowserSessionReservationRecord>, String> {
    conn.query_row(
        &format!("{BROWSER_SESSION_RESERVATION_SELECT} WHERE reservation_ref = ?1"),
        [reservation_ref],
        decode_browser_session_reservation,
    )
    .optional()
    .map_err(|error| format!("cannot read browser session reservation: {error}"))
}

fn read_browser_session_reservation_by_key(
    conn: &Connection,
    endpoint_ref: &str,
    provider: &str,
    idempotency_key_digest: &str,
) -> Result<Option<BrowserSessionReservationRecord>, String> {
    conn.query_row(
        &format!(
            "{BROWSER_SESSION_RESERVATION_SELECT}
             WHERE endpoint_ref = ?1 AND provider = ?2 AND idempotency_key_digest = ?3"
        ),
        params![endpoint_ref, provider, idempotency_key_digest],
        decode_browser_session_reservation,
    )
    .optional()
    .map_err(|error| format!("cannot read browser session reservation by key: {error}"))
}

#[derive(Debug)]
struct StoredBrowserDispatch {
    dispatch_id: String,
    endpoint_ref: String,
    provider: String,
    operation: String,
    target_session_ref: String,
    request_digest: String,
    message_digest: String,
    message_canonical_digest: Option<String>,
    reasoning_effort: Option<String>,
    required_apps_json: String,
    expected_generation: i64,
    idempotency_key_digest: String,
    parent_dispatch_id: Option<String>,
    authorization_principal_ref: Option<String>,
    authorization_connector_id: Option<String>,
    authorization_grant_generation: Option<i64>,
    delivery_state: String,
    generation_owner: Option<i64>,
    accepted_user_message_ref: Option<String>,
    result_assistant_message_ref: Option<String>,
    result_turn_message_id: Option<String>,
    result_evidence_id: Option<String>,
    result_settled_at: Option<i64>,
    work_chain_id: Option<String>,
    lane_id: Option<String>,
    created_at: i64,
    updated_at: i64,
}

const BROWSER_DISPATCH_SELECT: &str = "SELECT dispatch_id, endpoint_ref, provider, operation,
            target_session_ref, request_digest, message_digest,
            reasoning_effort, required_apps_json, expected_generation,
            idempotency_key_digest, parent_dispatch_id, delivery_state,
            generation_owner, work_chain_id, lane_id, created_at, updated_at,
            accepted_user_message_ref, result_assistant_message_ref,
            result_turn_message_id, result_evidence_id, result_settled_at,
            authorization_principal_ref, authorization_connector_id,
            authorization_grant_generation, message_canonical_digest
     FROM browser_dispatches";

fn decode_stored_browser_dispatch(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<StoredBrowserDispatch> {
    Ok(StoredBrowserDispatch {
        dispatch_id: row.get(0)?,
        endpoint_ref: row.get(1)?,
        provider: row.get(2)?,
        operation: row.get(3)?,
        target_session_ref: row.get(4)?,
        request_digest: row.get(5)?,
        message_digest: row.get(6)?,
        reasoning_effort: row.get(7)?,
        required_apps_json: row.get(8)?,
        expected_generation: row.get(9)?,
        idempotency_key_digest: row.get(10)?,
        parent_dispatch_id: row.get(11)?,
        delivery_state: row.get(12)?,
        generation_owner: row.get(13)?,
        work_chain_id: row.get(14)?,
        lane_id: row.get(15)?,
        created_at: row.get(16)?,
        updated_at: row.get(17)?,
        accepted_user_message_ref: row.get(18)?,
        result_assistant_message_ref: row.get(19)?,
        result_turn_message_id: row.get(20)?,
        result_evidence_id: row.get(21)?,
        result_settled_at: row.get(22)?,
        authorization_principal_ref: row.get(23)?,
        authorization_connector_id: row.get(24)?,
        authorization_grant_generation: row.get(25)?,
        message_canonical_digest: row.get(26)?,
    })
}

fn decode_browser_session_archive_intent_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<BrowserSessionArchiveIntentRecord> {
    Ok(BrowserSessionArchiveIntentRecord {
        archive_ref: row.get(0)?,
        endpoint_ref: row.get(1)?,
        provider: row.get(2)?,
        session_ref: row.get(3)?,
        source_user_text_sha256: row.get(4)?,
        request_digest: row.get(5)?,
        idempotency_key_digest: row.get(6)?,
        state: row.get(7)?,
        requested_generation: row.get(8)?,
        execution_generation: row.get(9)?,
        claim_attempt: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
        claimed_at: row.get(13)?,
        completed_at: row.get(14)?,
    })
}

fn read_browser_dispatch_by_ref(
    conn: &Connection,
    dispatch_id: &str,
) -> Result<Option<StoredBrowserDispatch>, String> {
    conn.query_row(
        &format!("{BROWSER_DISPATCH_SELECT} WHERE dispatch_id = ?1"),
        [dispatch_id],
        decode_stored_browser_dispatch,
    )
    .optional()
    .map_err(|error| format!("cannot read browser dispatch: {error}"))
}

fn read_browser_dispatch_by_scope(
    conn: &Connection,
    endpoint_ref: &str,
    provider: &str,
    operation: &str,
    idempotency_key_digest: &str,
) -> Result<Option<StoredBrowserDispatch>, String> {
    conn.query_row(
        &format!(
            "{BROWSER_DISPATCH_SELECT}
             WHERE endpoint_ref = ?1 AND provider = ?2 AND operation = ?3
               AND idempotency_key_digest = ?4"
        ),
        params![endpoint_ref, provider, operation, idempotency_key_digest],
        decode_stored_browser_dispatch,
    )
    .optional()
    .map_err(|error| format!("cannot read browser dispatch reservation: {error}"))
}

fn read_browser_dispatch_by_accepted_message(
    conn: &Connection,
    provider: &str,
    session_ref: &str,
    accepted_user_message_ref: &str,
) -> Result<Option<StoredBrowserDispatch>, String> {
    let mut stmt = conn
        .prepare(&format!(
            "{BROWSER_DISPATCH_SELECT}
             WHERE provider = ?1 AND target_session_ref = ?2
               AND accepted_user_message_ref = ?3
             ORDER BY dispatch_id LIMIT 2"
        ))
        .map_err(|error| format!("cannot prepare browser dispatch result lookup: {error}"))?;
    let rows = stmt
        .query_map(
            params![provider, session_ref, accepted_user_message_ref],
            decode_stored_browser_dispatch,
        )
        .map_err(|error| format!("cannot query browser dispatch result lookup: {error}"))?;
    let mut matches = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("cannot decode browser dispatch result lookup: {error}"))?;
    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some(matches.remove(0))),
        _ => Err("browser_dispatch_result_ambiguous".to_owned()),
    }
}

const BROWSER_DISPATCH_ANSWER_SCOPE_SQL: &str = "SELECT b.continuity_id
     FROM continuity_provider_bindings b
     JOIN continuity_chains c
       ON c.continuity_id = b.continuity_id
     WHERE b.provider = ?1
       AND b.session_ref = ?2
       AND c.work_chain_id = ?3
       AND c.status = 'active'
     ORDER BY b.continuity_id, b.account_ref, b.space_ref
     LIMIT 2";

/// Resolve the single active Continuity chain and provider binding that own a
/// browser dispatch's Work Chain + provider session scope. Ambiguous or missing
/// scope fails closed so result settlement never guesses an owner.
fn resolve_browser_dispatch_work_memory_scope(
    conn: &Connection,
    work_chain_id: &str,
    provider: &str,
    session_ref: &str,
) -> Result<(String, Option<String>, Option<String>), String> {
    if !valid_work_chain_id(work_chain_id) {
        return Err("work_memory_work_chain_id_invalid".to_owned());
    }
    let mut continuity_ids = conn
        .prepare(
            "SELECT continuity_id FROM continuity_chains
             WHERE work_chain_id = ?1 AND status = 'active'
             ORDER BY continuity_id LIMIT 2",
        )
        .map_err(|error| format!("cannot resolve browser dispatch work chain: {error}"))?
        .query_map([work_chain_id], |row| row.get::<_, String>(0))
        .map_err(|error| format!("cannot query browser dispatch work chain: {error}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("cannot read browser dispatch work chain: {error}"))?;
    let continuity_id = match continuity_ids.len() {
        0 => return Err("work_memory_not_found".to_owned()),
        1 => continuity_ids.remove(0),
        _ => return Err("work_memory_ambiguous".to_owned()),
    };

    let mut bindings = conn
        .prepare(
            "SELECT account_ref, space_ref FROM continuity_provider_bindings
             WHERE continuity_id = ?1 AND provider = ?2 AND session_ref = ?3
             ORDER BY account_ref, space_ref LIMIT 2",
        )
        .map_err(|error| format!("cannot resolve browser dispatch provider binding: {error}"))?
        .query_map(params![continuity_id, provider, session_ref], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| format!("cannot query browser dispatch provider binding: {error}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("cannot read browser dispatch provider binding: {error}"))?;
    let (account_ref, space_ref) = match bindings.len() {
        0 => return Err("work_memory_provider_binding_missing".to_owned()),
        1 => bindings.remove(0),
        _ => return Err("work_memory_provider_binding_ambiguous".to_owned()),
    };
    Ok((
        continuity_id,
        (!account_ref.is_empty()).then_some(account_ref),
        (!space_ref.is_empty()).then_some(space_ref),
    ))
}

fn decode_browser_dispatch(stored: StoredBrowserDispatch) -> Result<BrowserDispatchRecord, String> {
    let delivery_state = BrowserDeliveryState::parse(&stored.delivery_state)?;
    let required_apps = parse_browser_required_apps(&stored.required_apps_json)?;
    Ok(BrowserDispatchRecord {
        dispatch_id: stored.dispatch_id,
        endpoint_ref: stored.endpoint_ref,
        provider: stored.provider,
        operation: stored.operation,
        target_session_ref: stored.target_session_ref,
        request_digest: stored.request_digest,
        message_digest: stored.message_digest,
        message_canonical_digest: stored.message_canonical_digest,
        reasoning_effort: stored.reasoning_effort,
        required_apps,
        expected_generation: stored.expected_generation,
        idempotency_key_digest: stored.idempotency_key_digest,
        parent_dispatch_id: stored.parent_dispatch_id,
        authorization_principal_ref: stored.authorization_principal_ref,
        authorization_connector_id: stored.authorization_connector_id,
        authorization_grant_generation: stored.authorization_grant_generation,
        delivery_state,
        generation_owner: stored.generation_owner,
        accepted_user_message_ref: stored.accepted_user_message_ref,
        result_assistant_message_ref: stored.result_assistant_message_ref,
        result_turn_message_id: stored.result_turn_message_id,
        result_evidence_id: stored.result_evidence_id,
        result_settled_at: stored.result_settled_at,
        work_chain_id: stored.work_chain_id,
        lane_id: stored.lane_id,
        created_at: stored.created_at,
        updated_at: stored.updated_at,
    })
}

/// Retire canonical-URL locators whose session can no longer be the page the
/// user is looking at.
///
/// A stale registration is not an ambiguity, but the strict lookups
/// (`browser_session_ref_for_canonical_url`, its adapter-scoped variant) cannot
/// tell the difference on their own, so archive/dispatch stay fail-closed on a
/// URL that legitimately has one live session plus historical ones. A
/// canonical URL locator is explicitly disposable local state (`MIGRATION_V9`),
/// so the stale locator is deleted while its `browser_resources` row — the
/// provider-identity row that dispatches/archives reference — stays intact.
///
/// A locator is retired only when every one of these holds:
///
/// - its resource is a `session`;
/// - its own locator generation and its resource generation are not both equal
///   to its own endpoint/provider `browser_provider_state` generation;
/// - some other session shares the same endpoint, provider and exact canonical
///   URL, and that session satisfies the `#700` current-generation definition
///   (locator generation *and* resource generation equal the provider-side
///   current generation).
///
/// Nothing is retired when the URL has no current-generation session (the
/// provider generation moved on but nothing was re-observed), and a URL with
/// several current-generation sessions keeps every locator. Endpoints and
/// providers are never crossed: the same URL on another browser profile or
/// adapter is independent state.
macro_rules! stale_locator_condition {
    () => {
        r#"
WHERE EXISTS (
    SELECT 1
    FROM browser_resources stale
    JOIN browser_provider_state p
      ON p.endpoint_ref = stale.endpoint_ref
     AND p.provider = stale.provider
    WHERE stale.resource_ref = browser_resource_locators.resource_ref
      AND stale.kind = 'session'
      AND (
            browser_resource_locators.observation_generation <> p.observation_generation
         OR stale.observation_generation <> p.observation_generation
      )
      AND EXISTS (
          SELECT 1
          FROM browser_resource_locators current_locator
          JOIN browser_resources current_session
            ON current_session.resource_ref = current_locator.resource_ref
          WHERE current_locator.canonical_url = browser_resource_locators.canonical_url
            AND current_locator.resource_ref <> stale.resource_ref
            AND current_session.kind = 'session'
            AND current_session.endpoint_ref = stale.endpoint_ref
            AND current_session.provider = stale.provider
            AND current_locator.observation_generation = p.observation_generation
            AND current_session.observation_generation = p.observation_generation
      )
)
"#
    };
}
const RETIRE_STALE_BROWSER_SESSION_LOCATORS_SQL: &str = concat!(
    "DELETE FROM browser_resource_locators ",
    stale_locator_condition!()
);
#[cfg(target_os = "macos")]
const HAS_STALE_BROWSER_SESSION_LOCATORS_SQL: &str = concat!(
    "SELECT EXISTS(SELECT 1 FROM browser_resource_locators ",
    stale_locator_condition!(),
    ")"
);

/// Retire same-generation locators of the *same* conversation observed under a
/// different parent (#740). Parameters: `?1` the just-written session ref,
/// `?2` endpoint, `?3` provider, `?4` native identity digest, `?5` the new
/// parent ref, `?6` the current generation, `?7` this observation time. The
/// caller additionally requires the same account ancestor, and only deletes
/// locator rows; `browser_resources` rows stay for history.
const REPARENTED_BROWSER_SESSION_LOCATOR_CANDIDATES_SQL: &str = r#"
    SELECT sibling.resource_ref
    FROM browser_resources sibling
    JOIN browser_resource_locators sibling_locator
      ON sibling_locator.resource_ref = sibling.resource_ref
    WHERE sibling.resource_ref <> ?1
      AND sibling.kind = 'session'
      AND sibling.endpoint_ref = ?2
      AND sibling.provider = ?3
      AND sibling.native_identity_sha256 = ?4
      AND sibling.parent_ref <> ?5
      AND sibling.observation_generation = ?6
      AND sibling_locator.observation_generation = ?6
      AND sibling_locator.observed_at <= ?7
"#;

fn retire_stale_browser_session_locators_in(conn: &Connection) -> Result<usize, String> {
    conn.execute(RETIRE_STALE_BROWSER_SESSION_LOCATORS_SQL, [])
        .map_err(|error| format!("cannot retire stale browser session locators: {error}"))
}

fn decode_browser_endpoint(row: &rusqlite::Row<'_>) -> rusqlite::Result<BrowserEndpointRecord> {
    Ok(BrowserEndpointRecord {
        endpoint_ref: row.get(0)?,
        device_id: row.get(1)?,
        browser_family: row.get(2)?,
        extension_version: row.get(3)?,
        // 1.1 removed this switch; derive its enabled projection without writing
        // a grant. The stored flag remains epoch-4 consent (including 0 for fresh
        // registrations), since rollback reads i64 != 0 without restoring the DB.
        webchat_control_allowed: true,
        tool_bridge_allowed: row.get::<_, i64>(5)? != 0,
        tool_bridge_mutation_allowed: row.get::<_, i64>(6)? != 0,
        consent_revision: row.get(7)?,
        first_observed_at: row.get(8)?,
        last_observed_at: row.get(9)?,
    })
}

fn decode_browser_provider_state(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<BrowserProviderStateRecord> {
    Ok(BrowserProviderStateRecord {
        endpoint_ref: row.get(0)?,
        provider: row.get(1)?,
        adapter_protocol_version: row.get(2)?,
        observation_generation: row.get(3)?,
        capabilities_json: row.get(4)?,
        observed_at: row.get(5)?,
    })
}

fn decode_browser_resource(row: &rusqlite::Row<'_>) -> rusqlite::Result<BrowserResourceRecord> {
    let parent_ref = row.get::<_, String>(4)?;
    Ok(BrowserResourceRecord {
        resource_ref: row.get(0)?,
        endpoint_ref: row.get(1)?,
        provider: row.get(2)?,
        kind: row.get(3)?,
        parent_ref: (!parent_ref.is_empty()).then_some(parent_ref),
        native_identity_sha256: row.get(5)?,
        display_label: row.get(6)?,
        observation_generation: row.get(7)?,
        first_observed_at: row.get(8)?,
        last_observed_at: row.get(9)?,
    })
}

fn validate_browser_device_id(value: &str) -> Result<(), String> {
    match crate::config::normalize_device_id(value) {
        Ok(normalized) if normalized == value => Ok(()),
        _ => Err("browser_device_id_invalid".to_owned()),
    }
}

fn validate_browser_profile_seed(value: &str) -> Result<(), String> {
    if !(16..=256).contains(&value.len())
        || value != value.trim()
        || value.chars().any(char::is_control)
    {
        return Err("browser_profile_seed_invalid".to_owned());
    }
    Ok(())
}

pub fn derive_browser_endpoint_ref(device_id: &str, profile_seed: &str) -> Result<String, String> {
    validate_browser_device_id(device_id)?;
    validate_browser_profile_seed(profile_seed)?;
    Ok(browser_opaque_ref(
        "bep_",
        &["browser-endpoint-v1", device_id, profile_seed],
    ))
}

fn validate_browser_token(value: &str, max_bytes: usize, field: &str) -> Result<(), String> {
    if !valid_work_memory_token(value, max_bytes) {
        return Err(format!("browser_{field}_invalid"));
    }
    Ok(())
}

fn validate_browser_ref_text(value: &str, max_bytes: usize, field: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > max_bytes
        || value != value.trim()
        || value.chars().any(char::is_control)
    {
        return Err(format!("browser_{field}_invalid"));
    }
    Ok(())
}

pub(crate) fn validate_browser_endpoint_ref(value: &str) -> Result<(), String> {
    if value.len() == 68
        && value.starts_with("bep_")
        && value[4..]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        Ok(())
    } else {
        Err("browser_endpoint_ref_invalid".to_owned())
    }
}

fn validate_browser_resource_ref(value: &str) -> Result<(), String> {
    if value.len() == 67
        && value.starts_with("br_")
        && value[3..]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        Ok(())
    } else {
        Err("browser_resource_ref_invalid".to_owned())
    }
}

fn validate_browser_session_reservation_ref(value: &str) -> Result<(), String> {
    if value.len() == 68
        && value.starts_with("bsr_")
        && value[4..]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        Ok(())
    } else {
        Err("browser_session_reservation_ref_invalid".to_owned())
    }
}

fn validate_browser_archive_ref(value: &str) -> Result<(), String> {
    if value.len() == 68
        && value.starts_with("bar_")
        && value[4..]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        Ok(())
    } else {
        Err("browser_archive_ref_invalid".to_owned())
    }
}

fn validate_browser_dispatch_id(value: &str) -> Result<(), String> {
    if value.len() == 67
        && value.starts_with("bd_")
        && value[3..]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        Ok(())
    } else {
        Err("browser_dispatch_id_invalid".to_owned())
    }
}

fn validate_browser_digest(value: &str, field: &str) -> Result<(), String> {
    if is_browser_digest(value) {
        Ok(())
    } else {
        Err(format!("browser_{field}_invalid"))
    }
}

fn is_browser_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn validate_browser_resource_kind(value: &str) -> Result<(), String> {
    if matches!(value, "account" | "space" | "session") {
        Ok(())
    } else {
        Err("browser_resource_kind_invalid".to_owned())
    }
}

fn validate_browser_native_identity(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 1024
        || value != value.trim()
        || value.contains("://")
        || value.chars().any(char::is_control)
    {
        return Err("browser_native_identity_invalid".to_owned());
    }
    Ok(())
}

const ALLOWED_BROWSER_CAPABILITY_OPERATIONS: &[&str] = &[
    "composer.inspect",
    "composer.select_model",
    "composer.select_tool",
    "composer.set_message",
    "composer.set_reasoning",
    "composer.submit",
    "generation.status",
    "generation.stop",
    "identity.inspect",
    "message.append",
    "message.read",
    "session.archive",
    "session.create",
    "session.delete",
    "session.inspect",
    "session.list",
    "session.move_to_space",
    "session.open",
    "session.title_projection",
    "session.remove_from_space",
    "session.rename",
    "space.archive",
    "space.create",
    "space.delete",
    "space.inspect",
    "space.list",
    "space.rename",
];

/// Normalize the provider capability snapshot reported by a browser adapter.
///
/// Only the bounded capability fields defined here are persisted. Unknown sibling
/// fields are dropped, so an adapter cannot smuggle arbitrary page/account data into
/// durable state. Legacy operation-only snapshots remain valid. Capability schema 1
/// additionally preserves modality and hard/dynamic limit metadata so preflight can
/// use the adapter's exact observation instead of reconstructing provider facts.
fn normalize_browser_capabilities(value: &str) -> Result<String, String> {
    if value.is_empty() || value.len() > 16 * 1024 {
        return Err("browser_capabilities_invalid".to_owned());
    }
    let parsed: serde_json::Value =
        serde_json::from_str(value).map_err(|_| "browser_capabilities_invalid".to_owned())?;
    let serde_json::Value::Object(object) = parsed else {
        return Err("browser_capabilities_invalid".to_owned());
    };
    let Some(ops) = object
        .get("operations")
        .and_then(serde_json::Value::as_array)
    else {
        return Err("browser_capabilities_invalid".to_owned());
    };
    if ops.len() > 64 {
        return Err("browser_capabilities_invalid".to_owned());
    }
    let mut normalized_ops = Vec::with_capacity(ops.len());
    for item in ops {
        let Some(op) = item.as_str() else {
            return Err("browser_capabilities_invalid".to_owned());
        };
        if !ALLOWED_BROWSER_CAPABILITY_OPERATIONS.contains(&op) {
            return Err("browser_capabilities_invalid".to_owned());
        }
        normalized_ops.push(op.to_owned());
    }
    normalized_ops.sort();
    normalized_ops.dedup();

    let schema_version = match object.get("schema_version") {
        None => None,
        Some(value) => match value.as_u64() {
            Some(value @ 1..=4_294_967_295) => Some(value),
            _ => return Err("browser_capabilities_invalid".to_owned()),
        },
    };
    let mut normalized = serde_json::Map::new();
    normalized.insert("operations".to_owned(), serde_json::json!(normalized_ops));
    if let Some(schema_version) = schema_version {
        normalized.insert(
            "schema_version".to_owned(),
            serde_json::json!(schema_version),
        );
    }
    if schema_version == Some(1) {
        for field in ["input_modalities", "output_modalities"] {
            if let Some(value) = object.get(field) {
                normalized.insert(
                    field.to_owned(),
                    normalize_browser_capability_tokens(value, 16, 32)?,
                );
            }
        }
        if let Some(value) = object.get("limits") {
            normalized.insert(
                "limits".to_owned(),
                normalize_browser_capability_limits(value)?,
            );
        }
    }
    serde_json::to_string(&serde_json::Value::Object(normalized))
        .map_err(|_| "browser_capabilities_invalid".to_owned())
}

fn normalize_browser_capability_tokens(
    value: &serde_json::Value,
    max_items: usize,
    max_bytes: usize,
) -> Result<serde_json::Value, String> {
    let Some(items) = value.as_array() else {
        return Err("browser_capabilities_invalid".to_owned());
    };
    if items.len() > max_items {
        return Err("browser_capabilities_invalid".to_owned());
    }
    let mut normalized = Vec::with_capacity(items.len());
    for item in items {
        let Some(token) = item.as_str() else {
            return Err("browser_capabilities_invalid".to_owned());
        };
        if !valid_work_memory_token(token, max_bytes) {
            return Err("browser_capabilities_invalid".to_owned());
        }
        normalized.push(token.to_owned());
    }
    normalized.sort();
    normalized.dedup();
    Ok(serde_json::json!(normalized))
}

fn normalize_browser_capability_limits(
    value: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    const ALLOWED_LIMITS: &[&str] = &[
        "attachment_count",
        "provider_message_chars",
        "provider_response_timeout_ms",
        "provider_model_reasoning_combinations",
    ];
    const NUMERIC_LIMITS: &[&str] = &[
        "attachment_count",
        "provider_message_chars",
        "provider_response_timeout_ms",
    ];

    let Some(limits) = value.as_object() else {
        return Err("browser_capabilities_invalid".to_owned());
    };
    if limits.len() > 16 {
        return Err("browser_capabilities_invalid".to_owned());
    }
    let mut normalized = serde_json::Map::new();
    for name in ALLOWED_LIMITS {
        let Some(raw) = limits.get(*name) else {
            continue;
        };
        let Some(entry) = raw.as_object() else {
            return Err("browser_capabilities_invalid".to_owned());
        };
        let Some(status) = entry.get("status").and_then(serde_json::Value::as_str) else {
            return Err("browser_capabilities_invalid".to_owned());
        };
        if !matches!(status, "known" | "unknown") {
            return Err("browser_capabilities_invalid".to_owned());
        }
        let authority = entry
            .get("authority")
            .and_then(serde_json::Value::as_str)
            .filter(|value| valid_work_memory_token(value, 64))
            .ok_or_else(|| "browser_capabilities_invalid".to_owned())?;
        let mut canonical = serde_json::Map::new();
        canonical.insert("status".to_owned(), serde_json::json!(status));
        canonical.insert("authority".to_owned(), serde_json::json!(authority));
        if NUMERIC_LIMITS.contains(name) && status == "known" {
            let max = entry
                .get("max")
                .and_then(serde_json::Value::as_u64)
                .filter(|value| *value <= i64::MAX as u64)
                .ok_or_else(|| "browser_capabilities_invalid".to_owned())?;
            canonical.insert("max".to_owned(), serde_json::json!(max));
        } else if status == "known" {
            return Err("browser_capabilities_invalid".to_owned());
        }
        normalized.insert(name.to_string(), serde_json::Value::Object(canonical));
    }
    Ok(serde_json::Value::Object(normalized))
}

fn normalize_browser_required_apps(required_apps: &[&str]) -> Result<String, String> {
    if required_apps.len() > 32 {
        return Err("browser_required_apps_invalid".to_owned());
    }
    let mut normalized = Vec::with_capacity(required_apps.len());
    for app in required_apps {
        if !valid_work_memory_token(app, 64) {
            return Err("browser_required_apps_invalid".to_owned());
        }
        normalized.push((*app).to_owned());
    }
    normalized.sort();
    normalized.dedup();
    serde_json::to_string(&normalized).map_err(|_| "browser_required_apps_invalid".to_owned())
}

fn parse_browser_required_apps(value: &str) -> Result<Vec<String>, String> {
    let parsed: Vec<String> =
        serde_json::from_str(value).map_err(|_| "browser_required_apps_invalid".to_owned())?;
    if parsed.len() > 32 || parsed.iter().any(|app| !valid_work_memory_token(app, 64)) {
        return Err("browser_required_apps_invalid".to_owned());
    }
    let mut normalized = parsed.clone();
    normalized.sort();
    normalized.dedup();
    if normalized != parsed {
        return Err("browser_required_apps_invalid".to_owned());
    }
    Ok(parsed)
}

/// Upsert one session's current source turn. Shared by the Extension IPC
/// observation path and the runtime-proven dispatch settlement so both agree on
/// the single-row / late-observation-must-not-win semantics.
fn write_browser_source_turn(
    conn: &Connection,
    session_ref: &str,
    expected_generation: i64,
    user_text_sha256: &str,
    observed_at: i64,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO browser_source_turns(
             session_ref, expected_generation, user_text_sha256, observed_at,
             canonical_user_text_sha256
         ) VALUES (?1, ?2, ?3, ?4, ?3)
         ON CONFLICT(session_ref) DO UPDATE SET
             expected_generation = excluded.expected_generation,
             user_text_sha256 = excluded.user_text_sha256,
             canonical_user_text_sha256 = excluded.canonical_user_text_sha256,
             observed_at = excluded.observed_at
         WHERE excluded.observed_at >= browser_source_turns.observed_at",
        params![
            session_ref,
            expected_generation,
            user_text_sha256,
            observed_at
        ],
    )
    .map_err(|error| format!("cannot observe browser source turn: {error}"))?;
    Ok(())
}

/// Require the target session's observed account lineage to stay inside the
/// same endpoint/provider at the exact expected generation.
///
/// Authorization already fenced the caller before actuation; this is the
/// integrity fence for the evidence write, so a session whose parent account was
/// replaced, re-scoped or left behind by a generation change can never become a
/// source-turn target for another account's turn. Reuses the observation-time
/// parent validator for each lineage edge instead of restating its rules.
fn require_browser_session_account_lineage(
    conn: &Connection,
    endpoint_ref: &str,
    provider: &str,
    session_ref: &str,
    expected_generation: i64,
) -> Result<(), String> {
    let read_parent = |resource_ref: &str| -> Result<String, String> {
        conn.query_row(
            "SELECT parent_ref FROM browser_resources WHERE resource_ref = ?1",
            [resource_ref],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|error| format!("cannot inspect browser resource lineage: {error}"))?
        .flatten()
        .ok_or_else(|| "browser_resource_parent_required".to_owned())
    };
    let parent_ref = read_parent(session_ref)?;
    // A session either hangs off its account directly or off a project space.
    validate_browser_resource_parent(
        conn,
        endpoint_ref,
        provider,
        "session",
        &parent_ref,
        expected_generation,
    )?;
    let parent_kind = conn
        .query_row(
            "SELECT kind FROM browser_resources WHERE resource_ref = ?1",
            [&parent_ref],
            |row| row.get::<_, String>(0),
        )
        .map_err(|error| format!("cannot inspect browser resource lineage: {error}"))?;
    if parent_kind != "space" {
        return Ok(());
    }
    let account_ref = read_parent(&parent_ref)?;
    validate_browser_resource_parent(
        conn,
        endpoint_ref,
        provider,
        "space",
        &account_ref,
        expected_generation,
    )
}

/// Resolve the account resource that currently owns `session_ref` on
/// `(endpoint_ref, provider)` at `min_generation` or newer. Allows original
/// dispatch generations to settle after a reload while failing closed on
/// re-scoped, foreign, or missing account lineages.
fn resolve_browser_result_session_account_lineage(
    conn: &Connection,
    endpoint_ref: &str,
    provider: &str,
    session_ref: &str,
    min_generation: i64,
) -> Result<String, String> {
    let read_resource =
        |resource_ref: &str| -> Result<(String, String, String, Option<String>, i64), String> {
            conn.query_row(
                "SELECT endpoint_ref, provider, kind, parent_ref, observation_generation
             FROM browser_resources WHERE resource_ref = ?1",
                [resource_ref],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| format!("cannot inspect browser settlement lineage: {error}"))?
            .ok_or_else(|| "browser_dispatch_result_account_mismatch".to_owned())
        };
    let (s_endpoint, s_provider, s_kind, s_parent, s_gen) = read_resource(session_ref)?;
    if s_endpoint != endpoint_ref
        || s_provider != provider
        || s_kind != "session"
        || s_gen < min_generation
    {
        return Err("browser_dispatch_result_account_mismatch".to_owned());
    }
    let parent_ref = s_parent
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "browser_dispatch_result_account_mismatch".to_owned())?;
    let (p_endpoint, p_provider, p_kind, p_parent, p_gen) = read_resource(&parent_ref)?;
    if p_endpoint != endpoint_ref || p_provider != provider || p_gen < min_generation {
        return Err("browser_dispatch_result_account_mismatch".to_owned());
    }
    if p_kind == "account" {
        return Ok(parent_ref);
    }
    if p_kind != "space" {
        return Err("browser_dispatch_result_account_mismatch".to_owned());
    }
    let account_ref = p_parent
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "browser_dispatch_result_account_mismatch".to_owned())?;
    let (a_endpoint, a_provider, a_kind, _, a_gen) = read_resource(&account_ref)?;
    if a_endpoint != endpoint_ref
        || a_provider != provider
        || a_kind != "account"
        || a_gen < min_generation
    {
        return Err("browser_dispatch_result_account_mismatch".to_owned());
    }
    Ok(account_ref)
}

fn require_current_browser_generation(
    conn: &Connection,
    endpoint_ref: &str,
    provider: &str,
    expected_generation: i64,
) -> Result<(), String> {
    let current = conn
        .query_row(
            "SELECT observation_generation FROM browser_provider_state
             WHERE endpoint_ref = ?1 AND provider = ?2",
            params![endpoint_ref, provider],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(|error| format!("cannot inspect browser dispatch generation: {error}"))?;
    match current {
        None => Err("browser_capability_unknown".to_owned()),
        Some(current) if current != expected_generation => {
            Err("stale_capability_generation".to_owned())
        }
        Some(_) => Ok(()),
    }
}

fn require_browser_session_target(
    conn: &Connection,
    endpoint_ref: &str,
    provider: &str,
    target_session_ref: &str,
    expected_generation: i64,
) -> Result<(), String> {
    let target = conn
        .query_row(
            "SELECT endpoint_ref, provider, kind, observation_generation
             FROM browser_resources WHERE resource_ref = ?1",
            [target_session_ref],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .optional()
        .map_err(|error| format!("cannot inspect browser dispatch target: {error}"))?
        .ok_or_else(|| "browser_resource_not_found".to_owned())?;
    if target.0 != endpoint_ref || target.1 != provider || target.2 != "session" {
        return Err("browser_dispatch_target_invalid".to_owned());
    }
    if target.3 != expected_generation {
        return Err("stale_capability_generation".to_owned());
    }
    Ok(())
}

fn validate_browser_resource_parent(
    conn: &Connection,
    endpoint_ref: &str,
    provider: &str,
    kind: &str,
    parent_ref: &str,
    observation_generation: i64,
) -> Result<(), String> {
    if kind == "account" {
        return if parent_ref.is_empty() {
            Ok(())
        } else {
            Err("browser_resource_parent_invalid".to_owned())
        };
    }
    if parent_ref.is_empty() {
        return Err("browser_resource_parent_required".to_owned());
    }
    validate_browser_resource_ref(parent_ref)?;
    let parent = conn
        .query_row(
            "SELECT endpoint_ref, provider, kind, observation_generation
             FROM browser_resources WHERE resource_ref = ?1",
            params![parent_ref],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .optional()
        .map_err(|error| format!("cannot inspect browser resource parent: {error}"))?
        .ok_or_else(|| "browser_resource_parent_not_found".to_owned())?;
    if parent.0 != endpoint_ref || parent.1 != provider {
        return Err("browser_resource_parent_scope_mismatch".to_owned());
    }
    if parent.3 != observation_generation {
        return Err("stale_capability_generation".to_owned());
    }
    let kind_ok = match kind {
        "space" => parent.2 == "account",
        "session" => matches!(parent.2.as_str(), "account" | "space"),
        _ => false,
    };
    if !kind_ok {
        return Err("browser_resource_parent_kind_invalid".to_owned());
    }
    Ok(())
}

fn browser_opaque_ref(prefix: &str, parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    format!("{prefix}{:x}", hasher.finalize())
}

fn validate_work_memory_partition(
    continuity_id: &str,
    project_ref: &str,
    repo_id: &str,
    work_chain_id: &str,
) -> Result<(), String> {
    validate_work_memory_ref(continuity_id, 160, "continuity_id")?;
    validate_work_memory_partition_identity(project_ref, repo_id, work_chain_id)
}

pub(crate) fn validate_work_memory_partition_identity(
    project_ref: &str,
    repo_id: &str,
    work_chain_id: &str,
) -> Result<(), String> {
    validate_work_memory_ref(project_ref, 512, "project_ref")?;
    if !valid_canonical_work_memory_repo_id(repo_id) {
        return Err("work_memory_repo_id_invalid".to_owned());
    }
    if !valid_work_chain_id(work_chain_id) {
        return Err("work_memory_work_chain_id_invalid".to_owned());
    }
    Ok(())
}

pub(crate) fn valid_canonical_work_memory_repo_id(value: &str) -> bool {
    if value.is_empty()
        || value.len() > 512
        || value.contains(['\\', ':', '~'])
        || value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return false;
    }
    let parts = value.split('/').collect::<Vec<_>>();
    if parts.len() < 3
        || parts.iter().any(|part| {
            part.is_empty()
                || *part == "."
                || *part == ".."
                || !part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        })
    {
        return false;
    }
    let host = parts[0];
    if !host.contains('.') || host != host.to_ascii_lowercase() {
        return false;
    }
    host != "github.com"
        || parts[1..]
            .iter()
            .all(|part| *part == part.to_ascii_lowercase())
}

fn validate_portable_source(
    source: WorkMemoryPortableSourceInput<'_>,
    content: &str,
) -> Result<WorkMemoryPortableEvidenceRef, String> {
    if !valid_canonical_work_memory_repo_id(source.repo_id) {
        return Err("work_memory_portable_repo_id_invalid".to_owned());
    }
    if !matches!(source.commit_sha.len(), 40 | 64)
        || !source
            .commit_sha
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err("work_memory_portable_commit_invalid".to_owned());
    }
    if !valid_repo_relative_source_path(source.repo_relative_path) {
        return Err("work_memory_portable_path_invalid".to_owned());
    }
    if source.line_start.is_some_and(|value| value < 1)
        || source.line_end.is_some_and(|value| value < 1)
        || source.line_end.is_some() && source.line_start.is_none()
        || matches!((source.line_start, source.line_end), (Some(start), Some(end)) if end < start)
    {
        return Err("work_memory_portable_range_invalid".to_owned());
    }
    Ok(WorkMemoryPortableEvidenceRef {
        kind: "git_source".to_owned(),
        repo_id: source.repo_id.to_owned(),
        commit_sha: source.commit_sha.to_owned(),
        repo_relative_path: source.repo_relative_path.to_owned(),
        line_start: source.line_start,
        line_end: source.line_end,
        evidence_sha256: sha256_text(content),
    })
}

fn normalize_stored_portable_ref(
    repo_id: Option<String>,
    commit_sha: Option<String>,
    repo_relative_path: Option<String>,
    line_start: Option<i64>,
    line_end: Option<i64>,
    evidence_sha256: &str,
) -> Result<Option<WorkMemoryPortableEvidenceRef>, String> {
    if repo_id.is_none() && commit_sha.is_none() && repo_relative_path.is_none() {
        if line_start.is_some() || line_end.is_some() {
            return Err("work_memory_portable_ref_corrupt".to_owned());
        }
        return Ok(None);
    }
    let (Some(repo_id), Some(commit_sha), Some(repo_relative_path)) =
        (repo_id, commit_sha, repo_relative_path)
    else {
        return Err("work_memory_portable_ref_corrupt".to_owned());
    };
    let reference = validate_portable_source(
        WorkMemoryPortableSourceInput {
            repo_id: &repo_id,
            commit_sha: &commit_sha,
            repo_relative_path: &repo_relative_path,
            line_start,
            line_end,
        },
        "",
    )?;
    if !matches!(evidence_sha256.len(), 64)
        || !evidence_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err("work_memory_portable_ref_corrupt".to_owned());
    }
    Ok(Some(WorkMemoryPortableEvidenceRef {
        evidence_sha256: evidence_sha256.to_owned(),
        ..reference
    }))
}

fn valid_repo_relative_source_path(value: &str) -> bool {
    if value.is_empty()
        || value.len() > 1024
        || value != value.trim()
        || value.starts_with('/')
        || value.starts_with('~')
        || value.contains('\\')
        || value.chars().any(|ch| {
            ch.is_control()
                || matches!(
                    ch,
                    ':' | '$'
                        | '`'
                        | '"'
                        | '\''
                        | '('
                        | ')'
                        | '{'
                        | '}'
                        | ';'
                        | '|'
                        | '&'
                        | '<'
                        | '>'
                        | '!'
                        | '*'
                        | '?'
                        | '['
                        | ']'
                        | '#'
                )
        })
    {
        return false;
    }
    if value.find(':').is_some_and(|index| {
        value[..index]
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
    }) {
        return false;
    }
    value
        .split('/')
        .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

fn valid_work_chain_id(value: &str) -> bool {
    value.len() == 35
        && value.starts_with("wc_")
        && value[3..]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

pub(crate) fn validate_browser_work_chain_id(value: &str) -> Result<(), String> {
    if valid_work_chain_id(value) {
        Ok(())
    } else {
        Err("browser_work_chain_id_invalid".to_owned())
    }
}

pub(crate) fn validate_browser_lane_id(value: &str) -> Result<(), String> {
    validate_browser_ref_text(value, 160, "lane_id")
}

fn valid_local_evidence_id(value: &str) -> bool {
    value.len() == 35
        && value.starts_with("ev_")
        && value[3..]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn validate_continuity_account_scope(scope: ContinuityAccountScope<'_>) -> Result<(), String> {
    if !valid_work_memory_token(scope.provider, 32) {
        return Err("work_memory_provider_invalid".to_owned());
    }
    validate_work_memory_ref(scope.account_ref, 256, "account_ref")?;
    if let Some(space_ref) = scope.space_ref {
        validate_work_memory_ref(space_ref, 512, "space_ref")?;
    }
    if let Some(session_ref) = scope.session_ref {
        validate_work_memory_ref(session_ref, 512, "session_ref")?;
    }
    Ok(())
}

fn continuity_chain_has_own_evidence(
    conn: &Connection,
    continuity_id: &str,
    scope: ContinuityAccountScope<'_>,
) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM continuity_provider_bindings
            WHERE continuity_id = ?1 AND provider = ?2 AND account_ref = ?3
        ) OR EXISTS(
            SELECT 1 FROM continuity_turns
            WHERE continuity_id = ?1 AND account_ref = ?3
              AND (provider = ?2 OR provider = 'legacy')
        ) OR EXISTS(
            SELECT 1 FROM continuity_evidence
            WHERE continuity_id = ?1 AND account_ref = ?3
              AND (provider IS NULL OR provider = '' OR provider = 'legacy' OR provider = ?2)
        )",
        params![continuity_id, scope.provider, scope.account_ref],
        |row| row.get::<_, i64>(0),
    )
    .map(|flag| flag != 0)
    .map_err(|error| format!("cannot inspect own continuity evidence: {error}"))
}

fn continuity_chain_has_foreign_evidence(
    conn: &Connection,
    continuity_id: &str,
    scope: ContinuityAccountScope<'_>,
) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM continuity_provider_bindings
            WHERE continuity_id = ?1
              AND ((account_ref <> '' AND account_ref <> ?3)
                   OR (provider <> '' AND provider <> 'legacy' AND provider <> ?2))
        ) OR EXISTS(
            SELECT 1 FROM continuity_turns
            WHERE continuity_id = ?1
              AND ((account_ref <> '' AND account_ref <> ?3)
                   OR (provider <> '' AND provider <> 'legacy' AND provider <> ?2))
        ) OR EXISTS(
            SELECT 1 FROM continuity_evidence
            WHERE continuity_id = ?1
              AND ((COALESCE(account_ref, '') <> '' AND account_ref <> ?3)
                   OR (COALESCE(provider, '') <> '' AND provider <> 'legacy' AND provider <> ?2))
        )",
        params![continuity_id, scope.provider, scope.account_ref],
        |row| row.get::<_, i64>(0),
    )
    .map(|flag| flag != 0)
    .map_err(|error| format!("cannot inspect foreign continuity evidence: {error}"))
}

fn continuity_chain_has_same_provider_foreign_account(
    conn: &Connection,
    continuity_id: &str,
    scope: ContinuityAccountScope<'_>,
) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM continuity_provider_bindings
            WHERE continuity_id = ?1
              AND account_ref <> '' AND account_ref <> ?3
              AND (provider = '' OR provider = 'legacy' OR provider = ?2)
        ) OR EXISTS(
            SELECT 1 FROM continuity_turns
            WHERE continuity_id = ?1
              AND account_ref <> '' AND account_ref <> ?3
              AND (provider = '' OR provider = 'legacy' OR provider = ?2)
        ) OR EXISTS(
            SELECT 1 FROM continuity_evidence
            WHERE continuity_id = ?1
              AND COALESCE(account_ref, '') <> '' AND account_ref <> ?3
              AND (COALESCE(provider, '') = '' OR provider = 'legacy' OR provider = ?2)
        )",
        params![continuity_id, scope.provider, scope.account_ref],
        |row| row.get::<_, i64>(0),
    )
    .map(|flag| flag != 0)
    .map_err(|error| format!("cannot inspect same-provider foreign continuity evidence: {error}"))
}

fn continuity_chain_has_unprovable_content(
    conn: &Connection,
    continuity_id: &str,
    scope: ContinuityAccountScope<'_>,
) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM continuity_turns t
            WHERE t.continuity_id = ?1
              AND NOT (t.account_ref = ?3 AND (t.provider = ?2 OR t.provider = 'legacy'))
        ) OR EXISTS(
            SELECT 1 FROM continuity_evidence e
            WHERE e.continuity_id = ?1
              AND NOT (
                  COALESCE(e.account_ref, '') = ?3
                  AND (e.provider IS NULL OR e.provider = '' OR e.provider = 'legacy' OR e.provider = ?2)
              )
        ) OR EXISTS(
            SELECT 1 FROM continuity_provider_bindings pb
            WHERE pb.continuity_id = ?1
              AND NOT (pb.provider = ?2 AND pb.account_ref = ?3)
        ) OR EXISTS(
            SELECT 1 FROM continuity_checkpoints cp
            WHERE cp.continuity_id = ?1
              AND (
                  COALESCE(cp.through_message_id, '') = ''
                  OR NOT EXISTS(
                      SELECT 1 FROM continuity_turns ct
                      WHERE ct.continuity_id = cp.continuity_id
                        AND ct.message_id = cp.through_message_id
                        AND ct.account_ref = ?3
                        AND (ct.provider = ?2 OR ct.provider = 'legacy')
                  )
                  OR (
                      COALESCE(cp.through_evidence_id, '') <> ''
                      AND NOT EXISTS(
                          SELECT 1 FROM continuity_evidence ce
                          WHERE ce.continuity_id = cp.continuity_id
                            AND ce.evidence_id = cp.through_evidence_id
                            AND COALESCE(ce.account_ref, '') = ?3
                            AND (ce.provider IS NULL OR ce.provider = '' OR ce.provider = 'legacy' OR ce.provider = ?2)
                      )
                  )
              )
        )",
        params![continuity_id, scope.provider, scope.account_ref],
        |row| row.get::<_, i64>(0),
    )
    .map(|flag| flag != 0)
    .map_err(|error| format!("cannot inspect unprovable continuity content: {error}"))
}

fn continuity_chain_has_provably_owned_turns(
    conn: &Connection,
    continuity_id: &str,
    scope: ContinuityAccountScope<'_>,
) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM continuity_turns
            WHERE continuity_id = ?1
              AND account_ref = ?2
              AND (provider = ?3 OR provider = 'legacy')
        )",
        params![continuity_id, scope.account_ref, scope.provider],
        |row| row.get::<_, i64>(0),
    )
    .map(|flag| flag != 0)
    .map_err(|error| format!("cannot inspect provably owned continuity turns: {error}"))
}

fn continuity_mixed_chain_owns_workspace_or_conversation(
    conn: &Connection,
    continuity_id: &str,
    scope: ContinuityAccountScope<'_>,
    workspace_id: Option<&str>,
    conversation_id: Option<&str>,
) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM continuity_bindings b
            WHERE b.continuity_id = ?1
              AND (?4 IS NULL OR b.workspace_id = ?4)
              AND (?5 IS NULL OR b.conversation_id = ?5)
              AND b.conversation_id IN (
                  SELECT DISTINCT t.conversation_id
                  FROM continuity_turns t
                  WHERE t.continuity_id = ?1
                    AND t.account_ref = ?2
                    AND (t.provider = ?3 OR t.provider = 'legacy')
              )
        )",
        params![
            continuity_id,
            scope.account_ref,
            scope.provider,
            workspace_id,
            conversation_id
        ],
        |row| row.get::<_, i64>(0),
    )
    .map(|flag| flag != 0)
    .map_err(|error| format!("cannot verify mixed-chain binding ownership: {error}"))
}

fn continuity_chain_matches_query(
    conn: &Connection,
    continuity_id: &str,
    title: Option<&str>,
    query: &str,
    mixed_scope: Option<ContinuityAccountScope<'_>>,
) -> Result<bool, String> {
    let q_lower = query.to_lowercase();
    if let Some(scope) = mixed_scope {
        // Mixed chains must never match unprovable chain titles or foreign turns.
        return conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM continuity_turns tq
                    WHERE tq.continuity_id = ?1
                      AND tq.account_ref = ?2
                      AND (tq.provider = ?3 OR tq.provider = 'legacy')
                      AND instr(lower(tq.text), ?4) > 0
                )",
                params![continuity_id, scope.account_ref, scope.provider, q_lower],
                |row| row.get::<_, i64>(0),
            )
            .map(|flag| flag != 0)
            .map_err(|error| format!("cannot match scoped continuity query: {error}"));
    }
    if title.is_some_and(|t| t.to_lowercase().contains(&q_lower)) {
        return Ok(true);
    }
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM continuity_turns tq
            WHERE tq.continuity_id = ?1
              AND instr(lower(tq.text), ?2) > 0
        )",
        params![continuity_id, q_lower],
        |row| row.get::<_, i64>(0),
    )
    .map(|flag| flag != 0)
    .map_err(|error| format!("cannot match continuity query: {error}"))
}

struct ContinuityChainPartition {
    owned: Vec<String>,
    pure_legacy: Vec<String>,
    foreign: Vec<String>,
}

fn partition_continuity_chains_for_scope(
    conn: &Connection,
    candidates: &[String],
    scope: ContinuityAccountScope<'_>,
) -> Result<ContinuityChainPartition, String> {
    let mut owned = Vec::new();
    let mut pure_legacy = Vec::new();
    let mut foreign = Vec::new();
    for continuity_id in candidates {
        let has_own = continuity_chain_has_own_evidence(conn, continuity_id, scope)?;
        let has_foreign = continuity_chain_has_foreign_evidence(conn, continuity_id, scope)?;
        let same_provider_foreign =
            continuity_chain_has_same_provider_foreign_account(conn, continuity_id, scope)?;
        if has_own && !same_provider_foreign {
            owned.push(continuity_id.clone());
        } else if !has_own && !has_foreign {
            pure_legacy.push(continuity_id.clone());
        } else {
            foreign.push(continuity_id.clone());
        }
    }
    Ok(ContinuityChainPartition {
        owned,
        pure_legacy,
        foreign,
    })
}

fn continuity_chain_has_any_account(
    conn: &Connection,
    continuity_id: &str,
) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM continuity_provider_bindings
            WHERE continuity_id = ?1 AND account_ref <> ''
        ) OR EXISTS(
            SELECT 1 FROM continuity_turns
            WHERE continuity_id = ?1 AND account_ref <> ''
        ) OR EXISTS(
            SELECT 1 FROM continuity_evidence
            WHERE continuity_id = ?1 AND COALESCE(account_ref, '') <> ''
        )",
        [continuity_id],
        |row| row.get::<_, i64>(0),
    )
    .map(|flag| flag != 0)
    .map_err(|error| format!("cannot inspect continuity chain account ownership: {error}"))
}

fn continuity_chains_have_conflicting_accounts(
    conn: &Connection,
    owner_ids: &[String],
) -> Result<bool, String> {
    if owner_ids.len() <= 1 {
        return Ok(false);
    }
    let mut distinct_accounts: Vec<(String, String)> = Vec::new();
    let mut chains_with_account = 0usize;
    let mut stmt = conn
        .prepare(
            "SELECT DISTINCT
                CASE WHEN provider IS NULL OR provider = '' OR provider = 'legacy' THEN '' ELSE provider END,
                account_ref
             FROM continuity_provider_bindings
             WHERE continuity_id = ?1 AND account_ref <> ''
             UNION
             SELECT DISTINCT
                CASE WHEN provider IS NULL OR provider = '' OR provider = 'legacy' THEN '' ELSE provider END,
                account_ref
             FROM continuity_turns
             WHERE continuity_id = ?1 AND account_ref <> ''
             UNION
             SELECT DISTINCT
                CASE WHEN provider IS NULL OR provider = '' OR provider = 'legacy' THEN '' ELSE provider END,
                COALESCE(account_ref, '')
             FROM continuity_evidence
             WHERE continuity_id = ?1 AND COALESCE(account_ref, '') <> ''",
        )
        .map_err(|error| format!("cannot prepare continuity account conflict check: {error}"))?;
    for continuity_id in owner_ids {
        let rows = stmt
            .query_map([continuity_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| format!("cannot query continuity account conflict check: {error}"))?;
        let mut chain_has_account = false;
        for row in rows {
            let (provider, account_ref) = row.map_err(|error| {
                format!("cannot decode continuity account conflict check: {error}")
            })?;
            chain_has_account = true;
            let same_account_present = distinct_accounts.iter().any(|(p, a)| {
                a == &account_ref && (p == &provider || p.is_empty() || provider.is_empty())
            });
            if !same_account_present {
                distinct_accounts.push((provider, account_ref));
                if distinct_accounts.len() > 1 {
                    return Ok(true);
                }
            }
        }
        if chain_has_account {
            chains_with_account += 1;
        }
    }
    if chains_with_account > 0 && chains_with_account < owner_ids.len() {
        return Ok(true);
    }
    Ok(false)
}

struct BrowserResourceScopeRow {
    endpoint_ref: String,
    provider: String,
    kind: String,
    parent_ref: Option<String>,
    observation_generation: i64,
}

fn resolve_continuity_scope_for_session_conn(
    conn: &Connection,
    session_ref: &str,
) -> Result<Option<ResolvedContinuityScope>, String> {
    validate_work_memory_ref(session_ref, 512, "session_ref")?;
    let read_resource = |resource_ref: &str| -> Result<Option<BrowserResourceScopeRow>, String> {
        conn.query_row(
            "SELECT endpoint_ref, provider, kind, parent_ref, observation_generation
                 FROM browser_resources WHERE resource_ref = ?1",
            [resource_ref],
            |row| {
                Ok(BrowserResourceScopeRow {
                    endpoint_ref: row.get::<_, String>(0)?,
                    provider: row.get::<_, String>(1)?,
                    kind: row.get::<_, String>(2)?,
                    parent_ref: row.get::<_, Option<String>>(3)?,
                    observation_generation: row.get::<_, i64>(4)?,
                })
            },
        )
        .optional()
        .map_err(|error| format!("cannot resolve session continuity scope: {error}"))
    };
    let Some(session_row) = read_resource(session_ref)? else {
        return Ok(None);
    };
    if session_row.kind != "session" {
        return Ok(None);
    }
    let Some(parent_ref) = session_row.parent_ref.filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let Some(parent_row) = read_resource(&parent_ref)? else {
        return Ok(None);
    };
    if parent_row.endpoint_ref != session_row.endpoint_ref
        || parent_row.provider != session_row.provider
        || session_row.observation_generation > parent_row.observation_generation
    {
        return Ok(None);
    }
    match parent_row.kind.as_str() {
        "account" => Ok(Some(ResolvedContinuityScope {
            provider: session_row.provider,
            account_ref: parent_ref,
            space_ref: None,
            session_ref: session_ref.to_owned(),
        })),
        "space" => {
            let Some(account_ref) = parent_row.parent_ref.filter(|v| !v.is_empty()) else {
                return Ok(None);
            };
            let Some(account_row) = read_resource(&account_ref)? else {
                return Ok(None);
            };
            if account_row.endpoint_ref != session_row.endpoint_ref
                || account_row.provider != session_row.provider
                || account_row.kind != "account"
                || account_row.observation_generation != parent_row.observation_generation
                || session_row.observation_generation > account_row.observation_generation
            {
                return Ok(None);
            }
            Ok(Some(ResolvedContinuityScope {
                provider: session_row.provider,
                account_ref,
                space_ref: Some(parent_ref),
                session_ref: session_ref.to_owned(),
            }))
        }
        _ => Ok(None),
    }
}

fn validate_provider_binding(
    provider: &str,
    account_ref: Option<&str>,
    space_ref: Option<&str>,
    session_ref: &str,
) -> Result<(), String> {
    if !valid_work_memory_token(provider, 32) {
        return Err("work_memory_provider_invalid".to_owned());
    }
    if let Some(value) = account_ref {
        validate_work_memory_ref(value, 256, "account_ref")?;
    }
    if let Some(value) = space_ref {
        validate_work_memory_ref(value, 512, "space_ref")?;
    }
    validate_work_memory_ref(session_ref, 512, "session_ref")
}

fn validate_work_memory_ref(value: &str, max_bytes: usize, field: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > max_bytes
        || value != value.trim()
        || value.chars().any(char::is_control)
    {
        return Err(format!("work_memory_{field}_invalid"));
    }
    Ok(())
}

fn valid_work_memory_token(value: &str, max_bytes: usize) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= max_bytes
        && bytes[0].is_ascii_lowercase()
        && bytes[1..].iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        })
}

fn require_provider_binding(
    tx: &rusqlite::Transaction<'_>,
    continuity_id: &str,
    provider: &str,
    account_ref: &str,
    space_ref: &str,
    session_ref: &str,
) -> Result<(), String> {
    let exists = tx
        .query_row(
            "SELECT 1 FROM continuity_provider_bindings
             WHERE continuity_id = ?1 AND provider = ?2 AND account_ref = ?3
               AND space_ref = ?4 AND session_ref = ?5",
            params![continuity_id, provider, account_ref, space_ref, session_ref],
            |_| Ok(()),
        )
        .optional()
        .map_err(|error| format!("cannot resolve work memory provider binding: {error}"))?;
    exists
        .map(|_| ())
        .ok_or_else(|| "work_memory_binding_required".to_owned())
}

fn sha256_text(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn qualified_work_memory_message_id(
    continuity_id: &str,
    provider: &str,
    account_ref: &str,
    space_ref: &str,
    session_ref: &str,
    provider_message_ref: &str,
) -> String {
    let identity = format!(
        "{continuity_id}\0{provider}\0{account_ref}\0{space_ref}\0{session_ref}\0{provider_message_ref}"
    );
    format!("wm_{}", sha256_text(&identity))
}

fn work_memory_fts_query(query: &str) -> Result<String, String> {
    let query = query.trim();
    if query.is_empty() || query.len() > 512 || query.chars().any(char::is_control) {
        return Err("work_memory_query_invalid".to_owned());
    }
    let mut tokens = Vec::new();
    for token in query.split_whitespace().filter(|token| !token.is_empty()) {
        let token = format!("\"{}\"", token.replace('"', "\"\""));
        if !tokens.contains(&token) {
            tokens.push(token);
        }
        if tokens.len() == 16 {
            break;
        }
    }
    if tokens.is_empty() {
        return Err("work_memory_query_invalid".to_owned());
    }
    Ok(tokens.join(" AND "))
}

/// #834: read-only summary of the durable continuity journal for
/// `herdr-mcp doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuityJournalProbe {
    /// Newest journaled turn (`continuity_turns.observed_at`), epoch ms.
    pub last_turn_at: Option<i64>,
    /// Newest conversation binding (`continuity_bindings.bound_at`), epoch ms.
    pub last_binding_at: Option<i64>,
    pub turn_count: i64,
    pub chain_count: i64,
}

/// #834: observe the continuity journal without creating, migrating or locking
/// the state database for writes.
///
/// A silent stall (no journal write since some date) is exactly what #834
/// reported, so doctor must be able to show it. Doctor never mutates state:
/// the database is opened read-only, a missing file reports `Ok(None)`, and a
/// store that predates the continuity tables reports a typed error instead of
/// being upgraded in place.
pub fn probe_continuity_journal(
    state_db_path: &Path,
) -> Result<Option<ContinuityJournalProbe>, String> {
    if !state_db_path.is_file() {
        return Ok(None);
    }
    let conn =
        Connection::open_with_flags(state_db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| format!("cannot open state database for continuity probe: {error}"))?;
    conn.query_row(
        "SELECT (SELECT MAX(observed_at) FROM continuity_turns),
                (SELECT MAX(bound_at) FROM continuity_bindings),
                (SELECT COUNT(*) FROM continuity_turns),
                (SELECT COUNT(*) FROM continuity_chains)",
        [],
        |row| {
            Ok(ContinuityJournalProbe {
                last_turn_at: row.get(0)?,
                last_binding_at: row.get(1)?,
                turn_count: row.get(2)?,
                chain_count: row.get(3)?,
            })
        },
    )
    .map(Some)
    .map_err(|error| format!("cannot read continuity journal: {error}"))
}

fn bounded_continuity_excerpt(text: &str) -> String {
    const MAX_CHARS: usize = 240;
    let mut chars = text.trim().chars();
    let excerpt = chars.by_ref().take(MAX_CHARS).collect::<String>();
    if chars.next().is_some() {
        format!("{excerpt}…")
    } else {
        excerpt
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecSessionFence {
    pub session_id: String,
    pub pid: u32,
    pub process_group: Option<u32>,
    pub started_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedExecSessionRecord {
    pub session_id: String,
    pub started_at_ms: u64,
    pub ended_at_ms: Option<u64>,
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub expires_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(all(target_os = "macos", test)), allow(dead_code))] // macOS runtime-generation / service-rollback path
pub struct RuntimeGenerationRecord {
    pub generation_id: String,
    pub runtime_path: String,
    pub sha256: String,
    pub source: String,
    pub state: String,
    pub installed_at: i64,
    pub activated_at: Option<i64>,
    pub deactivated_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationTransitionRecord {
    pub timestamp_ms: i64,
    pub previous_generation: Option<String>,
    pub new_generation: Option<String>,
    pub previous_source_commit: Option<String>,
    pub new_source_commit: Option<String>,
    pub trigger: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceRollbackRecord {
    pub rollback_id: String,
    pub source_kind: String,
    pub activated_generation_id: String,
    pub server_plist_backup: Option<String>,
    pub watchdog_plist_backup: Option<String>,
    pub previous_current_target: Option<String>,
    pub server_was_loaded: bool,
    pub watchdog_was_loaded: bool,
    pub created_at: i64,
    pub state: String,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const META_APP_TX_COMMIT_OWNERSHIP: &str = "app_tx_commit_ownership";

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AppTxCommitOwnershipRecord {
    pub transaction_id: String,
    pub kind: String,
    pub generation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_id: Option<String>,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn upsert_app_tx_commit_ownership(
    tx: &rusqlite::Transaction<'_>,
    record: &AppTxCommitOwnershipRecord,
) -> Result<(), String> {
    let value = serde_json::to_string(record)
        .map_err(|error| format!("cannot encode app transaction commit ownership: {error}"))?;
    tx.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![META_APP_TX_COMMIT_OWNERSHIP, value],
    )
    .map_err(|error| format!("cannot record app transaction commit ownership: {error}"))?;
    Ok(())
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn clear_app_tx_commit_ownership(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute(
        "DELETE FROM meta WHERE key = ?1",
        [META_APP_TX_COMMIT_OWNERSHIP],
    )
    .map_err(|error| format!("cannot clear app transaction commit ownership: {error}"))?;
    Ok(())
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn read_app_tx_commit_ownership_in(
    conn: &Connection,
) -> Result<Option<AppTxCommitOwnershipRecord>, String> {
    let raw = conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [META_APP_TX_COMMIT_OWNERSHIP],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| format!("cannot read app transaction commit ownership: {error}"))?;
    raw.map(|value| {
        serde_json::from_str::<AppTxCommitOwnershipRecord>(&value)
            .map_err(|error| format!("cannot decode app transaction commit ownership: {error}"))
    })
    .transpose()
}

#[cfg_attr(
    not(any(target_os = "macos", target_os = "windows", test)),
    allow(dead_code)
)]
pub(crate) fn read_active_runtime_generation_in(
    conn: &Connection,
) -> Result<Option<RuntimeGenerationRecord>, String> {
    conn.query_row(
        "SELECT generation_id, runtime_path, sha256, source, state,
                installed_at, activated_at, deactivated_at
         FROM runtime_generations WHERE state = 'active'",
        [],
        |row| {
            Ok(RuntimeGenerationRecord {
                generation_id: row.get(0)?,
                runtime_path: row.get(1)?,
                sha256: row.get(2)?,
                source: row.get(3)?,
                state: row.get(4)?,
                installed_at: row.get(5)?,
                activated_at: row.get(6)?,
                deactivated_at: row.get(7)?,
            })
        },
    )
    .optional()
    .map_err(|error| format!("cannot read active runtime generation: {error}"))
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn open_state_db_readonly(config_dir: &Path) -> Result<Option<Connection>, String> {
    reject_symlink(config_dir, "state dir")?;
    let state_db_path = config_dir.join("state.db");
    match std::fs::symlink_metadata(&state_db_path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(format!(
                    "state database {} must be a regular file",
                    state_db_path.display()
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "cannot inspect state database {}: {error}",
                state_db_path.display()
            ));
        }
    }
    let conn =
        Connection::open_with_flags(&state_db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| format!("cannot open state.db read-only: {error}"))?;
    conn.busy_timeout(std::time::Duration::from_millis(BUSY_TIMEOUT_MS as u64))
        .map_err(|error| format!("cannot configure state.db read-only timeout: {error}"))?;
    conn.pragma_update(None, "query_only", "ON")
        .map_err(|error| format!("cannot enforce read-only query_only on state.db: {error}"))?;
    Ok(Some(conn))
}

#[cfg_attr(
    not(any(target_os = "macos", target_os = "windows", test)),
    allow(dead_code)
)]
pub(crate) fn read_runtime_generation_in(
    conn: &Connection,
    generation_id: &str,
) -> Result<Option<RuntimeGenerationRecord>, String> {
    conn.query_row(
        "SELECT generation_id, runtime_path, sha256, source, state,
                installed_at, activated_at, deactivated_at
         FROM runtime_generations WHERE generation_id = ?1",
        [generation_id],
        |row| {
            Ok(RuntimeGenerationRecord {
                generation_id: row.get(0)?,
                runtime_path: row.get(1)?,
                sha256: row.get(2)?,
                source: row.get(3)?,
                state: row.get(4)?,
                installed_at: row.get(5)?,
                activated_at: row.get(6)?,
                deactivated_at: row.get(7)?,
            })
        },
    )
    .optional()
    .map_err(|error| format!("cannot read runtime generation {generation_id}: {error}"))
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn read_runtime_generation_readonly(
    config_dir: &Path,
    generation_id: &str,
) -> Result<Option<RuntimeGenerationRecord>, String> {
    let Some(conn) = open_state_db_readonly(config_dir)? else {
        return Ok(None);
    };
    read_runtime_generation_in(&conn, generation_id)
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn read_active_runtime_generation_readonly(
    config_dir: &Path,
) -> Result<Option<RuntimeGenerationRecord>, String> {
    let Some(conn) = open_state_db_readonly(config_dir)? else {
        return Ok(None);
    };
    read_active_runtime_generation_in(&conn)
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn read_latest_ready_service_rollback_readonly(
    config_dir: &Path,
) -> Result<Option<ServiceRollbackRecord>, String> {
    let Some(conn) = open_state_db_readonly(config_dir)? else {
        return Ok(None);
    };
    read_latest_ready_service_rollback_in(&conn)
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn read_incomplete_windows_service_rollback_readonly(
    config_dir: &Path,
) -> Result<Option<ServiceRollbackRecord>, String> {
    let Some(conn) = open_state_db_readonly(config_dir)? else {
        return Ok(None);
    };
    conn.query_row(
        "SELECT rollback_id, source_kind, activated_generation_id,
                server_plist_backup, watchdog_plist_backup,
                previous_current_target, server_was_loaded,
                watchdog_was_loaded, created_at, state
         FROM service_rollbacks
         WHERE source_kind = 'windows-single-host'
           AND state IN ('consuming', 'rollback_failed')
         ORDER BY created_at DESC LIMIT 1",
        [],
        decode_service_rollback,
    )
    .optional()
    .map_err(|error| format!("cannot read incomplete Windows service rollback: {error}"))
}

#[cfg_attr(
    not(any(target_os = "macos", target_os = "windows", test)),
    allow(dead_code)
)]
pub(crate) fn read_latest_ready_service_rollback_in(
    conn: &Connection,
) -> Result<Option<ServiceRollbackRecord>, String> {
    conn.query_row(
        "SELECT rollback_id, source_kind, activated_generation_id,
                server_plist_backup, watchdog_plist_backup,
                previous_current_target, server_was_loaded,
                watchdog_was_loaded, created_at, state
         FROM service_rollbacks
         WHERE state = 'ready'
         ORDER BY created_at DESC LIMIT 1",
        [],
        decode_service_rollback,
    )
    .optional()
    .map_err(|error| format!("cannot read ready service rollback: {error}"))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn read_latest_superseded_service_rollback_for_generation_in(
    conn: &Connection,
    activated_generation_id: &str,
) -> Result<Option<ServiceRollbackRecord>, String> {
    conn.query_row(
        "SELECT rollback_id, source_kind, activated_generation_id,
                server_plist_backup, watchdog_plist_backup,
                previous_current_target, server_was_loaded,
                watchdog_was_loaded, created_at, state
         FROM service_rollbacks
         WHERE activated_generation_id = ?1 AND state = 'superseded'
         ORDER BY created_at DESC LIMIT 1",
        [activated_generation_id],
        decode_service_rollback,
    )
    .optional()
    .map_err(|error| format!("cannot read superseded service rollback: {error}"))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn read_service_rollback_state_in(
    conn: &Connection,
    rollback_id: &str,
) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT state FROM service_rollbacks WHERE rollback_id = ?1",
        [rollback_id],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|error| format!("cannot read service rollback state: {error}"))
}

impl StateStore {
    pub fn record_exec_running(
        &self,
        session_id: &str,
        pid: u32,
        process_group: Option<u32>,
        started_at_ms: u64,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO exec_sessions (
                    session_id, pid, process_group, started_at, ended_at,
                    exit_code, signal, state, expires_at
                 ) VALUES (?1, ?2, ?3, ?4, NULL, NULL, NULL, 'running', NULL)
                 ON CONFLICT(session_id) DO UPDATE SET
                    pid = excluded.pid,
                    process_group = excluded.process_group,
                    started_at = excluded.started_at,
                    ended_at = NULL,
                    exit_code = NULL,
                    signal = NULL,
                    state = 'running',
                    expires_at = NULL",
                rusqlite::params![
                    session_id,
                    i64::from(pid),
                    process_group.map(i64::from),
                    i64::try_from(started_at_ms).unwrap_or(i64::MAX),
                ],
            )
            .map_err(|error| format!("cannot persist running exec session: {error}"))?;
        Ok(())
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn record_pane_exec_running(
        &self,
        session_id: &str,
        started_at_ms: u64,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO exec_sessions (
                    session_id, pid, process_group, started_at, ended_at,
                    exit_code, signal, state, expires_at
                 ) VALUES (?1, NULL, NULL, ?2, NULL, NULL, NULL, 'running', NULL)
                 ON CONFLICT(session_id) DO UPDATE SET
                    pid = NULL,
                    process_group = NULL,
                    started_at = excluded.started_at,
                    ended_at = NULL,
                    exit_code = NULL,
                    signal = NULL,
                    state = 'running',
                    expires_at = NULL",
                rusqlite::params![session_id, i64::try_from(started_at_ms).unwrap_or(i64::MAX),],
            )
            .map_err(|error| format!("cannot persist running pane exec session: {error}"))?;
        Ok(())
    }

    pub fn settle_exec_session(
        &self,
        session_id: &str,
        state: &str,
        ended_at_ms: Option<u64>,
        exit_code: Option<i32>,
        signal: Option<&str>,
        expires_at_ms: u64,
    ) -> Result<(), String> {
        let changed = self
            .conn
            .execute(
                "UPDATE exec_sessions SET
                    ended_at = ?2,
                    exit_code = ?3,
                    signal = ?4,
                    state = ?5,
                    expires_at = ?6
                 WHERE session_id = ?1",
                rusqlite::params![
                    session_id,
                    ended_at_ms.map(|value| i64::try_from(value).unwrap_or(i64::MAX)),
                    exit_code,
                    signal,
                    state,
                    i64::try_from(expires_at_ms).unwrap_or(i64::MAX),
                ],
            )
            .map_err(|error| format!("cannot settle exec session: {error}"))?;
        if changed == 1 {
            Ok(())
        } else {
            Err(format!(
                "cannot settle exec session {session_id}: durable row is missing"
            ))
        }
    }

    pub fn recoverable_exec_sessions(&self, limit: usize) -> Result<Vec<ExecSessionFence>, String> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_id, pid, process_group, started_at
                 FROM exec_sessions
                 WHERE state = 'running' AND pid IS NOT NULL
                 ORDER BY started_at ASC
                 LIMIT ?1",
            )
            .map_err(|error| format!("cannot prepare exec recovery query: {error}"))?;
        let rows = stmt
            .query_map([limit], |row| {
                let pid = row.get::<_, i64>(1)?;
                let process_group = row.get::<_, Option<i64>>(2)?;
                let started_at = row.get::<_, i64>(3)?;
                Ok((row.get::<_, String>(0)?, pid, process_group, started_at))
            })
            .map_err(|error| format!("cannot query exec recovery rows: {error}"))?;
        let mut result = Vec::new();
        for row in rows {
            let (session_id, pid, process_group, started_at) =
                row.map_err(|error| format!("cannot decode exec recovery row: {error}"))?;
            let pid = u32::try_from(pid)
                .map_err(|_| format!("invalid durable exec pid for {session_id}: {pid}"))?;
            let process_group = process_group
                .map(|value| {
                    u32::try_from(value).map_err(|_| {
                        format!("invalid durable exec process group for {session_id}: {value}")
                    })
                })
                .transpose()?;
            let started_at_ms = u64::try_from(started_at).map_err(|_| {
                format!("invalid durable exec start time for {session_id}: {started_at}")
            })?;
            result.push(ExecSessionFence {
                session_id,
                pid,
                process_group,
                started_at_ms,
            });
        }
        Ok(result)
    }

    pub fn prune_exec_sessions(&self, now_ms: u64) -> Result<usize, String> {
        self.conn
            .execute(
                "DELETE FROM exec_sessions WHERE expires_at IS NOT NULL AND expires_at <= ?1",
                [i64::try_from(now_ms).unwrap_or(i64::MAX)],
            )
            .map_err(|error| format!("cannot prune expired exec sessions: {error}"))
    }

    pub fn get_closed_exec_session(
        &self,
        session_id: &str,
    ) -> Result<Option<ClosedExecSessionRecord>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_id, started_at, ended_at, exit_code, signal, expires_at
                 FROM exec_sessions
                 WHERE session_id = ?1
                   AND state = 'closed'",
            )
            .map_err(|error| format!("cannot prepare closed exec session query: {error}"))?;
        let mut rows = stmt
            .query_map([session_id], |row| {
                let session_id: String = row.get(0)?;
                let started_at: i64 = row.get(1)?;
                let ended_at: Option<i64> = row.get(2)?;
                let exit_code: Option<i32> = row.get(3)?;
                let signal: Option<String> = row.get(4)?;
                let expires_at: Option<i64> = row.get(5)?;
                Ok((
                    session_id, started_at, ended_at, exit_code, signal, expires_at,
                ))
            })
            .map_err(|error| format!("cannot query closed exec session: {error}"))?;
        match rows.next() {
            Some(row) => {
                let (session_id, started_at, ended_at, exit_code, signal, expires_at) =
                    row.map_err(|error| format!("cannot decode closed exec session: {error}"))?;
                let started_at_ms = u64::try_from(started_at).unwrap_or(0);
                let ended_at_ms = ended_at.map(|v| u64::try_from(v).unwrap_or(0));
                let expires_at_ms = expires_at.map(|v| u64::try_from(v).unwrap_or(0));
                Ok(Some(ClosedExecSessionRecord {
                    session_id,
                    started_at_ms,
                    ended_at_ms,
                    exit_code,
                    signal,
                    expires_at_ms,
                }))
            }
            None => Ok(None),
        }
    }

    /// A `closed_before_restart` row whose retention window is still open.
    /// The settle already proved the process dead, so unlike
    /// `get_unsettled_exec_session` this state may serve a committed spool
    /// without any live-process fence; `reaped_on_restart` and
    /// `detached_unverified` rows are deliberately not matched here
    /// (Codex 7037326311 P1).
    pub fn get_closed_before_restart_exec_session(
        &self,
        session_id: &str,
        now_ms: u64,
    ) -> Result<Option<ClosedExecSessionRecord>, String> {
        let now_i64 = i64::try_from(now_ms).unwrap_or(i64::MAX);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_id, started_at, ended_at, exit_code, signal, expires_at
                 FROM exec_sessions
                 WHERE session_id = ?1
                   AND state = 'closed_before_restart'
                   AND (expires_at IS NULL OR expires_at > ?2)",
            )
            .map_err(|error| format!("cannot prepare recovered exec session query: {error}"))?;
        let mut rows = stmt
            .query_map(rusqlite::params![session_id, now_i64], |row| {
                let session_id: String = row.get(0)?;
                let started_at: i64 = row.get(1)?;
                let ended_at: Option<i64> = row.get(2)?;
                let exit_code: Option<i32> = row.get(3)?;
                let signal: Option<String> = row.get(4)?;
                let expires_at: Option<i64> = row.get(5)?;
                Ok((
                    session_id, started_at, ended_at, exit_code, signal, expires_at,
                ))
            })
            .map_err(|error| format!("cannot query recovered exec session: {error}"))?;
        match rows.next() {
            Some(row) => {
                let (session_id, started_at, ended_at, exit_code, signal, expires_at) =
                    row.map_err(|error| format!("cannot decode recovered exec session: {error}"))?;
                let started_at_ms = u64::try_from(started_at).unwrap_or(0);
                let ended_at_ms = ended_at.map(|v| u64::try_from(v).unwrap_or(0));
                let expires_at_ms = expires_at.map(|v| u64::try_from(v).unwrap_or(0));
                Ok(Some(ClosedExecSessionRecord {
                    session_id,
                    started_at_ms,
                    ended_at_ms,
                    exit_code,
                    signal,
                    expires_at_ms,
                }))
            }
            None => Ok(None),
        }
    }

    /// The persisted `started_at` for any session state — used to keep real
    /// timestamps on records reconstructed for spool reads (pi 7037465609).
    pub fn exec_session_started_at(&self, session_id: &str) -> Result<Option<u64>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT started_at FROM exec_sessions WHERE session_id = ?1")
            .map_err(|error| format!("cannot prepare exec session started_at query: {error}"))?;
        let mut rows = stmt
            .query_map([session_id], |row| row.get::<_, i64>(0))
            .map_err(|error| format!("cannot query exec session started_at: {error}"))?;
        match rows.next() {
            Some(row) => {
                let started_at =
                    row.map_err(|error| format!("cannot decode started_at: {error}"))?;
                Ok(Some(u64::try_from(started_at).unwrap_or(0)))
            }
            None => Ok(None),
        }
    }

    /// A close whose SQLite settle failed. The row is no longer `running`, so
    /// restart recovery will not treat the command as a live process, and a
    /// later read can rebuild incomplete evidence instead of `session_not_found`.
    /// `expires_at` is required so the abandoned fact cannot outlive the
    /// session TTL. Callers must not replay the command from this state.
    #[cfg(test)]
    pub fn fail_next_exec_settle_for_test(&self) {
        let _ = self
            .conn
            .execute("CREATE TRIGGER fail_exec_settle BEFORE UPDATE OF state ON exec_sessions WHEN NEW.state = 'closed' BEGIN SELECT RAISE(ABORT, 'test settle failure'); END", []);
    }

    /// Both the closed settle and the abandoned marker fail, matching a
    /// `PRAGMA query_only` database. The row stays `running`.
    #[cfg(test)]
    pub fn fail_exec_state_writes_for_test(&self) {
        let _ = self.conn.execute(
            "CREATE TRIGGER fail_exec_state_writes BEFORE UPDATE OF state ON exec_sessions BEGIN SELECT RAISE(ABORT, 'test query_only'); END",
            [],
        );
    }

    /// A close whose settle and abandoned marker both failed. The row is still
    /// `running`, so this lookup is only a read-side fallback for a committed
    /// spool. It does not make the command replayable and does not change the
    /// row into a live process recovery candidate. A native row keeps its pid;
    /// restart recovery settles that dead process before this lookup runs.
    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn exec_session_pid_for_test(&self, session_id: &str) -> Result<Option<u32>, String> {
        let pid = self
            .conn
            .query_row(
                "SELECT pid FROM exec_sessions WHERE session_id = ?1",
                [session_id],
                |row| row.get::<_, Option<i64>>(0),
            )
            .map_err(|error| format!("cannot read exec session pid: {error}"))?;
        Ok(pid.and_then(|pid| u32::try_from(pid).ok()))
    }

    #[cfg(test)]
    pub fn expire_exec_session_for_test(
        &self,
        session_id: &str,
        expires_at_ms: u64,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE exec_sessions SET expires_at = ?2 WHERE session_id = ?1",
                rusqlite::params![session_id, i64::try_from(expires_at_ms).unwrap_or(i64::MAX)],
            )
            .map_err(|error| format!("cannot expire exec session: {error}"))?;
        Ok(())
    }

    pub fn unsettled_pidless_exec_session_ids(&self) -> Result<Vec<String>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_id FROM exec_sessions
                 WHERE state = 'running' AND pid IS NULL AND expires_at IS NULL",
            )
            .map_err(|error| format!("cannot prepare pidless exec session query: {error}"))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| format!("cannot query pidless exec sessions: {error}"))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row.map_err(|error| format!("cannot decode pidless exec session: {error}"))?);
        }
        Ok(ids)
    }

    pub fn bound_unsettled_exec_session(
        &self,
        session_id: &str,
        ended_at_ms: u64,
        expires_at_ms: u64,
    ) -> Result<bool, String> {
        let changed = self
            .conn
            .execute(
                "UPDATE exec_sessions SET
                    ended_at = COALESCE(ended_at, ?2),
                    expires_at = COALESCE(expires_at, ?3)
                 WHERE session_id = ?1
                   AND state = 'running'
                   AND pid IS NULL
                   AND ended_at IS NULL",
                rusqlite::params![
                    session_id,
                    i64::try_from(ended_at_ms).unwrap_or(i64::MAX),
                    i64::try_from(expires_at_ms).unwrap_or(i64::MAX),
                ],
            )
            .map_err(|error| format!("cannot bound unsettled exec session: {error}"))?;
        Ok(changed == 1)
    }

    pub fn get_unsettled_exec_session(
        &self,
        session_id: &str,
    ) -> Result<Option<ClosedExecSessionRecord>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_id, started_at, ended_at, exit_code, signal, expires_at
                 FROM exec_sessions
                 WHERE session_id = ?1 AND state = 'running' AND pid IS NULL",
            )
            .map_err(|error| format!("cannot prepare unsettled exec session query: {error}"))?;
        let mut rows = stmt
            .query_map([session_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i32>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                ))
            })
            .map_err(|error| format!("cannot query unsettled exec session: {error}"))?;
        match rows.next() {
            Some(row) => {
                let (session_id, started_at, ended_at, exit_code, signal, expires_at) =
                    row.map_err(|error| format!("cannot decode unsettled exec session: {error}"))?;
                Ok(Some(ClosedExecSessionRecord {
                    session_id,
                    started_at_ms: u64::try_from(started_at).unwrap_or(0),
                    ended_at_ms: ended_at.map(|value| u64::try_from(value).unwrap_or(0)),
                    exit_code,
                    signal,
                    expires_at_ms: expires_at.map(|value| u64::try_from(value).unwrap_or(0)),
                }))
            }
            None => Ok(None),
        }
    }

    pub fn mark_exec_session_abandoned(
        &self,
        session_id: &str,
        ended_at_ms: u64,
        exit_code: Option<i32>,
        signal: Option<&str>,
        expires_at_ms: u64,
    ) -> Result<(), String> {
        let changed = self
            .conn
            .execute(
                "UPDATE exec_sessions SET
                    ended_at = ?2,
                    exit_code = ?3,
                    signal = ?4,
                    state = 'abandoned',
                    expires_at = ?5
                 WHERE session_id = ?1 AND state = 'running'",
                rusqlite::params![
                    session_id,
                    i64::try_from(ended_at_ms).unwrap_or(i64::MAX),
                    exit_code,
                    signal,
                    i64::try_from(expires_at_ms).unwrap_or(i64::MAX),
                ],
            )
            .map_err(|error| format!("cannot mark abandoned exec session: {error}"))?;
        if changed == 1 {
            Ok(())
        } else {
            Err(format!(
                "cannot mark abandoned exec session {session_id}: durable running row is missing"
            ))
        }
    }

    pub fn get_abandoned_exec_session(
        &self,
        session_id: &str,
    ) -> Result<Option<ClosedExecSessionRecord>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_id, started_at, ended_at, exit_code, signal, expires_at
                 FROM exec_sessions
                 WHERE session_id = ?1 AND state = 'abandoned'",
            )
            .map_err(|error| format!("cannot prepare abandoned exec session query: {error}"))?;
        let mut rows = stmt
            .query_map([session_id], |row| {
                let session_id: String = row.get(0)?;
                let started_at: i64 = row.get(1)?;
                let ended_at: Option<i64> = row.get(2)?;
                let exit_code: Option<i32> = row.get(3)?;
                let signal: Option<String> = row.get(4)?;
                let expires_at: Option<i64> = row.get(5)?;
                Ok((
                    session_id, started_at, ended_at, exit_code, signal, expires_at,
                ))
            })
            .map_err(|error| format!("cannot query abandoned exec session: {error}"))?;
        match rows.next() {
            Some(row) => {
                let (session_id, started_at, ended_at, exit_code, signal, expires_at) =
                    row.map_err(|error| format!("cannot decode abandoned exec session: {error}"))?;
                Ok(Some(ClosedExecSessionRecord {
                    session_id,
                    started_at_ms: u64::try_from(started_at).unwrap_or(0),
                    ended_at_ms: ended_at.map(|value| u64::try_from(value).unwrap_or(0)),
                    exit_code,
                    signal,
                    expires_at_ms: expires_at.map(|value| u64::try_from(value).unwrap_or(0)),
                }))
            }
            None => Ok(None),
        }
    }

    pub fn closed_exec_sessions(
        &self,
        now_ms: u64,
        limit: usize,
    ) -> Result<Vec<ClosedExecSessionRecord>, String> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let now_i64 = i64::try_from(now_ms).unwrap_or(i64::MAX);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_id, started_at, ended_at, exit_code, signal, expires_at
                 FROM exec_sessions
                 WHERE state = 'closed' AND (expires_at IS NULL OR expires_at > ?1)
                 ORDER BY COALESCE(ended_at, started_at) DESC, started_at DESC, session_id DESC
                 LIMIT ?2",
            )
            .map_err(|error| format!("cannot prepare closed exec sessions query: {error}"))?;
        let rows = stmt
            .query_map(rusqlite::params![now_i64, limit], |row| {
                let session_id: String = row.get(0)?;
                let started_at: i64 = row.get(1)?;
                let ended_at: Option<i64> = row.get(2)?;
                let exit_code: Option<i32> = row.get(3)?;
                let signal: Option<String> = row.get(4)?;
                let expires_at: Option<i64> = row.get(5)?;
                Ok((
                    session_id, started_at, ended_at, exit_code, signal, expires_at,
                ))
            })
            .map_err(|error| format!("cannot query closed exec sessions: {error}"))?;
        let mut result = Vec::new();
        for row in rows {
            let (session_id, started_at, ended_at, exit_code, signal, expires_at) =
                row.map_err(|error| format!("cannot decode closed exec sessions row: {error}"))?;
            let started_at_ms = u64::try_from(started_at).unwrap_or(0);
            let ended_at_ms = ended_at.map(|v| u64::try_from(v).unwrap_or(0));
            let expires_at_ms = expires_at.map(|v| u64::try_from(v).unwrap_or(0));
            result.push(ClosedExecSessionRecord {
                session_id,
                started_at_ms,
                ended_at_ms,
                exit_code,
                signal,
                expires_at_ms,
            });
        }
        Ok(result)
    }

    /// `closed_before_restart` rows whose retention window is still open —
    /// settled-dead sessions that must stay listable and readable across
    /// further restarts (Codex 7038025777 P2). Live-fence states
    /// (`reaped_on_restart`, `detached_unverified`) are not matched.
    pub fn closed_before_restart_exec_sessions(
        &self,
        now_ms: u64,
        limit: usize,
    ) -> Result<Vec<ClosedExecSessionRecord>, String> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let now_i64 = i64::try_from(now_ms).unwrap_or(i64::MAX);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_id, started_at, ended_at, exit_code, signal, expires_at
                 FROM exec_sessions
                 WHERE state = 'closed_before_restart'
                   AND (expires_at IS NULL OR expires_at > ?1)
                 ORDER BY COALESCE(ended_at, started_at) DESC, started_at DESC, session_id DESC
                 LIMIT ?2",
            )
            .map_err(|error| format!("cannot prepare recovered exec sessions query: {error}"))?;
        let rows = stmt
            .query_map(rusqlite::params![now_i64, limit], |row| {
                let session_id: String = row.get(0)?;
                let started_at: i64 = row.get(1)?;
                let ended_at: Option<i64> = row.get(2)?;
                let exit_code: Option<i32> = row.get(3)?;
                let signal: Option<String> = row.get(4)?;
                let expires_at: Option<i64> = row.get(5)?;
                Ok((
                    session_id, started_at, ended_at, exit_code, signal, expires_at,
                ))
            })
            .map_err(|error| format!("cannot query recovered exec sessions: {error}"))?;
        let mut result = Vec::new();
        for row in rows {
            let (session_id, started_at, ended_at, exit_code, signal, expires_at) =
                row.map_err(|error| format!("cannot decode recovered exec sessions row: {error}"))?;
            let started_at_ms = u64::try_from(started_at).unwrap_or(0);
            let ended_at_ms = ended_at.map(|v| u64::try_from(v).unwrap_or(0));
            let expires_at_ms = expires_at.map(|v| u64::try_from(v).unwrap_or(0));
            result.push(ClosedExecSessionRecord {
                session_id,
                started_at_ms,
                ended_at_ms,
                exit_code,
                signal,
                expires_at_ms,
            });
        }
        Ok(result)
    }

    pub fn unexpired_exec_session_ids(
        &self,
        now_ms: u64,
    ) -> Result<std::collections::HashSet<String>, String> {
        let now_i64 = i64::try_from(now_ms).unwrap_or(i64::MAX);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_id FROM exec_sessions
                 WHERE expires_at IS NULL OR expires_at > ?1",
            )
            .map_err(|error| format!("cannot prepare unexpired exec sessions query: {error}"))?;
        let rows = stmt
            .query_map([now_i64], |row| row.get::<_, String>(0))
            .map_err(|error| format!("cannot query unexpired exec sessions: {error}"))?;
        let mut result = std::collections::HashSet::new();
        for row in rows {
            result.insert(row.map_err(|error| format!("cannot decode session id: {error}"))?);
        }
        Ok(result)
    }

    #[cfg_attr(not(all(target_os = "macos", test)), allow(dead_code))] // macOS-only runtime-generation / service-rollback path
    pub fn stage_runtime_generation(
        &self,
        generation_id: &str,
        runtime_path: &str,
        sha256: &str,
        source: &str,
        now_ms: i64,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO runtime_generations (
                    generation_id, runtime_path, sha256, source, state,
                    installed_at, activated_at, deactivated_at
                 ) VALUES (?1, ?2, ?3, ?4, 'staged', ?5, NULL, NULL)
                 ON CONFLICT(generation_id) DO UPDATE SET
                    runtime_path = excluded.runtime_path,
                    sha256 = excluded.sha256,
                    source = excluded.source,
                    installed_at = MIN(runtime_generations.installed_at, excluded.installed_at)",
                params![generation_id, runtime_path, sha256, source, now_ms],
            )
            .map_err(|error| format!("cannot stage runtime generation: {error}"))?;
        Ok(())
    }

    #[cfg_attr(not(all(target_os = "macos", test)), allow(dead_code))] // macOS production path; exercised by state-store/updater tests
    pub fn activate_runtime_generation(
        &mut self,
        generation_id: &str,
        now_ms: i64,
    ) -> Result<(), String> {
        self.activate_runtime_generation_with_rollback(generation_id, None, now_ms)
    }

    #[cfg_attr(not(all(target_os = "macos", test)), allow(dead_code))] // macOS production path; exercised by state-store/updater tests
    pub fn activate_runtime_generation_with_rollback(
        &mut self,
        generation_id: &str,
        rollback_id: Option<&str>,
        now_ms: i64,
    ) -> Result<(), String> {
        self.activate_runtime_generation_inner(generation_id, rollback_id, now_ms, None)
    }

    #[cfg_attr(not(all(target_os = "macos", test)), allow(dead_code))] // macOS-only runtime-generation / service-rollback path
    pub fn activate_runtime_generation_with_transition(
        &mut self,
        generation_id: &str,
        rollback_id: Option<&str>,
        now_ms: i64,
        transition: &GenerationTransitionRecord,
    ) -> Result<(), String> {
        if transition.new_generation.as_deref() != Some(generation_id) {
            return Err(format!(
                "generation transition new_generation {:?} does not match activation {generation_id}",
                transition.new_generation
            ));
        }
        self.activate_runtime_generation_inner(generation_id, rollback_id, now_ms, Some(transition))
    }

    #[cfg_attr(not(all(target_os = "macos", test)), allow(dead_code))] // macOS-only runtime-generation / service-rollback path
    fn activate_runtime_generation_inner(
        &mut self,
        generation_id: &str,
        rollback_id: Option<&str>,
        now_ms: i64,
        transition: Option<&GenerationTransitionRecord>,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin generation activation: {error}"))?;
        let exists = tx
            .query_row(
                "SELECT COUNT(*) FROM runtime_generations WHERE generation_id = ?1",
                [generation_id],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|error| format!("cannot verify staged generation: {error}"))?;
        if exists != 1 {
            return Err(format!(
                "cannot activate unknown runtime generation {generation_id}"
            ));
        }
        tx.execute(
            "UPDATE runtime_generations
             SET state = 'previous', deactivated_at = ?1
             WHERE state = 'active' AND generation_id <> ?2",
            params![now_ms, generation_id],
        )
        .map_err(|error| format!("cannot demote active runtime generation: {error}"))?;
        let changed = tx
            .execute(
                "UPDATE runtime_generations
                 SET state = 'active', activated_at = COALESCE(activated_at, ?1),
                     deactivated_at = NULL
                 WHERE generation_id = ?2",
                params![now_ms, generation_id],
            )
            .map_err(|error| format!("cannot activate runtime generation: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "runtime generation activation updated {changed} rows"
            ));
        }
        if let Some(rollback_id) = rollback_id {
            tx.execute(
                "UPDATE service_rollbacks SET state = 'superseded'
                 WHERE state = 'ready' AND rollback_id <> ?1",
                [rollback_id],
            )
            .map_err(|error| format!("cannot supersede previous service rollback: {error}"))?;
            let changed = tx
                .execute(
                    "UPDATE service_rollbacks SET state = 'ready'
                     WHERE rollback_id = ?1 AND state = 'prepared'",
                    [rollback_id],
                )
                .map_err(|error| format!("cannot mark service rollback ready: {error}"))?;
            if changed != 1 {
                return Err(format!(
                    "service rollback activation expected one prepared row, updated {changed}"
                ));
            }
        }
        if let Some(transition) = transition {
            let detail = serde_json::to_string(transition)
                .map_err(|error| format!("cannot encode generation transition: {error}"))?;
            if detail.len() > 512 {
                return Err("generation transition detail exceeds service event bound".to_owned());
            }
            tx.execute(
                "INSERT INTO service_events (action, outcome, generation_id, at, detail)
                 VALUES ('generation_transition', 'committed', ?1, ?2, ?3)",
                params![generation_id, transition.timestamp_ms, detail],
            )
            .map_err(|error| format!("cannot record generation transition: {error}"))?;
        }
        clear_app_tx_commit_ownership(&tx)?;
        tx.commit()
            .map_err(|error| format!("cannot commit generation activation: {error}"))
    }

    pub fn latest_generation_transition(
        &self,
    ) -> Result<Option<GenerationTransitionRecord>, String> {
        let row = self
            .conn
            .query_row(
                "SELECT generation_id, at, detail
                 FROM service_events
                 WHERE action = 'generation_transition' AND outcome = 'committed'
                 ORDER BY event_id DESC LIMIT 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| format!("cannot read latest generation transition: {error}"))?;
        let Some((generation_id, at_ms, detail)) = row else {
            return Ok(None);
        };
        let transition: GenerationTransitionRecord = serde_json::from_str(&detail)
            .map_err(|error| format!("cannot decode latest generation transition: {error}"))?;
        if transition.new_generation != generation_id || transition.timestamp_ms != at_ms {
            return Err("generation transition event metadata is inconsistent".to_owned());
        }
        Ok(Some(transition))
    }

    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    pub fn active_runtime_generation(&self) -> Result<Option<RuntimeGenerationRecord>, String> {
        read_active_runtime_generation_in(&self.conn)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn runtime_generation(
        &self,
        generation_id: &str,
    ) -> Result<Option<RuntimeGenerationRecord>, String> {
        read_runtime_generation_in(&self.conn, generation_id)
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn record_app_tx_commit_ownership_for_test(
        &self,
        record: &AppTxCommitOwnershipRecord,
    ) -> Result<(), String> {
        let value = serde_json::to_string(record).map_err(|error| error.to_string())?;
        self.conn
            .execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![META_APP_TX_COMMIT_OWNERSHIP, value],
            )
            .map_err(|error| format!("cannot record test app transaction ownership: {error}"))?;
        Ok(())
    }

    #[cfg_attr(not(all(target_os = "macos", test)), allow(dead_code))] // macOS-only runtime-generation / service path
    pub fn record_service_event(
        &self,
        action: &str,
        outcome: &str,
        generation_id: Option<&str>,
        at_ms: i64,
        detail: Option<&str>,
    ) -> Result<(), String> {
        let detail = detail.map(|value| {
            let mut text = value.to_owned();
            if text.len() > 512 {
                text.truncate(512);
            }
            text
        });
        self.conn
            .execute(
                "INSERT INTO service_events (action, outcome, generation_id, at, detail)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![action, outcome, generation_id, at_ms, detail],
            )
            .map_err(|error| format!("cannot record service event: {error}"))?;
        Ok(())
    }

    #[cfg_attr(not(all(target_os = "macos", test)), allow(dead_code))] // macOS runtime-generation / service-rollback path
    pub fn record_generation_transition(
        &self,
        transition: &GenerationTransitionRecord,
    ) -> Result<(), String> {
        let detail = serde_json::to_string(transition)
            .map_err(|error| format!("cannot encode generation transition: {error}"))?;
        if detail.len() > 512 {
            return Err("generation transition detail exceeds service event bound".to_owned());
        }
        self.conn
            .execute(
                "INSERT INTO service_events (action, outcome, generation_id, at, detail)
                 VALUES ('generation_transition', 'committed', ?1, ?2, ?3)",
                params![
                    transition.new_generation.as_deref(),
                    transition.timestamp_ms,
                    detail
                ],
            )
            .map_err(|error| format!("cannot record generation transition: {error}"))?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn activate_bridge_runtime_generation_in(
        tx: &rusqlite::Transaction<'_>,
        generation_id: &str,
        runtime_path: &str,
        sha256: &str,
        now_ms: i64,
    ) -> Result<(), String> {
        tx.execute(
            "INSERT INTO runtime_generations (
                generation_id, runtime_path, sha256, source, state,
                installed_at, activated_at, deactivated_at
             ) VALUES (?1, ?2, ?3, 'legacy-bridge', 'staged', ?4, NULL, NULL)
             ON CONFLICT(generation_id) DO UPDATE SET
                runtime_path = excluded.runtime_path,
                sha256 = excluded.sha256,
                source = excluded.source,
                installed_at = MIN(runtime_generations.installed_at, excluded.installed_at)",
            params![generation_id, runtime_path, sha256, now_ms],
        )
        .map_err(|error| format!("cannot stage bridge runtime generation: {error}"))?;
        tx.execute(
            "UPDATE runtime_generations
             SET state = 'previous', deactivated_at = ?1
             WHERE state = 'active' AND generation_id <> ?2",
            params![now_ms, generation_id],
        )
        .map_err(|error| format!("cannot demote previous active runtime generation: {error}"))?;
        let changed = tx
            .execute(
                "UPDATE runtime_generations
                 SET state = 'active', activated_at = COALESCE(activated_at, ?1),
                     deactivated_at = NULL
                 WHERE generation_id = ?2",
                params![now_ms, generation_id],
            )
            .map_err(|error| format!("cannot activate bridge runtime generation: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "bridge runtime generation activation updated {changed} rows"
            ));
        }
        tx.execute(
            "UPDATE service_rollbacks SET state = 'superseded'
             WHERE state = 'ready' AND activated_generation_id <> ?1",
            [generation_id],
        )
        .map_err(|error| format!("cannot supersede stale service rollback: {error}"))?;
        clear_app_tx_commit_ownership(tx)
    }

    #[cfg(target_os = "macos")]
    fn bridge_runtime_ledger_matches(
        conn: &Connection,
        generation_id: &str,
        runtime_path: &str,
        sha256: &str,
    ) -> Result<bool, String> {
        let active_matches = read_active_runtime_generation_in(conn)?.is_some_and(|record| {
            record.generation_id == generation_id
                && record.runtime_path == runtime_path
                && record.sha256 == sha256
        });
        if !active_matches {
            return Ok(false);
        }
        let stale_ready_rollback = read_latest_ready_service_rollback_in(conn)?
            .is_some_and(|rb| rb.activated_generation_id != generation_id);
        Ok(!stale_ready_rollback)
    }

    /// Record a bridge owner takeover generation transition at most once per
    /// `trigger` (which encodes the `job_id`), activate the target generation
    /// in `runtime_generations` (superseding any stale `ready` rollback for
    /// a prior generation), and always prove live store read/write health
    /// inside an IMMEDIATE transaction. On retries for the same job, avoids
    /// appending duplicate user-visible `service_events` rows by running an
    /// ephemeral probe row in `meta`.
    #[cfg(target_os = "macos")]
    pub(crate) fn verify_and_record_bridge_generation_transition_once(
        &mut self,
        transition: &GenerationTransitionRecord,
        target_runtime_path: &str,
        target_sha256: &str,
    ) -> Result<(), String> {
        let target_generation = transition
            .new_generation
            .as_deref()
            .ok_or_else(|| "bridge generation transition missing new_generation".to_owned())?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin bridge store rw transaction: {error}"))?;
        let already_recorded = {
            let mut stmt = tx
                .prepare(
                    "SELECT detail FROM service_events
                     WHERE action = 'generation_transition'
                       AND outcome = 'committed'
                       AND generation_id IS ?1
                     ORDER BY event_id DESC",
                )
                .map_err(|error| format!("cannot query generation transitions: {error}"))?;
            let mut rows = stmt
                .query(params![transition.new_generation.as_deref()])
                .map_err(|error| format!("cannot iterate generation transitions: {error}"))?;
            let mut found = false;
            while let Some(row) = rows
                .next()
                .map_err(|error| format!("cannot read generation transition row: {error}"))?
            {
                let detail: String = row.get(0).map_err(|error| {
                    format!("cannot decode generation transition detail: {error}")
                })?;
                if let Ok(existing) = serde_json::from_str::<GenerationTransitionRecord>(&detail)
                    && existing.trigger == transition.trigger
                    && existing.previous_generation == transition.previous_generation
                    && existing.new_generation == transition.new_generation
                {
                    found = true;
                    break;
                }
            }
            found
        };

        if already_recorded {
            if !Self::bridge_runtime_ledger_matches(
                &tx,
                target_generation,
                target_runtime_path,
                target_sha256,
            )? {
                Self::activate_bridge_runtime_generation_in(
                    &tx,
                    target_generation,
                    target_runtime_path,
                    target_sha256,
                    transition.timestamp_ms,
                )?;
                if !Self::bridge_runtime_ledger_matches(
                    &tx,
                    target_generation,
                    target_runtime_path,
                    target_sha256,
                )? {
                    return Err("bridge runtime generation ledger readback mismatch".to_owned());
                }
            }
            let probe_value = format!("{}:{}", transition.trigger, transition.timestamp_ms);
            tx.execute(
                "INSERT INTO meta (key, value) VALUES ('bridge_owner_rw_probe', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![&probe_value],
            )
            .map_err(|error| format!("cannot write business store rw probe: {error}"))?;
            let readback: Option<String> = tx
                .query_row(
                    "SELECT value FROM meta WHERE key = 'bridge_owner_rw_probe'",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| format!("cannot read back business store rw probe: {error}"))?;
            if readback.as_deref() != Some(probe_value.as_str()) {
                return Err("business state store rw probe readback mismatch".to_owned());
            }
            tx.execute("DELETE FROM meta WHERE key = 'bridge_owner_rw_probe'", [])
                .map_err(|error| format!("cannot clean up business store rw probe: {error}"))?;
        } else {
            let prior_ts = tx
                .query_row(
                    "SELECT at FROM service_events
                     WHERE action = 'generation_transition' AND outcome = 'committed'
                     ORDER BY event_id DESC LIMIT 1",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .map_err(|error| format!("cannot read latest generation transition ts: {error}"))?
                .unwrap_or(0);
            let final_transition = GenerationTransitionRecord {
                timestamp_ms: transition.timestamp_ms.max(prior_ts.saturating_add(1)),
                ..transition.clone()
            };
            Self::activate_bridge_runtime_generation_in(
                &tx,
                target_generation,
                target_runtime_path,
                target_sha256,
                final_transition.timestamp_ms,
            )?;
            let detail = serde_json::to_string(&final_transition)
                .map_err(|error| format!("cannot encode generation transition: {error}"))?;
            if detail.len() > 512 {
                return Err("generation transition detail exceeds service event bound".to_owned());
            }
            tx.execute(
                "INSERT INTO service_events (action, outcome, generation_id, at, detail)
                 VALUES ('generation_transition', 'committed', ?1, ?2, ?3)",
                params![
                    final_transition.new_generation.as_deref(),
                    final_transition.timestamp_ms,
                    &detail
                ],
            )
            .map_err(|error| format!("cannot record generation transition: {error}"))?;
            let readback_detail: String = tx
                .query_row(
                    "SELECT detail FROM service_events
                     WHERE action = 'generation_transition' AND outcome = 'committed'
                     ORDER BY event_id DESC LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .map_err(|error| format!("cannot read back generation transition: {error}"))?;
            let readback: GenerationTransitionRecord = serde_json::from_str(&readback_detail)
                .map_err(|error| {
                    format!("cannot decode readback generation transition: {error}")
                })?;
            if readback != final_transition
                || !Self::bridge_runtime_ledger_matches(
                    &tx,
                    target_generation,
                    target_runtime_path,
                    target_sha256,
                )?
            {
                return Err("business state store readback verification failed".to_owned());
            }
        }

        tx.commit()
            .map_err(|error| format!("cannot commit bridge store rw verification: {error}"))
    }

    #[cfg_attr(not(all(target_os = "macos", test)), allow(dead_code))] // macOS-only runtime-generation / service-rollback path
    pub fn prepare_service_rollback(&self, record: &ServiceRollbackRecord) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO service_rollbacks (
                    rollback_id, source_kind, activated_generation_id,
                    server_plist_backup, watchdog_plist_backup,
                    previous_current_target, server_was_loaded,
                    watchdog_was_loaded, created_at, state, consumed_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'prepared', NULL)",
                params![
                    record.rollback_id,
                    record.source_kind,
                    record.activated_generation_id,
                    record.server_plist_backup,
                    record.watchdog_plist_backup,
                    record.previous_current_target,
                    i64::from(record.server_was_loaded),
                    i64::from(record.watchdog_was_loaded),
                    record.created_at,
                ],
            )
            .map_err(|error| format!("cannot prepare service rollback: {error}"))?;
        Ok(())
    }

    #[cfg_attr(not(test), allow(dead_code))] // updater/state-store tests
    pub fn mark_service_rollback_ready(&mut self, rollback_id: &str) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin rollback-ready transition: {error}"))?;
        tx.execute(
            "UPDATE service_rollbacks SET state = 'superseded'
             WHERE state = 'ready' AND rollback_id <> ?1",
            [rollback_id],
        )
        .map_err(|error| format!("cannot supersede previous service rollback: {error}"))?;
        let changed = tx
            .execute(
                "UPDATE service_rollbacks SET state = 'ready'
                 WHERE rollback_id = ?1 AND state = 'prepared'",
                [rollback_id],
            )
            .map_err(|error| format!("cannot mark service rollback ready: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "service rollback ready transition expected one prepared row, updated {changed}"
            ));
        }
        tx.commit()
            .map_err(|error| format!("cannot commit rollback-ready transition: {error}"))
    }

    #[cfg_attr(not(all(target_os = "macos", test)), allow(dead_code))] // macOS runtime-generation / service-rollback path
    pub fn mark_prepared_service_rollback(
        &self,
        rollback_id: &str,
        state: &str,
        at_ms: i64,
    ) -> Result<(), String> {
        let changed = self
            .conn
            .execute(
                "UPDATE service_rollbacks
                 SET state = ?2, consumed_at = ?3
                 WHERE rollback_id = ?1 AND state IN ('prepared', 'ready')",
                params![rollback_id, state, at_ms],
            )
            .map_err(|error| format!("cannot settle prepared service rollback: {error}"))?;
        if changed == 1 {
            Ok(())
        } else {
            Err(format!(
                "prepared service rollback transition updated {changed} rows"
            ))
        }
    }

    #[cfg_attr(not(all(target_os = "macos", test)), allow(dead_code))] // macOS production path; exercised by state-store/updater tests
    pub fn begin_latest_service_rollback(
        &mut self,
    ) -> Result<Option<ServiceRollbackRecord>, String> {
        let Some(record) = self.latest_ready_service_rollback()? else {
            return Ok(None);
        };
        self.claim_service_rollback(&record.rollback_id).map(Some)
    }

    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    pub fn latest_ready_service_rollback(&self) -> Result<Option<ServiceRollbackRecord>, String> {
        read_latest_ready_service_rollback_in(&self.conn)
    }

    #[cfg_attr(not(all(target_os = "macos", test)), allow(dead_code))] // macOS runtime-generation / service-rollback path
    pub fn protected_service_rollbacks(&self) -> Result<Vec<ServiceRollbackRecord>, String> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT rollback_id, source_kind, activated_generation_id,
                        server_plist_backup, watchdog_plist_backup,
                        previous_current_target, server_was_loaded,
                        watchdog_was_loaded, created_at, state
                 FROM service_rollbacks
                 WHERE state IN ('prepared', 'ready', 'consuming')
                 ORDER BY created_at DESC",
            )
            .map_err(|error| format!("cannot prepare protected service rollback read: {error}"))?;
        let rows = statement
            .query_map([], decode_service_rollback)
            .map_err(|error| format!("cannot read protected service rollbacks: {error}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot decode protected service rollback: {error}"))
    }

    #[cfg_attr(
        not(any(target_os = "macos", target_os = "windows", test)),
        allow(dead_code)
    )]
    pub fn claim_service_rollback(
        &mut self,
        rollback_id: &str,
    ) -> Result<ServiceRollbackRecord, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin service rollback claim: {error}"))?;
        let record = tx
            .query_row(
                "SELECT rollback_id, source_kind, activated_generation_id,
                        server_plist_backup, watchdog_plist_backup,
                        previous_current_target, server_was_loaded,
                        watchdog_was_loaded, created_at, state
                 FROM service_rollbacks
                 WHERE rollback_id = ?1 AND state = 'ready'",
                [rollback_id],
                decode_service_rollback,
            )
            .optional()
            .map_err(|error| format!("cannot read service rollback claim {rollback_id}: {error}"))?
            .ok_or_else(|| format!("service rollback {rollback_id} is no longer ready"))?;
        let changed = tx
            .execute(
                "UPDATE service_rollbacks SET state = 'consuming'
                 WHERE rollback_id = ?1 AND state = 'ready'",
                [rollback_id],
            )
            .map_err(|error| format!("cannot claim service rollback {rollback_id}: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "service rollback claim lost concurrent race for {rollback_id}"
            ));
        }
        tx.commit().map_err(|error| {
            format!("cannot commit service rollback claim {rollback_id}: {error}")
        })?;
        Ok(ServiceRollbackRecord {
            state: "consuming".to_owned(),
            ..record
        })
    }

    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    pub fn service_rollback_by_id(
        &self,
        rollback_id: &str,
    ) -> Result<Option<ServiceRollbackRecord>, String> {
        self.conn
            .query_row(
                "SELECT rollback_id, source_kind, activated_generation_id,
                        server_plist_backup, watchdog_plist_backup,
                        previous_current_target, server_was_loaded,
                        watchdog_was_loaded, created_at, state
                 FROM service_rollbacks WHERE rollback_id = ?1",
                [rollback_id],
                decode_service_rollback,
            )
            .optional()
            .map_err(|error| format!("cannot read service rollback {rollback_id}: {error}"))
    }

    #[cfg_attr(not(all(target_os = "macos", test)), allow(dead_code))] // macOS-only runtime-generation / service-rollback path
    pub fn recover_service_rollback_after_guardian(
        &self,
        rollback_id: &str,
        mode: &str,
        at_ms: i64,
    ) -> Result<(), String> {
        let (from_states, target_state, consumed_at) = match mode {
            "install" => (
                &["prepared", "rollback_failed"][..],
                "auto_rolled_back",
                Some(at_ms),
            ),
            "rollback" => (&["consuming", "rollback_failed"][..], "ready", None),
            _ => return Err(format!("unknown guardian rollback recovery mode {mode}")),
        };
        let existing = self
            .service_rollback_by_id(rollback_id)?
            .ok_or_else(|| format!("guardian rollback {rollback_id} is missing"))?;
        if existing.state == target_state {
            return Ok(());
        }
        if !from_states.contains(&existing.state.as_str()) {
            return Err(format!(
                "guardian refuses rollback {rollback_id} transition from {} to {target_state}",
                existing.state
            ));
        }
        let changed = self
            .conn
            .execute(
                "UPDATE service_rollbacks SET state = ?2, consumed_at = ?3
                 WHERE rollback_id = ?1 AND state = ?4",
                params![rollback_id, target_state, consumed_at, existing.state],
            )
            .map_err(|error| format!("cannot settle guardian rollback {rollback_id}: {error}"))?;
        if changed == 1 {
            Ok(())
        } else {
            Err(format!(
                "guardian rollback transition lost concurrent race for {rollback_id}"
            ))
        }
    }

    #[cfg_attr(
        not(any(target_os = "macos", target_os = "windows", test)),
        allow(dead_code)
    )]
    pub fn finish_service_rollback(
        &self,
        rollback_id: &str,
        state: &str,
        at_ms: i64,
    ) -> Result<(), String> {
        let changed = self
            .conn
            .execute(
                "UPDATE service_rollbacks
                 SET state = ?2,
                     consumed_at = CASE WHEN ?2 = 'ready' THEN NULL ELSE ?3 END
                 WHERE rollback_id = ?1 AND state = 'consuming'",
                params![rollback_id, state, at_ms],
            )
            .map_err(|error| format!("cannot finish service rollback: {error}"))?;
        if changed == 1 {
            Ok(())
        } else {
            Err(format!("service rollback finish updated {changed} rows"))
        }
    }

    #[cfg_attr(
        not(any(target_os = "macos", target_os = "windows", test)),
        allow(dead_code)
    )]
    pub fn complete_service_rollback(
        &mut self,
        rollback_id: &str,
        activated_generation_id: &str,
        previous_generation_id: Option<&str>,
        at_ms: i64,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin completed service rollback: {error}"))?;
        let active = tx
            .query_row(
                "SELECT generation_id FROM runtime_generations WHERE state = 'active'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| format!("cannot read active generation during rollback: {error}"))?;
        if active.as_deref() != Some(activated_generation_id) {
            return Err(format!(
                "active generation changed before rollback completion: expected {activated_generation_id}, got {}",
                active.as_deref().unwrap_or("none")
            ));
        }
        tx.execute(
            "UPDATE runtime_generations
             SET state = 'rolled_back', deactivated_at = ?1
             WHERE generation_id = ?2 AND state = 'active'",
            params![at_ms, activated_generation_id],
        )
        .map_err(|error| format!("cannot retire rolled-back generation: {error}"))?;
        if let Some(previous_generation_id) = previous_generation_id {
            let changed = tx
                .execute(
                    "UPDATE runtime_generations
                     SET state = 'active', deactivated_at = NULL,
                         activated_at = COALESCE(activated_at, ?1)
                     WHERE generation_id = ?2",
                    params![at_ms, previous_generation_id],
                )
                .map_err(|error| format!("cannot reactivate previous generation: {error}"))?;
            if changed != 1 {
                return Err(format!(
                    "cannot reactivate previous generation {previous_generation_id}"
                ));
            }
            tx.execute(
                "UPDATE service_rollbacks
                 SET state = 'ready', consumed_at = NULL
                 WHERE rollback_id = (
                     SELECT rollback_id FROM service_rollbacks
                     WHERE activated_generation_id = ?1 AND state = 'superseded'
                     ORDER BY created_at DESC LIMIT 1
                 )",
                [previous_generation_id],
            )
            .map_err(|error| {
                format!(
                    "cannot reactivate rollback chain for previous generation {previous_generation_id}: {error}"
                )
            })?;
        }
        let changed = tx
            .execute(
                "UPDATE service_rollbacks
                 SET state = 'consumed', consumed_at = ?2
                 WHERE rollback_id = ?1 AND state = 'consuming'",
                params![rollback_id, at_ms],
            )
            .map_err(|error| format!("cannot consume service rollback: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "service rollback consume expected one claimed row, updated {changed}"
            ));
        }
        clear_app_tx_commit_ownership(&tx)?;
        tx.commit()
            .map_err(|error| format!("cannot commit completed service rollback: {error}"))
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))] // macOS-only runtime-generation / service-rollback path
    #[allow(clippy::too_many_arguments)]
    pub fn commit_app_bundle_generation(
        &mut self,
        generation_id: &str,
        runtime_path: &str,
        sha256: &str,
        source: &str,
        rollback: &ServiceRollbackRecord,
        now_ms: i64,
        transition: &GenerationTransitionRecord,
        transaction_id: &str,
    ) -> Result<(), String> {
        if transition.new_generation.as_deref() != Some(generation_id) {
            return Err(format!(
                "generation transition new_generation {:?} does not match activation {generation_id}",
                transition.new_generation
            ));
        }
        let detail = serde_json::to_string(transition)
            .map_err(|error| format!("cannot encode generation transition: {error}"))?;
        if detail.len() > 512 {
            return Err("generation transition detail exceeds service event bound".to_owned());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin app bundle generation commit: {error}"))?;
        tx.execute(
            "INSERT INTO runtime_generations (
                generation_id, runtime_path, sha256, source, state,
                installed_at, activated_at, deactivated_at
             ) VALUES (?1, ?2, ?3, ?4, 'staged', ?5, NULL, NULL)
             ON CONFLICT(generation_id) DO UPDATE SET
                runtime_path = excluded.runtime_path,
                sha256 = excluded.sha256,
                source = excluded.source,
                installed_at = MIN(runtime_generations.installed_at, excluded.installed_at)",
            params![generation_id, runtime_path, sha256, source, now_ms],
        )
        .map_err(|error| format!("cannot stage runtime generation: {error}"))?;
        tx.execute(
            "INSERT INTO service_rollbacks (
                rollback_id, source_kind, activated_generation_id,
                server_plist_backup, watchdog_plist_backup,
                previous_current_target, server_was_loaded,
                watchdog_was_loaded, created_at, state, consumed_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'prepared', NULL)",
            params![
                rollback.rollback_id,
                rollback.source_kind,
                rollback.activated_generation_id,
                rollback.server_plist_backup,
                rollback.watchdog_plist_backup,
                rollback.previous_current_target,
                i64::from(rollback.server_was_loaded),
                i64::from(rollback.watchdog_was_loaded),
                rollback.created_at,
            ],
        )
        .map_err(|error| format!("cannot prepare service rollback: {error}"))?;
        tx.execute(
            "UPDATE runtime_generations
             SET state = 'previous', deactivated_at = ?1
             WHERE state = 'active' AND generation_id <> ?2",
            params![now_ms, generation_id],
        )
        .map_err(|error| format!("cannot demote active runtime generation: {error}"))?;
        let changed = tx
            .execute(
                "UPDATE runtime_generations
                 SET state = 'active', activated_at = COALESCE(activated_at, ?1),
                     deactivated_at = NULL
                 WHERE generation_id = ?2",
                params![now_ms, generation_id],
            )
            .map_err(|error| format!("cannot activate runtime generation: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "runtime generation activation updated {changed} rows"
            ));
        }
        tx.execute(
            "UPDATE service_rollbacks SET state = 'superseded'
             WHERE state = 'ready' AND rollback_id <> ?1",
            [rollback.rollback_id.as_str()],
        )
        .map_err(|error| format!("cannot supersede previous service rollback: {error}"))?;
        let changed = tx
            .execute(
                "UPDATE service_rollbacks SET state = 'ready'
                 WHERE rollback_id = ?1 AND state = 'prepared'",
                [rollback.rollback_id.as_str()],
            )
            .map_err(|error| format!("cannot mark service rollback ready: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "service rollback activation expected one prepared row, updated {changed}"
            ));
        }
        tx.execute(
            "INSERT INTO service_events (action, outcome, generation_id, at, detail)
             VALUES ('generation_transition', 'committed', ?1, ?2, ?3)",
            params![generation_id, transition.timestamp_ms, detail],
        )
        .map_err(|error| format!("cannot record generation transition: {error}"))?;
        upsert_app_tx_commit_ownership(
            &tx,
            &AppTxCommitOwnershipRecord {
                transaction_id: transaction_id.to_owned(),
                kind: "update".to_owned(),
                generation_id: generation_id.to_owned(),
                rollback_id: Some(rollback.rollback_id.clone()),
            },
        )?;
        tx.commit()
            .map_err(|error| format!("cannot commit app bundle generation activation: {error}"))
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))] // macOS-only runtime-generation / service-rollback path
    pub fn commit_ready_service_rollback(
        &mut self,
        rollback_id: &str,
        activated_generation_id: &str,
        previous_generation_id: Option<&str>,
        at_ms: i64,
        transition: &GenerationTransitionRecord,
        transaction_id: &str,
    ) -> Result<(), String> {
        let detail = serde_json::to_string(transition)
            .map_err(|error| format!("cannot encode generation transition: {error}"))?;
        if detail.len() > 512 {
            return Err("generation transition detail exceeds service event bound".to_owned());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin ready service rollback commit: {error}"))?;
        let active = tx
            .query_row(
                "SELECT generation_id FROM runtime_generations WHERE state = 'active'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| format!("cannot read active generation during rollback: {error}"))?;
        if active.as_deref() != Some(activated_generation_id) {
            return Err(format!(
                "active generation changed before rollback completion: expected {activated_generation_id}, got {}",
                active.as_deref().unwrap_or("none")
            ));
        }
        let changed = tx
            .execute(
                "UPDATE service_rollbacks
                 SET state = 'consumed', consumed_at = ?2
                 WHERE rollback_id = ?1 AND state = 'ready'",
                params![rollback_id, at_ms],
            )
            .map_err(|error| format!("cannot consume service rollback: {error}"))?;
        if changed != 1 {
            return Err(format!("service rollback {rollback_id} is no longer ready"));
        }
        tx.execute(
            "UPDATE runtime_generations
             SET state = 'rolled_back', deactivated_at = ?1
             WHERE generation_id = ?2 AND state = 'active'",
            params![at_ms, activated_generation_id],
        )
        .map_err(|error| format!("cannot retire rolled-back generation: {error}"))?;
        if let Some(previous_generation_id) = previous_generation_id {
            let changed = tx
                .execute(
                    "UPDATE runtime_generations
                     SET state = 'active', deactivated_at = NULL,
                         activated_at = COALESCE(activated_at, ?1)
                     WHERE generation_id = ?2",
                    params![at_ms, previous_generation_id],
                )
                .map_err(|error| format!("cannot reactivate previous generation: {error}"))?;
            if changed != 1 {
                return Err(format!(
                    "cannot reactivate previous generation {previous_generation_id}"
                ));
            }
            tx.execute(
                "UPDATE service_rollbacks
                 SET state = 'ready', consumed_at = NULL
                 WHERE rollback_id = (
                     SELECT rollback_id FROM service_rollbacks
                     WHERE activated_generation_id = ?1 AND state = 'superseded'
                     ORDER BY created_at DESC LIMIT 1
                 )",
                [previous_generation_id],
            )
            .map_err(|error| {
                format!(
                    "cannot reactivate rollback chain for previous generation {previous_generation_id}: {error}"
                )
            })?;
        }
        tx.execute(
            "INSERT INTO service_events (action, outcome, generation_id, at, detail)
             VALUES ('generation_transition', 'committed', ?1, ?2, ?3)",
            params![
                transition.new_generation.as_deref(),
                transition.timestamp_ms,
                detail
            ],
        )
        .map_err(|error| format!("cannot record generation transition: {error}"))?;
        upsert_app_tx_commit_ownership(
            &tx,
            &AppTxCommitOwnershipRecord {
                transaction_id: transaction_id.to_owned(),
                kind: "rollback".to_owned(),
                generation_id: previous_generation_id
                    .unwrap_or(activated_generation_id)
                    .to_owned(),
                rollback_id: Some(rollback_id.to_owned()),
            },
        )?;
        tx.commit()
            .map_err(|error| format!("cannot commit ready service rollback: {error}"))
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    #[allow(clippy::too_many_arguments)]
    pub fn commit_cross_layout_bare_restore(
        &mut self,
        source_rollback_id: &str,
        current_app_generation_id: &str,
        bare_generation_id: &str,
        bare_binary_sha256: &str,
        reactivate_rollback_id: Option<&str>,
        at_ms: i64,
        transition: &GenerationTransitionRecord,
        transaction_id: &str,
    ) -> Result<bool, String> {
        let detail = serde_json::to_string(transition)
            .map_err(|error| format!("cannot encode generation transition: {error}"))?;
        if detail.len() > 512 {
            return Err("generation transition detail exceeds service event bound".to_owned());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin cross-layout bare restore commit: {error}"))?;
        let active = tx
            .query_row(
                "SELECT generation_id FROM runtime_generations WHERE state = 'active'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| {
                format!("cannot read active generation during bare restore: {error}")
            })?;
        if active.as_deref() != Some(current_app_generation_id) {
            return Err(format!(
                "active generation changed before bare restore commit: expected {current_app_generation_id}, got {}",
                active.as_deref().unwrap_or("none")
            ));
        }
        let target_sha = tx
            .query_row(
                "SELECT sha256 FROM runtime_generations WHERE generation_id = ?1",
                [bare_generation_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| {
                format!("cannot read target bare generation {bare_generation_id}: {error}")
            })?
            .ok_or_else(|| {
                format!("target bare generation {bare_generation_id} missing from ledger")
            })?;
        if !target_sha.eq_ignore_ascii_case(bare_binary_sha256) {
            return Err(format!(
                "target bare generation {bare_generation_id} sha256 mismatch against ledger"
            ));
        }
        let consumed = tx
            .execute(
                "UPDATE service_rollbacks
                 SET state = 'consumed', consumed_at = ?2
                 WHERE rollback_id = ?1 AND state IN ('ready', 'superseded')",
                params![source_rollback_id, at_ms],
            )
            .map_err(|error| {
                format!("cannot consume source rollback {source_rollback_id}: {error}")
            })?;
        if consumed != 1 {
            return Err(format!(
                "source rollback {source_rollback_id} is no longer ready or superseded"
            ));
        }
        tx.execute(
            "UPDATE service_rollbacks
             SET state = 'superseded'
             WHERE state = 'ready'",
            [],
        )
        .map_err(|error| format!("cannot supersede stale ready rollbacks: {error}"))?;
        tx.execute(
            "UPDATE runtime_generations
             SET state = 'rolled_back', deactivated_at = ?1
             WHERE generation_id = ?2 AND state = 'active'",
            params![at_ms, current_app_generation_id],
        )
        .map_err(|error| {
            format!("cannot retire app generation {current_app_generation_id}: {error}")
        })?;
        let reactivated_gen = tx
            .execute(
                "UPDATE runtime_generations
                 SET state = 'active', deactivated_at = NULL,
                     activated_at = COALESCE(activated_at, ?1)
                 WHERE generation_id = ?2",
                params![at_ms, bare_generation_id],
            )
            .map_err(|error| {
                format!("cannot reactivate bare generation {bare_generation_id}: {error}")
            })?;
        if reactivated_gen != 1 {
            return Err(format!(
                "cannot reactivate bare generation {bare_generation_id}"
            ));
        }
        let reactivated_rollback = if let Some(rb_id) = reactivate_rollback_id {
            let changed = tx
                .execute(
                    "UPDATE service_rollbacks
                     SET state = 'ready', consumed_at = NULL
                     WHERE rollback_id = ?1
                       AND activated_generation_id = ?2
                       AND state = 'superseded'",
                    params![rb_id, bare_generation_id],
                )
                .map_err(|error| {
                    format!("cannot reactivate validated bare rollback {rb_id}: {error}")
                })?;
            if changed != 1 {
                return Err(format!(
                    "validated bare rollback {rb_id} disappeared before commit"
                ));
            }
            true
        } else {
            false
        };
        tx.execute(
            "INSERT INTO service_events (action, outcome, generation_id, at, detail)
             VALUES ('generation_transition', 'committed', ?1, ?2, ?3)",
            params![
                transition.new_generation.as_deref(),
                transition.timestamp_ms,
                detail
            ],
        )
        .map_err(|error| format!("cannot record bare restore generation transition: {error}"))?;
        upsert_app_tx_commit_ownership(
            &tx,
            &AppTxCommitOwnershipRecord {
                transaction_id: transaction_id.to_owned(),
                kind: "restore_bare".to_owned(),
                generation_id: bare_generation_id.to_owned(),
                rollback_id: Some(source_rollback_id.to_owned()),
            },
        )?;
        tx.commit()
            .map_err(|error| format!("cannot commit cross-layout bare restore: {error}"))?;
        Ok(reactivated_rollback)
    }
}

#[cfg_attr(not(all(target_os = "macos", test)), allow(dead_code))] // macOS-only runtime-generation / service-rollback path
fn decode_service_rollback(row: &rusqlite::Row<'_>) -> rusqlite::Result<ServiceRollbackRecord> {
    Ok(ServiceRollbackRecord {
        rollback_id: row.get(0)?,
        source_kind: row.get(1)?,
        activated_generation_id: row.get(2)?,
        server_plist_backup: row.get(3)?,
        watchdog_plist_backup: row.get(4)?,
        previous_current_target: row.get(5)?,
        server_was_loaded: row.get::<_, i64>(6)? != 0,
        watchdog_was_loaded: row.get::<_, i64>(7)? != 0,
        created_at: row.get(8)?,
        state: row.get(9)?,
    })
}

// ---------------------------------------------------------------------------
// Transaction handle
// ---------------------------------------------------------------------------

/// A live SQLite transaction. Dropping it without commit rolls back.
#[cfg_attr(not(test), allow(dead_code))] // state-store tests
pub struct Tx<'conn> {
    conn: &'conn rusqlite::Transaction<'conn>,
}

impl Tx<'_> {
    /// Execute a statement with no parameters.
    #[cfg_attr(not(test), allow(dead_code))] // state-store tests
    pub fn execute(&mut self, sql: &str) -> Result<usize, String> {
        self.conn
            .execute(sql, [])
            .map_err(|error| format!("tx execute failed: {error}"))
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

#[cfg_attr(not(test), allow(dead_code))] // state-store tests
fn list_names(conn: &Connection, sql: &str) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(sql)
        .map_err(|error| format!("state store list prepare failed: {error}"))?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| format!("state store list query failed: {error}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("state store list failed: {error}"))?;
    Ok(names)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

fn validate_operation_ledger_input(input: &OperationLedgerInput<'_>) -> Result<(), String> {
    if input.op_id.is_empty() || input.kind.is_empty() {
        return Err("operation ledger op_id and kind are required".to_owned());
    }
    Ok(())
}

fn upsert_operation_ledger(
    tx: &rusqlite::Transaction<'_>,
    input: &OperationLedgerInput<'_>,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO operations (
            op_id, kind, idempotency_key, request_hash, phase, state,
            created_at, updated_at, expires_at, result_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?9)
         ON CONFLICT(op_id) DO UPDATE SET
            phase = excluded.phase,
            state = excluded.state,
            updated_at = excluded.updated_at,
            expires_at = excluded.expires_at,
            result_json = excluded.result_json",
        params![
            input.op_id,
            input.kind,
            input.idempotency_key,
            input.request_hash,
            input.phase,
            input.state,
            input.now_ms,
            input.expires_at,
            input.result_json,
        ],
    )?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod test_hooks {
    use std::cell::Cell;

    thread_local! {
        static LEDGER_BATCH_FAIL_AFTER: Cell<Option<usize>> = const { Cell::new(None) };
    }

    /// Fail the next `put_operation_ledgers_atomic` at row `after` (pre-commit).
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn inject_ledger_batch_failure_after(after: Option<usize>) {
        LEDGER_BATCH_FAIL_AFTER.with(|slot| slot.set(after));
    }

    pub(crate) fn ledger_batch_failure_after() -> Option<usize> {
        LEDGER_BATCH_FAIL_AFTER.with(Cell::get)
    }
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowsPreviousGenerationAdopt {
    pub(crate) generation_id: String,
    pub(crate) runtime_path: String,
    pub(crate) sha256: String,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowsLedgerGenerationSnapshot {
    pub(crate) generation_id: String,
    pub(crate) prior: Option<RuntimeGenerationRecord>,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowsLedgerRollbackSnapshot {
    pub(crate) rollback_id: String,
    pub(crate) state: String,
    pub(crate) consumed_at: Option<i64>,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct WindowsLedgerRevertSnapshot {
    pub(crate) generations: Vec<WindowsLedgerGenerationSnapshot>,
    pub(crate) rollbacks: Vec<WindowsLedgerRollbackSnapshot>,
}

impl StateStore {
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub(crate) fn commit_windows_single_host_install(
        &mut self,
        generation_id: &str,
        runtime_path: &str,
        sha256: &str,
        adopt_previous: Option<&WindowsPreviousGenerationAdopt>,
        new_rollback: Option<&ServiceRollbackRecord>,
        now_ms: i64,
    ) -> Result<(), String> {
        if let Some(record) = new_rollback {
            if record.source_kind != "windows-single-host" {
                return Err(format!(
                    "Windows install rollback record has unexpected source_kind '{}'",
                    record.source_kind
                ));
            }
            if record.activated_generation_id != generation_id {
                return Err(format!(
                    "Windows install rollback record targets {}, expected {generation_id}",
                    record.activated_generation_id
                ));
            }
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin Windows single-host install commit: {error}"))?;
        if let Some(existing) = read_runtime_generation_in(&tx, generation_id)?
            && existing.sha256 != sha256
        {
            return Err(format!(
                "immutable Windows generation {generation_id} ledger SHA-256 mismatch"
            ));
        }
        if let Some(prev) = adopt_previous {
            if prev.generation_id == generation_id {
                return Err("cannot adopt the newly installed generation as previous".to_owned());
            }
            if read_active_runtime_generation_in(&tx)?.is_some() {
                return Err(format!(
                    "cannot adopt pre-ledger generation {} while ledger already has an active generation",
                    prev.generation_id
                ));
            }
            if read_runtime_generation_in(&tx, &prev.generation_id)?.is_some() {
                return Err(format!(
                    "cannot adopt pre-ledger generation {} because it already exists in ledger",
                    prev.generation_id
                ));
            }
            tx.execute(
                "INSERT INTO runtime_generations (
                    generation_id, runtime_path, sha256, source, state,
                    installed_at, activated_at, deactivated_at
                 ) VALUES (?1, ?2, ?3, 'windows-adopt', 'previous', ?4, ?4, ?4)",
                params![prev.generation_id, prev.runtime_path, prev.sha256, now_ms],
            )
            .map_err(|error| format!("cannot adopt previous Windows generation: {error}"))?;
        }
        tx.execute(
            "UPDATE runtime_generations
             SET state = 'previous', deactivated_at = ?1
             WHERE state = 'active' AND generation_id <> ?2",
            params![now_ms, generation_id],
        )
        .map_err(|error| format!("cannot demote active Windows generation: {error}"))?;
        let changed = tx
            .execute(
                "INSERT INTO runtime_generations (
                    generation_id, runtime_path, sha256, source, state,
                    installed_at, activated_at, deactivated_at
                 ) VALUES (?1, ?2, ?3, 'service-install', 'active', ?4, ?4, NULL)
                 ON CONFLICT(generation_id) DO UPDATE SET
                    runtime_path = excluded.runtime_path,
                    sha256 = excluded.sha256,
                    source = excluded.source,
                    state = 'active',
                    installed_at = MIN(runtime_generations.installed_at, excluded.installed_at),
                    activated_at = COALESCE(runtime_generations.activated_at, excluded.activated_at),
                    deactivated_at = NULL",
                params![generation_id, runtime_path, sha256, now_ms],
            )
            .map_err(|error| format!("cannot activate Windows generation: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "Windows generation activation updated {changed} rows"
            ));
        }
        tx.execute(
            "UPDATE service_rollbacks
             SET state = 'abandoned',
                 consumed_at = COALESCE(consumed_at, ?1)
             WHERE source_kind = 'windows-single-host'
               AND state IN ('prepared', 'consuming', 'rollback_failed')",
            [now_ms],
        )
        .map_err(|error| format!("cannot retire incomplete Windows rollbacks: {error}"))?;
        if let Some(record) = new_rollback {
            tx.execute(
                "UPDATE service_rollbacks SET state = 'superseded'
                 WHERE state = 'ready' AND rollback_id <> ?1",
                [record.rollback_id.as_str()],
            )
            .map_err(|error| format!("cannot supersede prior Windows rollback: {error}"))?;
            tx.execute(
                "INSERT INTO service_rollbacks (
                    rollback_id, source_kind, activated_generation_id,
                    server_plist_backup, watchdog_plist_backup,
                    previous_current_target, server_was_loaded,
                    watchdog_was_loaded, created_at, state, consumed_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'ready', NULL)",
                params![
                    record.rollback_id,
                    record.source_kind,
                    record.activated_generation_id,
                    record.server_plist_backup,
                    record.watchdog_plist_backup,
                    record.previous_current_target,
                    i64::from(record.server_was_loaded),
                    i64::from(record.watchdog_was_loaded),
                    record.created_at,
                ],
            )
            .map_err(|error| format!("cannot record ready Windows rollback: {error}"))?;
        }
        tx.commit()
            .map_err(|error| format!("cannot commit Windows single-host install: {error}"))
    }

    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub(crate) fn commit_windows_split_cutover(
        &mut self,
        generation_id: &str,
        runtime_path: &str,
        sha256: &str,
        adopt_previous: Option<&WindowsPreviousGenerationAdopt>,
        now_ms: i64,
    ) -> Result<WindowsLedgerRevertSnapshot, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin Windows split cutover commit: {error}"))?;
        if let Some(existing) = read_runtime_generation_in(&tx, generation_id)?
            && existing.sha256 != sha256
        {
            return Err(format!(
                "immutable Windows generation {generation_id} ledger SHA-256 mismatch"
            ));
        }
        let mut tracked_ids = Vec::new();
        if let Some(active) = read_active_runtime_generation_in(&tx)? {
            tracked_ids.push(active.generation_id);
        }
        if let Some(prev) = adopt_previous
            && !tracked_ids.iter().any(|id| id == &prev.generation_id)
        {
            tracked_ids.push(prev.generation_id.clone());
        }
        if !tracked_ids.iter().any(|id| id == generation_id) {
            tracked_ids.push(generation_id.to_owned());
        }
        let mut generations = Vec::with_capacity(tracked_ids.len());
        for id in tracked_ids {
            let prior = read_runtime_generation_in(&tx, &id)?;
            generations.push(WindowsLedgerGenerationSnapshot {
                generation_id: id,
                prior,
            });
        }
        let rollbacks = capture_windows_rollback_snapshots(&tx)?;

        if let Some(prev) = adopt_previous {
            if let Some(existing_prev) = read_runtime_generation_in(&tx, &prev.generation_id)? {
                if existing_prev.sha256 != prev.sha256 {
                    return Err(format!(
                        "Windows previous generation {} ledger SHA-256 mismatch",
                        prev.generation_id
                    ));
                }
            } else {
                tx.execute(
                    "INSERT INTO runtime_generations (
                        generation_id, runtime_path, sha256, source, state,
                        installed_at, activated_at, deactivated_at
                     ) VALUES (?1, ?2, ?3, 'windows-adopt', 'previous', ?4, ?4, ?4)",
                    params![prev.generation_id, prev.runtime_path, prev.sha256, now_ms],
                )
                .map_err(|error| format!("cannot adopt previous Windows generation: {error}"))?;
            }
        }
        tx.execute(
            "UPDATE runtime_generations
             SET state = 'previous', deactivated_at = ?1
             WHERE state = 'active' AND generation_id <> ?2",
            params![now_ms, generation_id],
        )
        .map_err(|error| format!("cannot demote active Windows generation: {error}"))?;
        tx.execute(
            "INSERT INTO runtime_generations (
                generation_id, runtime_path, sha256, source, state,
                installed_at, activated_at, deactivated_at
             ) VALUES (?1, ?2, ?3, 'service-install', 'active', ?4, ?4, NULL)
             ON CONFLICT(generation_id) DO UPDATE SET
                runtime_path = excluded.runtime_path,
                sha256 = excluded.sha256,
                source = excluded.source,
                state = 'active',
                installed_at = MIN(runtime_generations.installed_at, excluded.installed_at),
                activated_at = COALESCE(runtime_generations.activated_at, excluded.activated_at),
                deactivated_at = NULL",
            params![generation_id, runtime_path, sha256, now_ms],
        )
        .map_err(|error| format!("cannot activate Windows split-cutover generation: {error}"))?;
        retire_windows_rollbacks_across_split(&tx, now_ms)?;
        tx.commit()
            .map_err(|error| format!("cannot commit Windows split cutover: {error}"))?;
        Ok(WindowsLedgerRevertSnapshot {
            generations,
            rollbacks,
        })
    }

    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub(crate) fn commit_windows_restore_split(
        &mut self,
        target_generation: &str,
        target_path: &str,
        target_sha256: &str,
        now_ms: i64,
    ) -> Result<WindowsLedgerRevertSnapshot, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin Windows restore-split commit: {error}"))?;
        if let Some(existing) = read_runtime_generation_in(&tx, target_generation)?
            && existing.sha256 != target_sha256
        {
            return Err(format!(
                "Windows split restore target {target_generation} failed SHA-256 verification against generation ledger"
            ));
        }
        let mut tracked_ids = Vec::new();
        if let Some(active) = read_active_runtime_generation_in(&tx)? {
            tracked_ids.push(active.generation_id);
        }
        if !tracked_ids.iter().any(|id| id == target_generation) {
            tracked_ids.push(target_generation.to_owned());
        }
        let mut generations = Vec::with_capacity(tracked_ids.len());
        for id in tracked_ids {
            let prior = read_runtime_generation_in(&tx, &id)?;
            generations.push(WindowsLedgerGenerationSnapshot {
                generation_id: id,
                prior,
            });
        }
        let rollbacks = capture_windows_rollback_snapshots(&tx)?;

        tx.execute(
            "UPDATE runtime_generations
             SET state = 'previous', deactivated_at = ?1
             WHERE state = 'active' AND generation_id <> ?2",
            params![now_ms, target_generation],
        )
        .map_err(|error| format!("cannot demote active Windows generation: {error}"))?;
        tx.execute(
            "INSERT INTO runtime_generations (
                generation_id, runtime_path, sha256, source, state,
                installed_at, activated_at, deactivated_at
             ) VALUES (?1, ?2, ?3, 'windows-restore-split', 'active', ?4, ?4, NULL)
             ON CONFLICT(generation_id) DO UPDATE SET
                runtime_path = excluded.runtime_path,
                sha256 = excluded.sha256,
                source = excluded.source,
                state = 'active',
                installed_at = MIN(runtime_generations.installed_at, excluded.installed_at),
                activated_at = COALESCE(runtime_generations.activated_at, excluded.activated_at),
                deactivated_at = NULL",
            params![target_generation, target_path, target_sha256, now_ms],
        )
        .map_err(|error| format!("cannot activate Windows restore-split generation: {error}"))?;
        retire_windows_rollbacks_across_split(&tx, now_ms)?;
        tx.commit()
            .map_err(|error| format!("cannot commit Windows restore-split: {error}"))?;
        Ok(WindowsLedgerRevertSnapshot {
            generations,
            rollbacks,
        })
    }

    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub(crate) fn revert_windows_ledger(
        &mut self,
        snapshot: &WindowsLedgerRevertSnapshot,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot begin Windows ledger revert: {error}"))?;
        for entry in &snapshot.generations {
            if entry.prior.is_none() {
                tx.execute(
                    "DELETE FROM runtime_generations WHERE generation_id = ?1",
                    [entry.generation_id.as_str()],
                )
                .map_err(|error| {
                    format!(
                        "cannot delete reverted Windows generation {}: {error}",
                        entry.generation_id
                    )
                })?;
            } else {
                tx.execute(
                    "UPDATE runtime_generations SET state = 'previous'
                     WHERE generation_id = ?1 AND state = 'active'",
                    [entry.generation_id.as_str()],
                )
                .map_err(|error| {
                    format!(
                        "cannot clear active state before reverting {}: {error}",
                        entry.generation_id
                    )
                })?;
            }
        }
        for entry in &snapshot.generations {
            if let Some(prior) = &entry.prior {
                tx.execute(
                    "INSERT INTO runtime_generations (
                        generation_id, runtime_path, sha256, source, state,
                        installed_at, activated_at, deactivated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(generation_id) DO UPDATE SET
                        runtime_path = excluded.runtime_path,
                        sha256 = excluded.sha256,
                        source = excluded.source,
                        state = excluded.state,
                        installed_at = excluded.installed_at,
                        activated_at = excluded.activated_at,
                        deactivated_at = excluded.deactivated_at",
                    params![
                        prior.generation_id,
                        prior.runtime_path,
                        prior.sha256,
                        prior.source,
                        prior.state,
                        prior.installed_at,
                        prior.activated_at,
                        prior.deactivated_at,
                    ],
                )
                .map_err(|error| {
                    format!(
                        "cannot restore Windows generation {}: {error}",
                        prior.generation_id
                    )
                })?;
            }
        }
        for rb in &snapshot.rollbacks {
            tx.execute(
                "UPDATE service_rollbacks SET state = 'abandoned'
                 WHERE rollback_id = ?1 AND state = 'ready'",
                [rb.rollback_id.as_str()],
            )
            .map_err(|error| {
                format!(
                    "cannot clear ready state before reverting rollback {}: {error}",
                    rb.rollback_id
                )
            })?;
        }
        for rb in &snapshot.rollbacks {
            tx.execute(
                "UPDATE service_rollbacks SET state = ?2, consumed_at = ?3
                 WHERE rollback_id = ?1",
                params![rb.rollback_id, rb.state, rb.consumed_at],
            )
            .map_err(|error| {
                format!(
                    "cannot restore Windows rollback {}: {error}",
                    rb.rollback_id
                )
            })?;
        }
        tx.commit()
            .map_err(|error| format!("cannot commit Windows ledger revert: {error}"))
    }
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn capture_windows_rollback_snapshots(
    tx: &rusqlite::Transaction<'_>,
) -> Result<Vec<WindowsLedgerRollbackSnapshot>, String> {
    let mut stmt = tx
        .prepare(
            "SELECT rollback_id, state, consumed_at
             FROM service_rollbacks
             WHERE source_kind = 'windows-single-host'
               AND state IN ('prepared', 'consuming', 'rollback_failed', 'ready', 'superseded')",
        )
        .map_err(|error| format!("cannot prepare Windows rollback snapshot query: {error}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(WindowsLedgerRollbackSnapshot {
                rollback_id: row.get(0)?,
                state: row.get(1)?,
                consumed_at: row.get(2)?,
            })
        })
        .map_err(|error| format!("cannot query Windows rollback snapshots: {error}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("cannot decode Windows rollback snapshot: {error}"))
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn retire_windows_rollbacks_across_split(
    tx: &rusqlite::Transaction<'_>,
    now_ms: i64,
) -> Result<(), String> {
    tx.execute(
        "UPDATE service_rollbacks
         SET state = 'abandoned',
             consumed_at = COALESCE(consumed_at, ?1)
         WHERE source_kind = 'windows-single-host'
           AND state IN ('prepared', 'consuming', 'rollback_failed')",
        [now_ms],
    )
    .map_err(|error| format!("cannot retire incomplete Windows rollbacks across split: {error}"))?;
    tx.execute(
        "UPDATE service_rollbacks
         SET state = 'invalidated_by_split',
             consumed_at = COALESCE(consumed_at, ?1)
         WHERE source_kind = 'windows-single-host'
           AND state IN ('ready', 'superseded')",
        [now_ms],
    )
    .map_err(|error| format!("cannot invalidate Windows rollbacks across split: {error}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    include!("state_store/bridge_open_tests.rs");
    use super::schema::{
        FirstOpenEvent, MIGRATION_V1, MIGRATION_V2, MIGRATIONS, migrate_to, open_connection,
        watch_first_open_events,
    };
    use super::*;
    use std::env;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_db_path() -> PathBuf {
        env::temp_dir().join(format!(
            "herdr-mcp-state-store-{}-{}.sqlite",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn temp_dir() -> PathBuf {
        env::temp_dir().join(format!(
            "herdr-mcp-state-store-dir-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn browser_dispatch_fixture(
        store: &mut StateStore,
        generation: i64,
        native_identity_prefix: &str,
    ) -> (String, String, String) {
        let endpoint = store
            .register_browser_endpoint(BrowserEndpointRegistrationInput {
                device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                profile_seed: "profile-seed-0123456789abcdef",
                browser_family: "chrome",
                extension_version: "0.1.90",
                observed_at: 1,
            })
            .unwrap();
        store
            .observe_browser_provider(BrowserProviderObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider: "chatgpt",
                adapter_protocol_version: 1,
                observation_generation: generation,
                capabilities_json: r#"{"operations":["composer.submit","generation.status","generation.stop"]}"#,
                observed_at: 2,
            })
            .unwrap();
        let account = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider: "chatgpt",
                kind: "account",
                parent_ref: None,
                native_identity: &format!("{native_identity_prefix}-account"),
                display_label: None,
                observation_generation: generation,
                observed_at: 3,
            })
            .unwrap();
        let session_a = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider: "chatgpt",
                kind: "session",
                parent_ref: Some(&account.resource_ref),
                native_identity: &format!("{native_identity_prefix}-session-a"),
                display_label: None,
                observation_generation: generation,
                observed_at: 4,
            })
            .unwrap();
        let session_b = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider: "chatgpt",
                kind: "session",
                parent_ref: Some(&account.resource_ref),
                native_identity: &format!("{native_identity_prefix}-session-b"),
                display_label: None,
                observation_generation: generation,
                observed_at: 5,
            })
            .unwrap();
        (
            endpoint.endpoint_ref,
            session_a.resource_ref,
            session_b.resource_ref,
        )
    }

    #[test]
    fn new_db_creates_and_migrates_to_latest() {
        assert_eq!(SCHEMA_VERSION as usize, MIGRATIONS.len());
        let path = temp_db_path();
        let store = StateStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        let tables = store.table_names().unwrap();
        for table in [
            "meta",
            "operations",
            "exec_sessions",
            "runtime_generations",
            "service_events",
            "service_rollbacks",
            "browser_dispatches",
            "browser_source_turns",
            "browser_session_archive_intents",
        ] {
            assert!(tables.contains(&table.to_owned()), "missing table {table}");
        }
        assert!(!tables.contains(&"browser_delivery_events".to_owned()));
        let indexes = store.index_names().unwrap();
        for index in [
            "idx_operations_idempotency",
            "idx_operations_kind_idempotency",
            "idx_operations_expires",
            "idx_exec_sessions_expires",
            "idx_runtime_generation_active",
            "idx_service_events_at",
            "idx_service_rollbacks_ready",
            "idx_service_rollbacks_created",
            "idx_browser_dispatches_idempotency",
            "idx_browser_source_turns_hash",
            "idx_browser_session_archive_intents_idempotency",
            "idx_browser_session_archive_intents_turn",
            "idx_browser_session_archive_intents_pending",
        ] {
            assert!(indexes.contains(&index.to_owned()), "missing index {index}");
        }
        let sensitive_exec_columns = store
            .scalar_i64(
                "SELECT COUNT(*) FROM pragma_table_info('exec_sessions') \
                 WHERE name IN ('command', 'cwd')",
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            sensitive_exec_columns, 0,
            "durable exec schema must not store command/cwd"
        );
        let source_turn_columns = store
            .scalar_i64(
                "SELECT COUNT(*) FROM pragma_table_info('browser_source_turns') \
                 WHERE name IN ('user_text', 'text', 'message')",
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            source_turn_columns, 0,
            "durable source turns must store only the user-text digest"
        );
        let archive_plaintext_columns = store
            .scalar_i64(
                "SELECT COUNT(*) FROM pragma_table_info('browser_session_archive_intents') \
                 WHERE name IN ('current_user_message', 'user_text', 'message', 'text')",
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            archive_plaintext_columns, 0,
            "durable archive intents must never persist source-message plaintext"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn operation_reservation_is_scoped_atomic_and_replayable() {
        let mut store = StateStore::open(":memory:").unwrap();
        assert_eq!(
            store
                .reserve_operation("herdr_prompt", "key-hash", "req-a", "op-a", 10, Some(1_000))
                .unwrap(),
            OperationReservation::Reserved
        );
        let OperationReservation::Existing(existing) = store
            .reserve_operation("herdr_prompt", "key-hash", "req-a", "op-a", 11, Some(1_000))
            .unwrap()
        else {
            panic!("expected existing reservation");
        };
        assert_eq!(existing.op_id, "op-a");
        assert_eq!(existing.request_hash, "req-a");
        assert_eq!(existing.state.as_deref(), Some("pending"));

        assert_eq!(
            store
                .reserve_operation(
                    "other_mutation",
                    "key-hash",
                    "req-b",
                    "op-b",
                    12,
                    Some(1_000)
                )
                .unwrap(),
            OperationReservation::Reserved,
            "the same digest may be reused by a different operation kind"
        );

        store
            .complete_operation(
                "herdr_prompt",
                "key-hash",
                "req-a",
                r#"{"ok":true}"#,
                20,
                Some(2_000),
            )
            .unwrap();
        let OperationReservation::Existing(completed) = store
            .reserve_operation("herdr_prompt", "key-hash", "req-a", "op-a", 21, Some(2_000))
            .unwrap()
        else {
            panic!("expected completed operation");
        };
        assert_eq!(completed.state.as_deref(), Some("complete"));
        assert_eq!(completed.phase.as_deref(), Some("settled"));
        assert_eq!(completed.result_json.as_deref(), Some(r#"{"ok":true}"#));

        // A NULL expiry is an ownership claim that time alone can never prune:
        // a far-future reservation attempt for the same key still finds the
        // pending row instead of deleting it and reserving a fresh one. Run
        // last because the far-future prune legitimately clears bounded rows.
        assert_eq!(
            store
                .reserve_operation("herdr_exec", "unbounded-key", "req-c", "op-c", 30, None)
                .unwrap(),
            OperationReservation::Reserved
        );
        let OperationReservation::Existing(owned) = store
            .reserve_operation(
                "herdr_exec",
                "unbounded-key",
                "req-c",
                "op-c",
                i64::MAX / 2,
                None,
            )
            .unwrap()
        else {
            panic!("a NULL-expiry row must survive a far-future prune attempt");
        };
        assert_eq!(owned.state.as_deref(), Some("pending"));
    }

    #[test]
    fn operation_replay_survives_database_reopen() {
        let path = temp_db_path();
        {
            let mut store = StateStore::open(&path).unwrap();
            assert_eq!(
                store
                    .reserve_operation(
                        "herdr_prompt",
                        "persisted-key",
                        "persisted-request",
                        "persisted-op",
                        100,
                        Some(10_000),
                    )
                    .unwrap(),
                OperationReservation::Reserved
            );
            store
                .complete_operation(
                    "herdr_prompt",
                    "persisted-key",
                    "persisted-request",
                    r#"{"ok":true,"value":7}"#,
                    110,
                    Some(10_000),
                )
                .unwrap();
        }
        {
            let mut reopened = StateStore::open(&path).unwrap();
            let OperationReservation::Existing(record) = reopened
                .reserve_operation(
                    "herdr_prompt",
                    "persisted-key",
                    "persisted-request",
                    "persisted-op",
                    120,
                    Some(10_000),
                )
                .unwrap()
            else {
                panic!("expected persisted replay row");
            };
            assert_eq!(record.state.as_deref(), Some("complete"));
            assert_eq!(
                record.result_json.as_deref(),
                Some(r#"{"ok":true,"value":7}"#)
            );
        }
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn runtime_generation_activation_is_single_active_and_service_evidence_is_bounded() {
        let mut store = StateStore::open(":memory:").unwrap();
        store
            .stage_runtime_generation("rust-a", "/runtime/a", "sha-a", "install", 10)
            .unwrap();
        store
            .stage_runtime_generation("rust-b", "/runtime/b", "sha-b", "update", 20)
            .unwrap();
        store.activate_runtime_generation("rust-a", 30).unwrap();
        assert_eq!(
            store.active_runtime_generation().unwrap().unwrap(),
            RuntimeGenerationRecord {
                generation_id: "rust-a".to_owned(),
                runtime_path: "/runtime/a".to_owned(),
                sha256: "sha-a".to_owned(),
                source: "install".to_owned(),
                state: "active".to_owned(),
                installed_at: 10,
                activated_at: Some(30),
                deactivated_at: None,
            }
        );
        store.activate_runtime_generation("rust-b", 40).unwrap();
        let active = store.active_runtime_generation().unwrap().unwrap();
        assert_eq!(active.generation_id, "rust-b");
        assert_eq!(
            store
                .scalar_text("SELECT state FROM runtime_generations WHERE generation_id = 'rust-a'")
                .unwrap()
                .as_deref(),
            Some("previous")
        );
        assert_eq!(
            store
                .scalar_i64(
                    "SELECT deactivated_at FROM runtime_generations WHERE generation_id = 'rust-a'"
                )
                .unwrap(),
            Some(40)
        );
        let long_detail = "x".repeat(900);
        store
            .record_service_event("restart", "ok", Some("rust-b"), 50, Some(&long_detail))
            .unwrap();
        assert_eq!(
            store
                .scalar_i64(
                    "SELECT length(detail) FROM service_events ORDER BY event_id DESC LIMIT 1"
                )
                .unwrap(),
            Some(512)
        );
    }

    #[test]
    fn generation_transition_is_committed_with_activation_and_round_trips_all_fields() {
        let mut store = StateStore::open(":memory:").unwrap();
        store
            .stage_runtime_generation("rust-old", "/runtime/old", "sha-old", "install", 10)
            .unwrap();
        store
            .stage_runtime_generation("rust-new", "/runtime/new", "sha-new", "dev-sync", 20)
            .unwrap();
        store.activate_runtime_generation("rust-old", 30).unwrap();
        let transition = GenerationTransitionRecord {
            timestamp_ms: 40,
            previous_generation: Some("rust-old".to_owned()),
            new_generation: Some("rust-new".to_owned()),
            previous_source_commit: Some("old-commit".to_owned()),
            new_source_commit: Some("new-commit".to_owned()),
            trigger: "dev_sync".to_owned(),
        };
        store
            .activate_runtime_generation_with_transition("rust-new", None, 40, &transition)
            .unwrap();
        assert_eq!(
            store
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            "rust-new"
        );
        assert_eq!(
            store.latest_generation_transition().unwrap(),
            Some(transition)
        );
        assert_eq!(
            store
                .scalar_i64(
                    "SELECT COUNT(*) FROM service_events WHERE action = 'generation_transition'"
                )
                .unwrap(),
            Some(1)
        );
    }

    #[test]
    fn service_rollback_claim_is_single_use_and_completion_reactivates_previous_generation() {
        let mut store = StateStore::open(":memory:").unwrap();
        store
            .stage_runtime_generation("rust-a", "/runtime/a", "sha-a", "install", 10)
            .unwrap();
        store
            .stage_runtime_generation("rust-b", "/runtime/b", "sha-b", "update", 20)
            .unwrap();
        store.activate_runtime_generation("rust-a", 30).unwrap();
        store
            .prepare_service_rollback(&ServiceRollbackRecord {
                rollback_id: "rb-1".to_owned(),
                source_kind: "rust".to_owned(),
                activated_generation_id: "rust-b".to_owned(),
                server_plist_backup: Some("/backups/server.plist".to_owned()),
                watchdog_plist_backup: None,
                previous_current_target: Some("generations/rust-a".to_owned()),
                server_was_loaded: true,
                watchdog_was_loaded: false,
                created_at: 35,
                state: "prepared".to_owned(),
            })
            .unwrap();
        store
            .activate_runtime_generation_with_rollback("rust-b", Some("rb-1"), 40)
            .unwrap();
        assert_eq!(
            store
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            "rust-b"
        );

        let claimed = store
            .begin_latest_service_rollback()
            .unwrap()
            .expect("ready rollback");
        assert_eq!(claimed.rollback_id, "rb-1");
        assert_eq!(claimed.state, "consuming");
        assert!(store.begin_latest_service_rollback().unwrap().is_none());

        store
            .complete_service_rollback("rb-1", "rust-b", Some("rust-a"), 50)
            .unwrap();
        assert_eq!(
            store
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            "rust-a"
        );
        assert_eq!(
            store
                .scalar_text("SELECT state FROM runtime_generations WHERE generation_id = 'rust-b'")
                .unwrap()
                .as_deref(),
            Some("rolled_back")
        );
        assert_eq!(
            store
                .scalar_text("SELECT state FROM service_rollbacks WHERE rollback_id = 'rb-1'")
                .unwrap()
                .as_deref(),
            Some("consumed")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn complete_service_rollback_clears_app_tx_commit_ownership_in_same_transaction() {
        let mut store = StateStore::open(":memory:").unwrap();
        store
            .stage_runtime_generation("rust-a", "/runtime/a", "sha-a", "install", 10)
            .unwrap();
        store.activate_runtime_generation("rust-a", 20).unwrap();

        let rollback = ServiceRollbackRecord {
            rollback_id: "rb-app-tx-1".to_owned(),
            source_kind: "single_host_app_v1".to_owned(),
            activated_generation_id: "rust-b".to_owned(),
            server_plist_backup: Some("/backups/server.plist".to_owned()),
            watchdog_plist_backup: None,
            previous_current_target: Some("generations/rust-a".to_owned()),
            server_was_loaded: true,
            watchdog_was_loaded: false,
            created_at: 30,
            state: "prepared".to_owned(),
        };
        let transition = GenerationTransitionRecord {
            timestamp_ms: 35,
            previous_generation: Some("rust-a".to_owned()),
            new_generation: Some("rust-b".to_owned()),
            previous_source_commit: None,
            new_source_commit: None,
            trigger: crate::qualification::generation_trigger("service_install"),
        };
        store
            .commit_app_bundle_generation(
                "rust-b",
                "/runtime/b",
                "sha-b",
                "host-app-update",
                &rollback,
                35,
                &transition,
                "aptx-test-ownership-clear",
            )
            .unwrap();
        assert!(
            read_app_tx_commit_ownership_in(&store.conn)
                .unwrap()
                .is_some()
        );

        let claimed = store
            .begin_latest_service_rollback()
            .unwrap()
            .expect("ready rollback");
        assert_eq!(claimed.rollback_id, "rb-app-tx-1");
        store
            .complete_service_rollback("rb-app-tx-1", "rust-b", Some("rust-a"), 45)
            .unwrap();

        assert_eq!(
            store
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            "rust-a"
        );
        assert_eq!(read_app_tx_commit_ownership_in(&store.conn).unwrap(), None);
    }

    #[test]
    fn layered_rust_rollback_reactivates_the_previous_generation_fallback() {
        let mut store = StateStore::open(":memory:").unwrap();
        store
            .stage_runtime_generation("rust-a", "/runtime/a", "sha-a", "node-adoption", 10)
            .unwrap();
        store
            .prepare_service_rollback(&ServiceRollbackRecord {
                rollback_id: "rb-node-a".to_owned(),
                source_kind: "node".to_owned(),
                activated_generation_id: "rust-a".to_owned(),
                server_plist_backup: Some("/backups/node.plist".to_owned()),
                watchdog_plist_backup: Some("/backups/watchdog.plist".to_owned()),
                previous_current_target: None,
                server_was_loaded: true,
                watchdog_was_loaded: true,
                created_at: 20,
                state: "prepared".to_owned(),
            })
            .unwrap();
        store
            .activate_runtime_generation_with_rollback("rust-a", Some("rb-node-a"), 30)
            .unwrap();

        store
            .stage_runtime_generation("rust-b", "/runtime/b", "sha-b", "service-install", 40)
            .unwrap();
        store
            .prepare_service_rollback(&ServiceRollbackRecord {
                rollback_id: "rb-rust-b".to_owned(),
                source_kind: "rust".to_owned(),
                activated_generation_id: "rust-b".to_owned(),
                server_plist_backup: Some("/backups/rust-a.plist".to_owned()),
                watchdog_plist_backup: None,
                previous_current_target: Some("generations/rust-a".to_owned()),
                server_was_loaded: true,
                watchdog_was_loaded: false,
                created_at: 50,
                state: "prepared".to_owned(),
            })
            .unwrap();
        store
            .activate_runtime_generation_with_rollback("rust-b", Some("rb-rust-b"), 60)
            .unwrap();
        assert_eq!(
            store
                .scalar_text("SELECT state FROM service_rollbacks WHERE rollback_id = 'rb-node-a'")
                .unwrap()
                .as_deref(),
            Some("superseded")
        );

        let rust_rollback = store.begin_latest_service_rollback().unwrap().unwrap();
        assert_eq!(rust_rollback.rollback_id, "rb-rust-b");
        store
            .complete_service_rollback("rb-rust-b", "rust-b", Some("rust-a"), 70)
            .unwrap();

        assert_eq!(
            store
                .scalar_text("SELECT state FROM service_rollbacks WHERE rollback_id = 'rb-node-a'")
                .unwrap()
                .as_deref(),
            Some("ready")
        );
        let node_rollback = store.begin_latest_service_rollback().unwrap().unwrap();
        assert_eq!(node_rollback.rollback_id, "rb-node-a");
        assert_eq!(node_rollback.source_kind, "node");
        assert_eq!(node_rollback.activated_generation_id, "rust-a");
    }

    #[test]
    fn failed_post_commit_rollback_can_release_claim_without_consuming_it() {
        let mut store = StateStore::open(":memory:").unwrap();
        store
            .stage_runtime_generation("rust-current", "/runtime/current", "sha", "install", 1)
            .unwrap();
        store
            .prepare_service_rollback(&ServiceRollbackRecord {
                rollback_id: "rb-retry".to_owned(),
                source_kind: "node".to_owned(),
                activated_generation_id: "rust-current".to_owned(),
                server_plist_backup: Some("/backups/node.plist".to_owned()),
                watchdog_plist_backup: Some("/backups/watchdog.plist".to_owned()),
                previous_current_target: None,
                server_was_loaded: true,
                watchdog_was_loaded: true,
                created_at: 2,
                state: "prepared".to_owned(),
            })
            .unwrap();
        store
            .activate_runtime_generation_with_rollback("rust-current", Some("rb-retry"), 3)
            .unwrap();
        let first = store.begin_latest_service_rollback().unwrap().unwrap();
        assert_eq!(first.state, "consuming");
        store
            .finish_service_rollback("rb-retry", "ready", 4)
            .unwrap();
        assert_eq!(
            store
                .scalar_i64(
                    "SELECT COUNT(*) FROM service_rollbacks
                     WHERE rollback_id = 'rb-retry' AND consumed_at IS NULL"
                )
                .unwrap(),
            Some(1)
        );
        let second = store.begin_latest_service_rollback().unwrap().unwrap();
        assert_eq!(second.rollback_id, "rb-retry");
    }

    #[test]
    fn rollback_can_be_peeked_before_exact_post_guardian_claim() {
        let mut store = StateStore::open(":memory:").unwrap();
        let record = |rollback_id: &str, created_at| ServiceRollbackRecord {
            rollback_id: rollback_id.to_owned(),
            source_kind: "rust".to_owned(),
            activated_generation_id: "rust-current".to_owned(),
            server_plist_backup: Some(format!("/backups/{rollback_id}.plist")),
            watchdog_plist_backup: None,
            previous_current_target: Some("generations/rust-known-good".to_owned()),
            server_was_loaded: true,
            watchdog_was_loaded: false,
            created_at,
            state: "prepared".to_owned(),
        };

        for (id, at) in [("rb-old", 1), ("rb-new", 2)] {
            store.prepare_service_rollback(&record(id, at)).unwrap();
            store.mark_service_rollback_ready(id).unwrap();
        }

        let peeked = store.latest_ready_service_rollback().unwrap().unwrap();
        assert_eq!(peeked.rollback_id, "rb-new");
        assert_eq!(peeked.state, "ready");
        assert_eq!(
            store
                .service_rollback_by_id("rb-new")
                .unwrap()
                .unwrap()
                .state,
            "ready",
            "read-only preflight must not consume the rollback before guardian arming"
        );

        let claimed = store.claim_service_rollback("rb-new").unwrap();
        assert_eq!(claimed.rollback_id, "rb-new");
        assert_eq!(claimed.state, "consuming");
        assert!(store.claim_service_rollback("rb-new").is_err());
        assert!(
            store.latest_ready_service_rollback().unwrap().is_none(),
            "claiming the sole current rollback must not resurrect an older superseded rollback"
        );
    }

    #[test]
    fn guardian_recovery_transitions_are_mode_scoped_and_idempotent() {
        let mut store = StateStore::open(":memory:").unwrap();
        let record =
            |rollback_id: &str, activated_generation_id: &str, created_at| ServiceRollbackRecord {
                rollback_id: rollback_id.to_owned(),
                source_kind: "rust".to_owned(),
                activated_generation_id: activated_generation_id.to_owned(),
                server_plist_backup: Some(format!("/backups/{rollback_id}.plist")),
                watchdog_plist_backup: None,
                previous_current_target: Some("generations/rust-known-good".to_owned()),
                server_was_loaded: true,
                watchdog_was_loaded: false,
                created_at,
                state: "prepared".to_owned(),
            };

        store
            .prepare_service_rollback(&record("rb-install", "rust-candidate", 1))
            .unwrap();
        assert_eq!(
            store
                .service_rollback_by_id("rb-install")
                .unwrap()
                .unwrap()
                .state,
            "prepared"
        );
        store
            .recover_service_rollback_after_guardian("rb-install", "install", 2)
            .unwrap();
        store
            .recover_service_rollback_after_guardian("rb-install", "install", 3)
            .unwrap();
        assert_eq!(
            store
                .service_rollback_by_id("rb-install")
                .unwrap()
                .unwrap()
                .state,
            "auto_rolled_back"
        );

        store
            .prepare_service_rollback(&record("rb-rollback", "rust-current", 4))
            .unwrap();
        store.mark_service_rollback_ready("rb-rollback").unwrap();
        let claimed = store.begin_latest_service_rollback().unwrap().unwrap();
        assert_eq!(claimed.rollback_id, "rb-rollback");
        store
            .recover_service_rollback_after_guardian("rb-rollback", "rollback", 5)
            .unwrap();
        assert_eq!(
            store
                .service_rollback_by_id("rb-rollback")
                .unwrap()
                .unwrap()
                .state,
            "ready"
        );
        store
            .recover_service_rollback_after_guardian("rb-rollback", "rollback", 6)
            .unwrap();

        store
            .prepare_service_rollback(&record("rb-committed", "rust-new", 7))
            .unwrap();
        store.mark_service_rollback_ready("rb-committed").unwrap();
        assert!(
            store
                .recover_service_rollback_after_guardian("rb-committed", "install", 8)
                .is_err(),
            "guardian must not roll back a release whose rollback row is already ready"
        );
    }

    #[test]
    fn node_service_rollback_consumes_record_and_leaves_no_active_rust_generation() {
        let mut store = StateStore::open(":memory:").unwrap();
        store
            .stage_runtime_generation(
                "rust-node-cutover",
                "/runtime/new",
                "sha",
                "node-adoption",
                1,
            )
            .unwrap();
        store
            .prepare_service_rollback(&ServiceRollbackRecord {
                rollback_id: "rb-node".to_owned(),
                source_kind: "node".to_owned(),
                activated_generation_id: "rust-node-cutover".to_owned(),
                server_plist_backup: Some("/backups/node.plist".to_owned()),
                watchdog_plist_backup: Some("/backups/watchdog.plist".to_owned()),
                previous_current_target: None,
                server_was_loaded: true,
                watchdog_was_loaded: true,
                created_at: 2,
                state: "prepared".to_owned(),
            })
            .unwrap();
        store
            .activate_runtime_generation_with_rollback("rust-node-cutover", Some("rb-node"), 3)
            .unwrap();
        let claimed = store.begin_latest_service_rollback().unwrap().unwrap();
        assert_eq!(claimed.source_kind, "node");
        store
            .complete_service_rollback("rb-node", "rust-node-cutover", None, 4)
            .unwrap();
        assert!(store.active_runtime_generation().unwrap().is_none());
        assert_eq!(
            store
                .scalar_text(
                    "SELECT state FROM runtime_generations WHERE generation_id = 'rust-node-cutover'"
                )
                .unwrap()
                .as_deref(),
            Some("rolled_back")
        );
        assert_eq!(
            store
                .scalar_text("SELECT state FROM service_rollbacks WHERE rollback_id = 'rb-node'")
                .unwrap()
                .as_deref(),
            Some("consumed")
        );
    }

    #[test]
    fn schema_v2_upgrades_to_generation_tables_without_losing_existing_rows() {
        let path = temp_db_path();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
                .unwrap();
            conn.execute_batch(MIGRATION_V1).unwrap();
            conn.execute_batch(MIGRATION_V2).unwrap();
            conn.execute(
                "INSERT INTO meta (key, value) VALUES (?1, '2')",
                [META_SCHEMA_VERSION],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO operations (op_id, kind, created_at, updated_at)
                 VALUES ('pre-v3-op', 'test', 1, 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO exec_sessions (session_id, pid, started_at, state)
                 VALUES ('pre-v3-exec', 123, 1, 'closed')",
                [],
            )
            .unwrap();
        }

        let store = StateStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(
            store
                .scalar_i64("SELECT COUNT(*) FROM operations WHERE op_id = 'pre-v3-op'")
                .unwrap(),
            Some(1)
        );
        assert_eq!(
            store
                .scalar_i64("SELECT COUNT(*) FROM exec_sessions WHERE session_id = 'pre-v3-exec'")
                .unwrap(),
            Some(1)
        );
        let tables = store.table_names().unwrap();
        assert!(tables.contains(&"runtime_generations".to_owned()));
        assert!(tables.contains(&"service_events".to_owned()));
        drop(store);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn reopen_is_idempotent() {
        let path = temp_db_path();
        let first = StateStore::open(&path).unwrap();
        assert_eq!(first.schema_version().unwrap(), SCHEMA_VERSION);
        drop(first);
        // Reopen must succeed and keep the same version (no re-migration error).
        let second = StateStore::open(&path).unwrap();
        assert_eq!(second.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(second.journal_mode().unwrap(), "wal");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn commit_cross_layout_bare_restore_writes_restore_bare_ownership_and_honors_explicit_reactivate_id()
     {
        let path = temp_db_path();
        let mut store = StateStore::open(&path).unwrap();
        store
            .stage_runtime_generation("rust-prod00000000001", "/p/prod", "sha-prod", "prod", 1)
            .unwrap();
        store
            .activate_runtime_generation("rust-prod00000000001", 2)
            .unwrap();

        store
            .stage_runtime_generation("rust-baredev00000001", "/p/bare", "sha-bare", "dev", 3)
            .unwrap();
        store
            .prepare_service_rollback(&ServiceRollbackRecord {
                rollback_id: "rb-bare-0".to_owned(),
                source_kind: "rust".to_owned(),
                activated_generation_id: "rust-baredev00000001".to_owned(),
                server_plist_backup: Some("bare-prod.plist".to_owned()),
                watchdog_plist_backup: None,
                previous_current_target: Some("generations/rust-prod00000000001".to_owned()),
                server_was_loaded: true,
                watchdog_was_loaded: false,
                created_at: 3,
                state: "prepared".to_owned(),
            })
            .unwrap();
        store
            .activate_runtime_generation_with_rollback("rust-baredev00000001", Some("rb-bare-0"), 4)
            .unwrap();

        let t1 = GenerationTransitionRecord {
            timestamp_ms: 5,
            previous_generation: Some("rust-baredev00000001".to_owned()),
            new_generation: Some("rust-app000000000001".to_owned()),
            previous_source_commit: None,
            new_source_commit: None,
            trigger: "host_migrate".to_owned(),
        };
        store
            .commit_app_bundle_generation(
                "rust-app000000000001",
                "/p/app1",
                "sha-app1",
                "host-app-update",
                &ServiceRollbackRecord {
                    rollback_id: "rb-app-1".to_owned(),
                    source_kind: "rust".to_owned(),
                    activated_generation_id: "rust-app000000000001".to_owned(),
                    server_plist_backup: Some("bare-dev.plist".to_owned()),
                    watchdog_plist_backup: None,
                    previous_current_target: Some("generations/rust-baredev00000001".to_owned()),
                    server_was_loaded: true,
                    watchdog_was_loaded: false,
                    created_at: 5,
                    state: "prepared".to_owned(),
                },
                5,
                &t1,
                "aptx-1",
            )
            .unwrap();

        let t2 = GenerationTransitionRecord {
            timestamp_ms: 6,
            previous_generation: Some("rust-app000000000001".to_owned()),
            new_generation: Some("rust-app000000000002".to_owned()),
            previous_source_commit: None,
            new_source_commit: None,
            trigger: "dev_sync".to_owned(),
        };
        store
            .commit_app_bundle_generation(
                "rust-app000000000002",
                "/p/app2",
                "sha-app2",
                "host-app-update",
                &ServiceRollbackRecord {
                    rollback_id: "rb-app-2".to_owned(),
                    source_kind: "rust".to_owned(),
                    activated_generation_id: "rust-app000000000002".to_owned(),
                    server_plist_backup: Some("app-1.plist".to_owned()),
                    watchdog_plist_backup: None,
                    previous_current_target: Some("generations/rust-app000000000001".to_owned()),
                    server_was_loaded: true,
                    watchdog_was_loaded: false,
                    created_at: 6,
                    state: "prepared".to_owned(),
                },
                6,
                &t2,
                "aptx-2",
            )
            .unwrap();

        let t_restore = GenerationTransitionRecord {
            timestamp_ms: 7,
            previous_generation: Some("rust-app000000000002".to_owned()),
            new_generation: Some("rust-baredev00000001".to_owned()),
            previous_source_commit: None,
            new_source_commit: None,
            trigger: "host_restore_bare".to_owned(),
        };
        let reactivated = store
            .commit_cross_layout_bare_restore(
                "rb-app-1",
                "rust-app000000000002",
                "rust-baredev00000001",
                "sha-bare",
                Some("rb-bare-0"),
                7,
                &t_restore,
                "aptx-restore",
            )
            .unwrap();
        assert!(reactivated);
        assert_eq!(
            store
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            "rust-baredev00000001"
        );
        assert_eq!(
            store
                .scalar_text("SELECT state FROM runtime_generations WHERE generation_id = 'rust-app000000000002'")
                .unwrap()
                .as_deref(),
            Some("rolled_back")
        );
        assert_eq!(
            store
                .scalar_text("SELECT state FROM service_rollbacks WHERE rollback_id = 'rb-app-1'")
                .unwrap()
                .as_deref(),
            Some("consumed")
        );
        assert_eq!(
            store
                .scalar_text("SELECT state FROM service_rollbacks WHERE rollback_id = 'rb-app-2'")
                .unwrap()
                .as_deref(),
            Some("superseded")
        );
        assert_eq!(
            store
                .latest_ready_service_rollback()
                .unwrap()
                .unwrap()
                .rollback_id,
            "rb-bare-0"
        );
        let ownership = read_app_tx_commit_ownership_in(&store.conn)
            .unwrap()
            .unwrap();
        assert_eq!(ownership.transaction_id, "aptx-restore");
        assert_eq!(ownership.kind, "restore_bare");
        assert_eq!(ownership.generation_id, "rust-baredev00000001");
        assert_eq!(ownership.rollback_id.as_deref(), Some("rb-app-1"));

        drop(store);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn commit_cross_layout_bare_restore_with_none_reactivate_id_leaves_no_ready_rollback() {
        let path = temp_db_path();
        let mut store = StateStore::open(&path).unwrap();
        store
            .stage_runtime_generation("rust-split0000000001", "/p/split", "sha-split", "prod", 1)
            .unwrap();
        store
            .stage_runtime_generation("rust-baredev00000001", "/p/bare", "sha-bare", "migrate", 2)
            .unwrap();
        store
            .prepare_service_rollback(&ServiceRollbackRecord {
                rollback_id: "rb-split-0".to_owned(),
                source_kind: "rust".to_owned(),
                activated_generation_id: "rust-baredev00000001".to_owned(),
                server_plist_backup: Some("split.plist".to_owned()),
                watchdog_plist_backup: None,
                previous_current_target: Some("generations/rust-split0000000001".to_owned()),
                server_was_loaded: true,
                watchdog_was_loaded: false,
                created_at: 2,
                state: "prepared".to_owned(),
            })
            .unwrap();
        store
            .activate_runtime_generation_with_rollback(
                "rust-baredev00000001",
                Some("rb-split-0"),
                3,
            )
            .unwrap();

        let t1 = GenerationTransitionRecord {
            timestamp_ms: 4,
            previous_generation: Some("rust-baredev00000001".to_owned()),
            new_generation: Some("rust-app000000000001".to_owned()),
            previous_source_commit: None,
            new_source_commit: None,
            trigger: "host_migrate".to_owned(),
        };
        store
            .commit_app_bundle_generation(
                "rust-app000000000001",
                "/p/app1",
                "sha-app1",
                "host-app-update",
                &ServiceRollbackRecord {
                    rollback_id: "rb-app-1".to_owned(),
                    source_kind: "rust".to_owned(),
                    activated_generation_id: "rust-app000000000001".to_owned(),
                    server_plist_backup: Some("bare.plist".to_owned()),
                    watchdog_plist_backup: None,
                    previous_current_target: Some("generations/rust-baredev00000001".to_owned()),
                    server_was_loaded: true,
                    watchdog_was_loaded: false,
                    created_at: 4,
                    state: "prepared".to_owned(),
                },
                4,
                &t1,
                "aptx-1",
            )
            .unwrap();

        let t_restore = GenerationTransitionRecord {
            timestamp_ms: 5,
            previous_generation: Some("rust-app000000000001".to_owned()),
            new_generation: Some("rust-baredev00000001".to_owned()),
            previous_source_commit: None,
            new_source_commit: None,
            trigger: "host_restore_bare".to_owned(),
        };
        let reactivated = store
            .commit_cross_layout_bare_restore(
                "rb-app-1",
                "rust-app000000000001",
                "rust-baredev00000001",
                "sha-bare",
                None,
                5,
                &t_restore,
                "aptx-restore-none",
            )
            .unwrap();
        assert!(!reactivated);
        assert!(store.latest_ready_service_rollback().unwrap().is_none());
        drop(store);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn foreign_keys_are_enforced() {
        let store = StateStore::open(":memory:").unwrap();
        assert_eq!(store.foreign_keys().unwrap(), 1);
        store
            .execute_batch(
                "CREATE TABLE op_tag (
                    tag_id INTEGER PRIMARY KEY,
                    op_id TEXT NOT NULL REFERENCES operations(op_id)
                );",
            )
            .unwrap();
        // A row referencing a missing op must be rejected.
        let result = store.execute("INSERT INTO op_tag (tag_id, op_id) VALUES (1, 'missing-op');");
        assert!(result.is_err(), "FK violation should be rejected");
        // A row referencing an existing op must succeed.
        store
            .execute(
                "INSERT INTO operations (op_id, kind, created_at, updated_at)
                 VALUES ('op-1', 'test', 1, 1);",
            )
            .unwrap();
        store
            .execute("INSERT INTO op_tag (tag_id, op_id) VALUES (1, 'op-1');")
            .unwrap();
    }

    #[test]
    fn wal_and_busy_timeout_are_initialized_on_disk() {
        let path = temp_db_path();
        let store = StateStore::open(&path).unwrap();
        assert_eq!(store.journal_mode().unwrap(), "wal");
        assert_eq!(store.busy_timeout().unwrap(), BUSY_TIMEOUT_MS);
        assert_eq!(store.foreign_keys().unwrap(), 1);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn read_runtime_generation_and_ready_rollback_readonly_do_not_create_missing_db_and_reject_symlinks()
     {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        assert!(
            read_runtime_generation_readonly(&dir, "rust-a")
                .unwrap()
                .is_none()
        );
        assert!(
            read_active_runtime_generation_readonly(&dir)
                .unwrap()
                .is_none()
        );
        assert!(
            read_latest_ready_service_rollback_readonly(&dir)
                .unwrap()
                .is_none()
        );
        assert!(
            read_incomplete_windows_service_rollback_readonly(&dir)
                .unwrap()
                .is_none()
        );
        assert!(
            !dir.join("state.db").exists(),
            "read-only query must not create missing state.db"
        );

        #[cfg(unix)]
        {
            let link_dir = temp_dir();
            std::os::unix::fs::symlink(&dir, &link_dir).unwrap();
            assert!(read_runtime_generation_readonly(&link_dir, "rust-a").is_err());
            let _ = std::fs::remove_file(&link_dir);
        }

        let mut store = StateStore::open_in_dir(&dir, "state").unwrap();
        store
            .stage_runtime_generation("rust-a", "/runtime/a", "sha-a", "install", 10)
            .unwrap();
        store.activate_runtime_generation("rust-a", 15).unwrap();
        store
            .prepare_service_rollback(&ServiceRollbackRecord {
                rollback_id: "rb-win-1".to_owned(),
                source_kind: "windows-single-host".to_owned(),
                activated_generation_id: "rust-a".to_owned(),
                server_plist_backup: Some("{}".to_owned()),
                watchdog_plist_backup: None,
                previous_current_target: Some("generations/rust-prev".to_owned()),
                server_was_loaded: true,
                watchdog_was_loaded: false,
                created_at: 16,
                state: "ready".to_owned(),
            })
            .unwrap();
        store.mark_service_rollback_ready("rb-win-1").unwrap();
        drop(store);

        let active = read_active_runtime_generation_readonly(&dir)
            .unwrap()
            .expect("active generation should be readable");
        assert_eq!(active.generation_id, "rust-a");
        let gen_a = read_runtime_generation_readonly(&dir, "rust-a")
            .unwrap()
            .expect("generation a should be readable");
        assert_eq!(gen_a.activated_at, Some(15));
        let ready = read_latest_ready_service_rollback_readonly(&dir)
            .unwrap()
            .expect("ready rollback should be readable");
        assert_eq!(ready.rollback_id, "rb-win-1");
        assert!(
            read_incomplete_windows_service_rollback_readonly(&dir)
                .unwrap()
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_windows_single_host_install_is_atomic_abandons_stale_incomplete_rows_and_never_leaves_staged()
     {
        let mut store = StateStore::open(":memory:").unwrap();
        store
            .prepare_service_rollback(&ServiceRollbackRecord {
                rollback_id: "rb-win-stale".to_owned(),
                source_kind: "windows-single-host".to_owned(),
                activated_generation_id: "rust-old".to_owned(),
                server_plist_backup: Some("{}".to_owned()),
                watchdog_plist_backup: None,
                previous_current_target: Some("generations/rust-older".to_owned()),
                server_was_loaded: true,
                watchdog_was_loaded: false,
                created_at: 5,
                state: "ready".to_owned(),
            })
            .unwrap();
        store.mark_service_rollback_ready("rb-win-stale").unwrap();
        store.claim_service_rollback("rb-win-stale").unwrap();
        store
            .finish_service_rollback("rb-win-stale", "rollback_failed", 6)
            .unwrap();

        let adopt = WindowsPreviousGenerationAdopt {
            generation_id: "rust-1111111111111111".to_owned(),
            runtime_path: "/generations/rust-1111111111111111/herdr-mcp.exe".to_owned(),
            sha256: "a".repeat(64),
        };
        let new_rb = ServiceRollbackRecord {
            rollback_id: "rb-win-2".to_owned(),
            source_kind: "windows-single-host".to_owned(),
            activated_generation_id: "rust-2222222222222222".to_owned(),
            server_plist_backup: Some("{\"schema_version\":1}".to_owned()),
            watchdog_plist_backup: None,
            previous_current_target: Some("generations/rust-1111111111111111".to_owned()),
            server_was_loaded: true,
            watchdog_was_loaded: false,
            created_at: 20,
            state: "ready".to_owned(),
        };
        store
            .commit_windows_single_host_install(
                "rust-2222222222222222",
                "/generations/rust-2222222222222222/herdr-mcp.exe",
                &"b".repeat(64),
                Some(&adopt),
                Some(&new_rb),
                20,
            )
            .unwrap();

        let stale = store
            .service_rollback_by_id("rb-win-stale")
            .unwrap()
            .unwrap();
        assert_eq!(stale.state, "abandoned");
        let adopted = store
            .runtime_generation("rust-1111111111111111")
            .unwrap()
            .unwrap();
        assert_eq!(adopted.state, "previous");
        assert!(adopted.activated_at.is_some());
        assert_eq!(
            store
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            "rust-2222222222222222"
        );
        assert_eq!(
            store
                .latest_ready_service_rollback()
                .unwrap()
                .unwrap()
                .rollback_id,
            "rb-win-2"
        );

        // Conflicting SHA on existing generation must roll back the entire transaction.
        let err = store
            .commit_windows_single_host_install(
                "rust-2222222222222222",
                "/generations/rust-2222222222222222/herdr-mcp.exe",
                &"c".repeat(64),
                None,
                None,
                30,
            )
            .unwrap_err();
        assert!(err.contains("mismatch"));
    }

    #[test]
    fn split_cutover_and_restore_split_retire_rollbacks_as_invalidated_by_split_and_revert_symmetrically()
     {
        let mut store = StateStore::open(":memory:").unwrap();
        // Pre-ledger split cutover followed by revert must leave zero generations.
        let adopt = WindowsPreviousGenerationAdopt {
            generation_id: "rust-1111111111111111".to_owned(),
            runtime_path: "/generations/rust-1111111111111111/herdr-mcp.exe".to_owned(),
            sha256: "1".repeat(64),
        };
        let revert_pre = store
            .commit_windows_split_cutover(
                "rust-2222222222222222",
                "/generations/rust-2222222222222222/herdr-mcp.exe",
                &"2".repeat(64),
                Some(&adopt),
                10,
            )
            .unwrap();
        assert_eq!(
            store
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            "rust-2222222222222222"
        );
        store.revert_windows_ledger(&revert_pre).unwrap();
        assert!(store.active_runtime_generation().unwrap().is_none());
        assert!(
            store
                .runtime_generation("rust-1111111111111111")
                .unwrap()
                .is_none()
        );

        // Seed G1 -> G2 single-host upgrade (creates ready rollback rb-12), then split cutover.
        store
            .commit_windows_single_host_install(
                "rust-2222222222222222",
                "/generations/rust-2222222222222222/herdr-mcp.exe",
                &"2".repeat(64),
                Some(&adopt),
                Some(&ServiceRollbackRecord {
                    rollback_id: "rb-12".to_owned(),
                    source_kind: "windows-single-host".to_owned(),
                    activated_generation_id: "rust-2222222222222222".to_owned(),
                    server_plist_backup: Some("{}".to_owned()),
                    watchdog_plist_backup: None,
                    previous_current_target: Some("generations/rust-1111111111111111".to_owned()),
                    server_was_loaded: true,
                    watchdog_was_loaded: false,
                    created_at: 20,
                    state: "ready".to_owned(),
                }),
                20,
            )
            .unwrap();
        let revert_restore = store
            .commit_windows_restore_split(
                "rust-1111111111111111",
                "/generations/rust-1111111111111111/herdr-mcp.exe",
                &"1".repeat(64),
                30,
            )
            .unwrap();
        assert_eq!(
            store
                .service_rollback_by_id("rb-12")
                .unwrap()
                .unwrap()
                .state,
            "invalidated_by_split"
        );
        assert!(store.latest_ready_service_rollback().unwrap().is_none());

        // Reverting restore-split must restore active G2 and ready rb-12.
        store.revert_windows_ledger(&revert_restore).unwrap();
        assert_eq!(
            store
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            "rust-2222222222222222"
        );
        assert_eq!(
            store
                .service_rollback_by_id("rb-12")
                .unwrap()
                .unwrap()
                .state,
            "ready"
        );

        // Re-commit restore-split, then re-install G2 and G3 and roll back G3 -> G2:
        // rb-12 (invalidated_by_split) must NEVER be resurrected across split boundary.
        store
            .commit_windows_restore_split(
                "rust-1111111111111111",
                "/generations/rust-1111111111111111/herdr-mcp.exe",
                &"1".repeat(64),
                40,
            )
            .unwrap();
        store
            .commit_windows_single_host_install(
                "rust-2222222222222222",
                "/generations/rust-2222222222222222/herdr-mcp.exe",
                &"2".repeat(64),
                None,
                None,
                50,
            )
            .unwrap();
        store
            .commit_windows_single_host_install(
                "rust-3333333333333333",
                "/generations/rust-3333333333333333/herdr-mcp.exe",
                &"3".repeat(64),
                None,
                Some(&ServiceRollbackRecord {
                    rollback_id: "rb-23".to_owned(),
                    source_kind: "windows-single-host".to_owned(),
                    activated_generation_id: "rust-3333333333333333".to_owned(),
                    server_plist_backup: Some("{}".to_owned()),
                    watchdog_plist_backup: None,
                    previous_current_target: Some("generations/rust-2222222222222222".to_owned()),
                    server_was_loaded: true,
                    watchdog_was_loaded: false,
                    created_at: 60,
                    state: "ready".to_owned(),
                }),
                60,
            )
            .unwrap();
        store.claim_service_rollback("rb-23").unwrap();
        store
            .complete_service_rollback(
                "rb-23",
                "rust-3333333333333333",
                Some("rust-2222222222222222"),
                70,
            )
            .unwrap();
        assert_eq!(
            store
                .service_rollback_by_id("rb-12")
                .unwrap()
                .unwrap()
                .state,
            "invalidated_by_split"
        );
        assert!(store.latest_ready_service_rollback().unwrap().is_none());
    }

    #[test]
    fn in_memory_journal_mode_is_memory() {
        let store = StateStore::open(":memory:").unwrap();
        assert_eq!(store.journal_mode().unwrap(), "memory");
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn transaction_commits_work() {
        let mut store = StateStore::open(":memory:").unwrap();
        store
            .transaction(|tx| {
                tx.execute(
                    "INSERT INTO operations (op_id, kind, created_at, updated_at)
                     VALUES ('tx-1', 'test', 1, 1);",
                )?;
                Ok(())
            })
            .unwrap();
        let count = store
            .scalar_i64("SELECT COUNT(*) FROM operations WHERE op_id = 'tx-1'")
            .unwrap()
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn transaction_rolls_back_on_error() {
        let mut store = StateStore::open(":memory:").unwrap();
        let result: Result<i32, String> = store.transaction(|tx| {
            tx.execute(
                "INSERT INTO operations (op_id, kind, created_at, updated_at)
                 VALUES ('op-2', 'test', 1, 1);",
            )?;
            // Force rollback.
            Err("boom".to_owned())
        });
        assert!(result.is_err());
        let count = store
            .scalar_i64("SELECT COUNT(*) FROM operations WHERE op_id = 'op-2'")
            .unwrap()
            .unwrap();
        assert_eq!(count, 0, "rolled-back insert must not be visible");
    }

    #[test]
    fn rollback_via_drop_is_atomic() {
        let mut store = StateStore::open(":memory:").unwrap();
        // A failed ledger insert+second write must stay invisible after rollback.
        store
            .transaction(|tx| {
                tx.execute(
                    "INSERT INTO operations (op_id, kind, created_at, updated_at)
                     VALUES ('op-3', 'test', 1, 1);",
                )?;
                // Second statement is also part of the same tx; both undone.
                tx.execute(
                    "INSERT INTO operations (op_id, kind, created_at, updated_at)
                     VALUES ('op-4', 'test', 1, 1);",
                )?;
                Err::<i32, String>("rollback-now".to_owned())
            })
            .unwrap_err();
        let count = store
            .scalar_i64("SELECT COUNT(*) FROM operations WHERE op_id IN ('op-3','op-4')")
            .unwrap()
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn future_schema_version_fails_closed() {
        let path = temp_db_path();
        let store = StateStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        // Simulate a future/newer store by raising the recorded version.
        store
            .execute(&format!(
                "UPDATE meta SET value = '{}' WHERE key = '{META_SCHEMA_VERSION}'",
                SCHEMA_VERSION + 5
            ))
            .unwrap();
        // Reopening must refuse, never silently downgrade.
        let result = StateStore::open(&path);
        assert!(result.is_err());
        let message = result.err().unwrap();
        assert!(message.contains("newer than this binary supports"));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn schema_eight_binary_refuses_v12_and_requires_compatible_rollback_state() {
        let path = temp_db_path();
        {
            let store = StateStore::open(&path).unwrap();
            assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        }
        let schema_eight_connection = open_connection(Some(&path)).unwrap();
        let error = migrate_to(&schema_eight_connection, 8, &MIGRATIONS[..8]).unwrap_err();
        let error = error.to_string();
        assert!(error.contains("newer than this binary supports (8)"));
        assert!(error.contains("schema-8 database backup"));
        assert!(error.contains(&format!("schema-{SCHEMA_VERSION}-capable binary")));
        drop(schema_eight_connection);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn malformed_schema_version_fails_closed() {
        let path = temp_db_path();
        let store = StateStore::open(&path).unwrap();
        store
            .execute(&format!(
                "UPDATE meta SET value = 'not-a-version' WHERE key = '{META_SCHEMA_VERSION}'"
            ))
            .unwrap();
        drop(store);

        let result = StateStore::open(&path);
        assert!(result.is_err());
        let message = result.err().unwrap();
        assert!(message.contains("invalid meta schema_version"));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn open_creates_parent_directory() {
        let dir = temp_dir().join("nested").join("deeper");
        let path = dir.join("state.sqlite");
        let store = StateStore::open(&path).unwrap();
        assert!(path.exists());
        assert!(store.schema_version().unwrap() >= 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "parent dir should be 0o700");
            let file_mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(file_mode & 0o777, 0o600, "db file should be 0o600");
        }
        std::fs::remove_dir_all(dir.parent().unwrap()).ok();
    }

    #[test]
    fn open_in_dir_creates_dir_and_secure_file() {
        let dir = temp_dir();
        let store = StateStore::open_in_dir(&dir, "state").unwrap();
        assert!(store.path().unwrap().ends_with("state.db"));
        assert!(store.schema_version().unwrap() >= 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(dir_mode & 0o777, 0o700);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn open_in_dir_rejects_db_name_path_escape() {
        let dir = temp_dir();
        for name in ["", ".", "..", "../outside.db", "nested/state.db"] {
            let error = StateStore::open_in_dir(&dir, name).unwrap_err();
            assert!(
                error.contains("one file name"),
                "unexpected error for {name:?}: {error}"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn continuity_turns_keep_single_active_conversation_owner_and_repair_legacy_duplicates() {
        let mut store = StateStore::open(":memory:").unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert!(
            store
                .append_continuity_turn(ContinuityTurnInput {
                    continuity_id: "hc:alpha",
                    conversation_id: "conv-a",
                    workspace_id: Some("w19"),
                    project_id: Some("project-a"),
                    title: Some("Continuity alpha"),
                    message_id: "msg-user-1",
                    role: "user",
                    text: "continue the work",
                    fingerprint: Some("fp-user-1"),
                    observed_at: 100,
                })
                .unwrap()
        );
        assert!(
            !store
                .append_continuity_turn(ContinuityTurnInput {
                    continuity_id: "hc:alpha",
                    conversation_id: "conv-a",
                    workspace_id: Some("w19"),
                    project_id: Some("project-a"),
                    title: Some("Continuity alpha"),
                    message_id: "msg-user-1",
                    role: "user",
                    text: "duplicate payload is ignored",
                    fingerprint: Some("fp-user-1"),
                    observed_at: 101,
                })
                .unwrap()
        );
        assert!(
            store
                .append_continuity_turn(ContinuityTurnInput {
                    continuity_id: "hc:alpha",
                    conversation_id: "conv-a",
                    workspace_id: Some("w19"),
                    project_id: Some("project-a"),
                    title: None,
                    message_id: "msg-assistant-1",
                    role: "assistant",
                    text: "work completed",
                    fingerprint: None,
                    observed_at: 102,
                })
                .unwrap()
        );

        let resume = store.continuity_resume("hc:alpha", 32).unwrap().unwrap();
        assert_eq!(resume.continuity_id, "hc:alpha");
        assert_eq!(resume.turns.len(), 2);
        assert_eq!(resume.turns[0].message_id, "msg-user-1");
        assert_eq!(resume.turns[1].message_id, "msg-assistant-1");
        assert_eq!(
            store.continuity_for_conversation("conv-a").unwrap(),
            Some("hc:alpha".to_owned())
        );

        store
            .append_continuity_turn(ContinuityTurnInput {
                continuity_id: "hc:beta",
                conversation_id: "conv-a",
                workspace_id: Some("w20"),
                project_id: Some("project-a"),
                title: Some("Continuity beta"),
                message_id: "msg-user-2",
                role: "user",
                text: "other chain",
                fingerprint: None,
                observed_at: 103,
            })
            .unwrap();
        assert_eq!(
            store.continuity_for_conversation("conv-a").unwrap(),
            Some("hc:alpha".to_owned())
        );
        let resume = store.continuity_resume("hc:alpha", 32).unwrap().unwrap();
        assert_eq!(resume.turns.len(), 3);
        assert_eq!(resume.turns[2].message_id, "msg-user-2");
        assert!(store.continuity_resume("hc:beta", 32).unwrap().is_none());
        assert_eq!(store.continuity_candidates(10).unwrap().len(), 1);

        store
            .append_continuity_turn(ContinuityTurnInput {
                continuity_id: "hc:beta",
                conversation_id: "conv-b",
                workspace_id: Some("w20"),
                project_id: Some("project-a"),
                title: Some("Continuity beta"),
                message_id: "msg-beta-1",
                role: "user",
                text: "independent chain",
                fingerprint: None,
                observed_at: 104,
            })
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO continuity_bindings (
                    continuity_id, conversation_id, workspace_id, bound_at
                 ) VALUES (?1, ?2, ?3, ?4)",
                params!["hc:beta", "conv-a", "w20", 105],
            )
            .unwrap();
        assert_eq!(
            store.continuity_for_conversation("conv-a").unwrap_err(),
            "continuity_binding_ambiguous"
        );

        store
            .append_continuity_turn(ContinuityTurnInput {
                continuity_id: "hc:alpha",
                conversation_id: "conv-a",
                workspace_id: Some("w19"),
                project_id: Some("project-a"),
                title: None,
                message_id: "msg-assistant-2",
                role: "assistant",
                text: "repair legacy duplicate owner",
                fingerprint: None,
                observed_at: 106,
            })
            .unwrap();
        assert_eq!(
            store.continuity_for_conversation("conv-a").unwrap(),
            Some("hc:alpha".to_owned())
        );
        assert_eq!(
            store.continuity_for_conversation("conv-b").unwrap(),
            Some("hc:beta".to_owned())
        );
    }

    #[test]
    fn continuity_lookup_recovers_only_strict_legacy_conversation_segments() {
        let store = StateStore::open(":memory:").unwrap();
        store
            .conn
            .execute_batch(
                "INSERT INTO continuity_chains
                    (continuity_id, project_id, status, created_at, updated_at)
                 VALUES
                    ('hc:alpha', 'project-a', 'active', 90, 110),
                    ('hc:beta', 'project-a', 'active', 190, 210),
                    ('hc:gamma', 'project-a', 'active', 290, 310);
                 INSERT INTO continuity_bindings
                    (continuity_id, conversation_id, workspace_id, bound_at)
                 VALUES
                    ('hc:alpha', 'conv-a', 'w1', 100),
                    ('hc:beta', 'conv-a', 'w2', 200),
                    ('hc:gamma', 'conv-a', 'w3', 300);
                 INSERT INTO continuity_turns
                    (continuity_id, conversation_id, message_id, role, text, observed_at)
                 VALUES
                    ('hc:alpha', 'conv-a', 'alpha-1', 'user', 'alpha first', 100),
                    ('hc:alpha', 'conv-a', 'alpha-2', 'assistant', 'alpha last', 110),
                    ('hc:beta', 'conv-a', 'beta-1', 'user', 'beta first', 200),
                    ('hc:beta', 'conv-a', 'beta-2', 'assistant', 'beta last', 210),
                    ('hc:gamma', 'conv-a', 'gamma-1', 'user', 'gamma first', 300),
                    ('hc:gamma', 'conv-a', 'gamma-2', 'assistant', 'gamma last', 310);",
            )
            .unwrap();

        assert_eq!(
            store.continuity_for_conversation("conv-a").unwrap(),
            Some("hc:gamma".to_owned())
        );
        let binding_count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(DISTINCT continuity_id)
                 FROM continuity_bindings WHERE conversation_id = 'conv-a'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(binding_count, 3, "read-side recovery must preserve history");

        store
            .conn
            .execute_batch(
                "INSERT INTO continuity_chains
                    (continuity_id, project_id, status, created_at, updated_at)
                 VALUES ('hc:delta', 'project-a', 'active', 195, 205);
                 INSERT INTO continuity_bindings
                    (continuity_id, conversation_id, workspace_id, bound_at)
                 VALUES ('hc:delta', 'conv-a', 'w4', 205);
                 INSERT INTO continuity_turns
                    (continuity_id, conversation_id, message_id, role, text, observed_at)
                 VALUES ('hc:delta', 'conv-a', 'delta-1', 'user', 'overlap', 205);",
            )
            .unwrap();
        assert_eq!(
            store.continuity_for_conversation("conv-a").unwrap_err(),
            "continuity_binding_ambiguous"
        );
    }

    /// user keeps 接力 after a dispatch bind | Given a ChatGPT conversation and
    /// workspace bound only through the dispatch/auto-bind path | When the same
    /// conversation is attached twice | Then one durable chain owns both the
    /// provider conversation id and its canonical URL, with one provider binding,
    /// and a repeat attach creates nothing.
    #[test]
    fn attach_continuity_is_idempotent_and_resolves_both_conversation_identities() {
        let state_db_dir = temp_dir();
        let mut store = StateStore::open_in_dir(&state_db_dir, "state").unwrap();
        let attach = |store: &mut StateStore| {
            store
                .attach_continuity_for_conversation(ContinuityAttachInput {
                    conversation_id: "6ae86982-3f8f-83e9-8c9f-b99360c5b44f",
                    conversation_aliases: &[
                        "https://chatgpt.com/c/6ae86982-3f8f-83e9-8c9f-b99360c5b44f",
                    ],
                    provider: Some("chatgpt"),
                    account_ref: Some("bra_chatgpt_account"),
                    space_ref: Some("brs_chatgpt_space"),
                    session_ref: Some("brs_chatgpt_6ae86982"),
                    workspace_id: Some("w1"),
                    project_id: Some("g-p-6a89c078669481918c8eb70fdfd3d978"),
                    title: Some("Herdr 会话"),
                    observed_at: 1_700_000_000_000,
                })
                .unwrap()
        };
        let first = attach(&mut store);
        assert!(first.created);
        assert!(first.workspace_bound);
        let second = attach(&mut store);
        assert_eq!(second.continuity_id, first.continuity_id);
        assert!(!second.created);
        assert!(
            !second.workspace_bound,
            "a repeated attach must not insert another binding row"
        );

        // Both identities the extension uses resolve to the same chain, which is
        // exactly what `/extension/continuity/resolve` and `browser_handoff.prepare`
        // need after a dispatch-only bind.
        assert_eq!(
            store
                .continuity_for_conversation("6ae86982-3f8f-83e9-8c9f-b99360c5b44f")
                .unwrap(),
            Some(first.continuity_id.clone())
        );
        assert_eq!(
            store
                .continuity_for_conversation(
                    "https://chatgpt.com/c/6ae86982-3f8f-83e9-8c9f-b99360c5b44f"
                )
                .unwrap(),
            Some(first.continuity_id.clone())
        );
        assert_eq!(
            store
                .continuity_for_provider_session("chatgpt", "brs_chatgpt_6ae86982")
                .unwrap(),
            Some(first.continuity_id.clone())
        );
        let chain_count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM continuity_chains", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            chain_count, 1,
            "repeat binds must not create duplicate chains"
        );
        let provider_binding_count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM continuity_provider_bindings",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(provider_binding_count, 1);
        let resume = store
            .continuity_resume(&first.continuity_id, 8)
            .unwrap()
            .expect("attached chain must be durable");
        assert_eq!(resume.status, "active");
        assert_eq!(resume.title.as_deref(), Some("Herdr 会话"));
        assert_eq!(
            resume.project_id.as_deref(),
            Some("g-p-6a89c078669481918c8eb70fdfd3d978")
        );
        std::fs::remove_dir_all(state_db_dir).ok();
    }

    /// user keeps one continuity chain | Given a chain the extension already
    /// created by journaling a turn | When the dispatch attaches the same
    /// conversation | Then the existing chain is reused instead of forked.
    #[test]
    fn attach_continuity_reuses_an_existing_journal_owner_chain() {
        let mut store = StateStore::open(":memory:").unwrap();
        store
            .append_continuity_turn(ContinuityTurnInput {
                continuity_id: "hc:1abc:7zzzzzz",
                conversation_id: "conv-dispatch",
                workspace_id: Some("w7"),
                project_id: None,
                title: None,
                message_id: "m1",
                role: "user",
                text: "继续实现 #834",
                fingerprint: None,
                observed_at: 100,
            })
            .unwrap();
        let attached = store
            .attach_continuity_for_conversation(ContinuityAttachInput {
                conversation_id: "conv-dispatch",
                conversation_aliases: &["https://chatgpt.com/c/conv-dispatch"],
                provider: Some("chatgpt"),
                account_ref: Some("account-a"),
                space_ref: None,
                session_ref: Some("session-a"),
                workspace_id: Some("w7"),
                project_id: None,
                title: None,
                observed_at: 200,
            })
            .unwrap();
        assert_eq!(attached.continuity_id, "hc:1abc:7zzzzzz");
        assert!(!attached.created);
        let chain_count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM continuity_chains", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(chain_count, 1);
        assert_eq!(
            store
                .continuity_for_conversation("https://chatgpt.com/c/conv-dispatch")
                .unwrap(),
            Some("hc:1abc:7zzzzzz".to_owned())
        );
    }

    /// user is never handed the wrong work chain | Given two active chains that
    /// already own one conversation | When a dispatch attaches that conversation
    /// | Then the attach fails closed and writes no third chain.
    #[test]
    fn attach_continuity_fails_closed_on_ambiguous_ownership() {
        let mut store = StateStore::open(":memory:").unwrap();
        store
            .conn
            .execute_batch(
                "INSERT INTO continuity_chains
                    (continuity_id, project_id, status, created_at, updated_at)
                 VALUES
                    ('hc:alpha', 'project-a', 'active', 90, 110),
                    ('hc:beta', 'project-a', 'active', 190, 210);
                 INSERT INTO continuity_bindings
                    (continuity_id, conversation_id, workspace_id, bound_at)
                 VALUES
                    ('hc:alpha', 'conv-a', 'w1', 100),
                    ('hc:beta', 'conv-a', 'w2', 200);",
            )
            .unwrap();
        let error = store
            .attach_continuity_for_conversation(ContinuityAttachInput {
                conversation_id: "conv-a",
                conversation_aliases: &[],
                provider: Some("chatgpt"),
                account_ref: None,
                space_ref: None,
                session_ref: Some("session-a"),
                workspace_id: Some("w1"),
                project_id: None,
                title: None,
                observed_at: 300,
            })
            .unwrap_err();
        assert_eq!(error, "continuity_binding_ambiguous");
        let chain_count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM continuity_chains", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            chain_count, 2,
            "an ambiguous attach must not create a chain"
        );
        let provider_binding_count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM continuity_provider_bindings",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(provider_binding_count, 0);
    }

    #[test]
    fn attach_continuity_isolates_accounts_sharing_conversation_id_and_url() {
        let mut store = StateStore::open(":memory:").unwrap();
        let url = "https://chatgpt.com/c/shared-conv-acc7";
        let attach_a = store
            .attach_continuity_for_conversation(ContinuityAttachInput {
                conversation_id: "shared-conv-acc7",
                conversation_aliases: &[url],
                provider: Some("chatgpt"),
                account_ref: Some("bra_acct_a"),
                space_ref: None,
                session_ref: Some("brs_acct_a"),
                workspace_id: Some("w1"),
                project_id: None,
                title: Some("Account A chain"),
                observed_at: 100,
            })
            .unwrap();
        assert!(attach_a.created);

        let attach_b = store
            .attach_continuity_for_conversation(ContinuityAttachInput {
                conversation_id: "shared-conv-acc7",
                conversation_aliases: &[url],
                provider: Some("chatgpt"),
                account_ref: Some("bra_acct_b"),
                space_ref: None,
                session_ref: Some("brs_acct_b"),
                workspace_id: Some("w2"),
                project_id: None,
                title: Some("Account B chain"),
                observed_at: 200,
            })
            .unwrap();
        assert!(
            attach_b.created,
            "account B must get its own chain instead of reusing account A's chain"
        );
        assert_ne!(
            attach_b.continuity_id, attach_a.continuity_id,
            "two accounts sharing a conversation_id/URL must produce distinct hc:auto chains"
        );
        assert!(attach_a.continuity_id.starts_with("hc:auto:"));
        assert!(attach_b.continuity_id.starts_with("hc:auto:"));

        // Re-attaching account A must reuse A's chain idempotently without ambiguity.
        let repeat_a = store
            .attach_continuity_for_conversation(ContinuityAttachInput {
                conversation_id: "shared-conv-acc7",
                conversation_aliases: &[url],
                provider: Some("chatgpt"),
                account_ref: Some("bra_acct_a"),
                space_ref: None,
                session_ref: Some("brs_acct_a"),
                workspace_id: Some("w1"),
                project_id: None,
                title: Some("Account A chain"),
                observed_at: 300,
            })
            .unwrap();
        assert_eq!(repeat_a.continuity_id, attach_a.continuity_id);
        assert!(!repeat_a.created);
    }

    #[test]
    fn append_continuity_turn_scoped_protects_foreign_bindings_and_rejects_forged_chain() {
        let mut store = StateStore::open(":memory:").unwrap();
        let scope_a = ContinuityAccountScope {
            provider: "chatgpt",
            account_ref: "bra_acct_a",
            space_ref: Some("brsp_a"),
            session_ref: Some("brs_a"),
        };
        let scope_b = ContinuityAccountScope {
            provider: "chatgpt",
            account_ref: "bra_acct_b",
            space_ref: Some("brsp_b"),
            session_ref: Some("brs_b"),
        };

        // Account A writes to hc:chain-a on w1; Account B writes to hc:chain-b on w2,
        // both for the same conversation_id. Account B's multi-owner append must NOT
        // delete Account A's continuity_bindings row.
        let (ins_a, id_a) = store
            .append_continuity_turn_scoped(
                ContinuityTurnInput {
                    continuity_id: "hc:chain-a",
                    conversation_id: "conv-shared",
                    workspace_id: Some("w1"),
                    project_id: None,
                    title: Some("Chain A"),
                    message_id: "msg-a-1",
                    role: "user",
                    text: "A turn 1",
                    fingerprint: None,
                    observed_at: 100,
                },
                Some(scope_a),
            )
            .unwrap();
        assert!(ins_a);
        assert_eq!(id_a, "hc:chain-a");

        let (ins_b, id_b) = store
            .append_continuity_turn_scoped(
                ContinuityTurnInput {
                    continuity_id: "hc:chain-b",
                    conversation_id: "conv-shared",
                    workspace_id: Some("w2"),
                    project_id: None,
                    title: Some("Chain B"),
                    message_id: "msg-b-1",
                    role: "user",
                    text: "B turn 1",
                    fingerprint: None,
                    observed_at: 200,
                },
                Some(scope_b),
            )
            .unwrap();
        assert!(ins_b);
        assert_eq!(id_b, "hc:chain-b");

        let a_binding_exists: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM continuity_bindings
                 WHERE continuity_id = 'hc:chain-a' AND conversation_id = 'conv-shared' AND workspace_id = 'w1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            a_binding_exists, 1,
            "account B append must never delete account A's binding"
        );

        // Typed provenance columns are persisted on continuity_turns.
        let (prov, acct, space, sess): (String, String, String, String) = store
            .conn
            .query_row(
                "SELECT provider, account_ref, space_ref, provider_session_ref
                 FROM continuity_turns WHERE continuity_id = 'hc:chain-a' AND message_id = 'msg-a-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(prov, "chatgpt");
        assert_eq!(acct, "bra_acct_a");
        assert_eq!(space, "brsp_a");
        assert_eq!(sess, "brs_a");

        // Forged continuity_id belonging to Account A fails closed for Account B.
        let forged_err = store
            .append_continuity_turn_scoped(
                ContinuityTurnInput {
                    continuity_id: "hc:chain-a",
                    conversation_id: "conv-shared",
                    workspace_id: Some("w2"),
                    project_id: None,
                    title: None,
                    message_id: "msg-forged",
                    role: "assistant",
                    text: "forged turn",
                    fingerprint: None,
                    observed_at: 300,
                },
                Some(scope_b),
            )
            .unwrap_err();
        assert_eq!(forged_err, "continuity_account_mismatch");
    }

    #[test]
    fn continuity_history_reads_isolate_accounts_and_reject_unprovable_mixed_summaries() {
        let mut store = StateStore::open(":memory:").unwrap();
        let scope_chatgpt_a = ContinuityAccountScope {
            provider: "chatgpt",
            account_ref: "bra_chatgpt_a",
            space_ref: None,
            session_ref: Some("brs_chatgpt_a"),
        };
        let scope_chatgpt_b = ContinuityAccountScope {
            provider: "chatgpt",
            account_ref: "bra_chatgpt_b",
            space_ref: None,
            session_ref: Some("brs_chatgpt_b"),
        };
        let scope_gemini_b = ContinuityAccountScope {
            provider: "gemini",
            account_ref: "bra_gemini_b",
            space_ref: None,
            session_ref: Some("brs_gemini_b"),
        };

        // Shared Work Memory chain with ChatGPT A + Gemini B + an untagged turn + a checkpoint + title.
        store
            .bind_work_memory(WorkMemoryBindingInput {
                continuity_id: "wm:mixed",
                project_ref: "project:mixed",
                repo_id: "github.com/whshang/herdr-mcp",
                work_chain_id: "wc_22222222222222222222222222222222",
                provider: "chatgpt",
                account_ref: Some("bra_chatgpt_a"),
                space_ref: None,
                session_ref: "brs_chatgpt_a",
                bound_at: 100,
            })
            .unwrap();
        store
            .bind_work_memory(WorkMemoryBindingInput {
                continuity_id: "wm:mixed",
                project_ref: "project:mixed",
                repo_id: "github.com/whshang/herdr-mcp",
                work_chain_id: "wc_22222222222222222222222222222222",
                provider: "gemini",
                account_ref: Some("bra_gemini_b"),
                space_ref: None,
                session_ref: "brs_gemini_b",
                bound_at: 101,
            })
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE continuity_chains SET title = 'Shared Mixed Secret Title' WHERE continuity_id = 'wm:mixed'",
                [],
            )
            .unwrap();
        store
            .append_work_memory_turn(WorkMemoryTurnInput {
                continuity_id: "wm:mixed",
                provider: "chatgpt",
                account_ref: Some("bra_chatgpt_a"),
                space_ref: None,
                session_ref: "brs_chatgpt_a",
                provider_message_ref: "m-chatgpt-a",
                role: "user",
                text: "ChatGPT A owned turn content",
                fingerprint: None,
                observed_at: 110,
            })
            .unwrap();
        store
            .append_work_memory_turn(WorkMemoryTurnInput {
                continuity_id: "wm:mixed",
                provider: "gemini",
                account_ref: Some("bra_gemini_b"),
                space_ref: None,
                session_ref: "brs_gemini_b",
                provider_message_ref: "m-gemini-b",
                role: "assistant",
                text: "Gemini B secret collaboration reply",
                fingerprint: None,
                observed_at: 120,
            })
            .unwrap();
        // Untagged legacy turn inside mixed chain must NOT leak to either account in scoped reads.
        store
            .conn
            .execute(
                "INSERT INTO continuity_turns (
                    continuity_id, conversation_id, message_id, role, text, observed_at
                 ) VALUES ('wm:mixed', 'conv-legacy-mixed', 'm-untagged', 'user', 'unprovable legacy turn', 115)",
                [],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO continuity_checkpoints (
                    continuity_id, checkpoint_id, through_message_id, summary, created_at
                 ) VALUES ('wm:mixed', 'ckpt-1', 'm-gemini-b', 'Unprovable mixed summary', 130)",
                [],
            )
            .unwrap();

        // Account-scoped resume on mixed chain returns ONLY ChatGPT A's turn and rejects checkpoint + title.
        let resumed_a = store
            .continuity_resume_scoped("wm:mixed", 32, Some(scope_chatgpt_a))
            .unwrap()
            .expect("ChatGPT A has provably owned turn");
        assert_eq!(resumed_a.turns.len(), 1);
        assert_eq!(resumed_a.turns[0].text, "ChatGPT A owned turn content");
        assert_eq!(
            resumed_a.checkpoint, None,
            "mixed chain must reject unprovable checkpoint summary"
        );
        assert_eq!(
            resumed_a.title, None,
            "mixed chain must omit unprovable chain title"
        );

        // ChatGPT B (foreign) sees None.
        assert!(
            store
                .continuity_resume_scoped("wm:mixed", 32, Some(scope_chatgpt_b))
                .unwrap()
                .is_none()
        );

        // Scoped search for ChatGPT A must NOT match Gemini B's turn or mixed chain title, and must not leak Gemini B excerpt.
        let search_foreign_text = store
            .continuity_search_scoped(
                ContinuitySearchInput {
                    query: Some("Gemini B secret"),
                    limit: 5,
                    ..ContinuitySearchInput::default()
                },
                Some(scope_chatgpt_a),
            )
            .unwrap();
        assert!(search_foreign_text.is_empty());

        let search_mixed_title = store
            .continuity_search_scoped(
                ContinuitySearchInput {
                    query: Some("Shared Mixed Secret Title"),
                    limit: 5,
                    ..ContinuitySearchInput::default()
                },
                Some(scope_chatgpt_a),
            )
            .unwrap();
        assert!(search_mixed_title.is_empty());

        let search_own_text = store
            .continuity_search_scoped(
                ContinuitySearchInput {
                    query: Some("ChatGPT A owned"),
                    limit: 5,
                    ..ContinuitySearchInput::default()
                },
                Some(scope_chatgpt_a),
            )
            .unwrap();
        assert_eq!(search_own_text.len(), 1);
        assert_eq!(search_own_text[0].title, None);
        assert_eq!(search_own_text[0].recent_assistant_excerpt, None);
        assert!(
            search_own_text[0]
                .recent_user_excerpt
                .as_deref()
                .unwrap()
                .contains("ChatGPT A owned")
        );

        // Work Memory explicit partition remains fully compatible across providers!
        let wm_resumed = store
            .work_memory_resume_by_partition(
                "project:mixed",
                "github.com/whshang/herdr-mcp",
                "wc_22222222222222222222222222222222",
                32,
            )
            .unwrap()
            .unwrap();
        assert_eq!(wm_resumed.turns.len(), 3);
        let _ = scope_gemini_b;
    }

    #[test]
    fn continuity_history_reads_treat_account_plus_legacy_turn_as_mixed_and_omit_unprovable_content()
     {
        let mut store = StateStore::open(":memory:").unwrap();
        let scope_a = ContinuityAccountScope {
            provider: "chatgpt",
            account_ref: "bra_acct_a",
            space_ref: None,
            session_ref: Some("brs_a"),
        };

        // 1. Chain with Account A's turn + blank-account legacy turn + checkpoint + title.
        store
            .append_continuity_turn_scoped(
                ContinuityTurnInput {
                    continuity_id: "hc:a-plus-legacy",
                    conversation_id: "conv-a-legacy",
                    workspace_id: Some("w-a"),
                    project_id: None,
                    title: Some("Mixed Legacy Title"),
                    message_id: "m-a-1",
                    role: "user",
                    text: "account A owned turn",
                    fingerprint: None,
                    observed_at: 100,
                },
                Some(scope_a),
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO continuity_turns (
                    continuity_id, conversation_id, message_id, role, text, observed_at,
                    provider, account_ref
                 ) VALUES ('hc:a-plus-legacy', 'conv-a-legacy', 'm-legacy-1', 'assistant', 'secret legacy blank reply', 110, 'legacy', '')",
                [],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO continuity_checkpoints (
                    continuity_id, checkpoint_id, through_message_id, summary, created_at
                 ) VALUES ('hc:a-plus-legacy', 'ckpt-mixed', 'm-legacy-1', 'Unprovable legacy summary', 120)",
                [],
            )
            .unwrap();

        let resumed_mixed = store
            .continuity_resume_scoped("hc:a-plus-legacy", 32, Some(scope_a))
            .unwrap()
            .expect("Account A has provable turn");
        assert_eq!(resumed_mixed.turns.len(), 1);
        assert_eq!(resumed_mixed.turns[0].text, "account A owned turn");
        assert_eq!(
            resumed_mixed.checkpoint, None,
            "mixed account+legacy chain must omit unprovable checkpoint"
        );
        assert_eq!(
            resumed_mixed.title, None,
            "mixed account+legacy chain must omit title"
        );

        let search_legacy_kw = store
            .continuity_search_scoped(
                ContinuitySearchInput {
                    query: Some("secret legacy blank"),
                    limit: 5,
                    ..ContinuitySearchInput::default()
                },
                Some(scope_a),
            )
            .unwrap();
        assert!(
            search_legacy_kw.is_empty(),
            "searching unprovable legacy text in mixed chain must return no hit"
        );

        let search_own_kw = store
            .continuity_search_scoped(
                ContinuitySearchInput {
                    query: Some("account A owned"),
                    limit: 5,
                    ..ContinuitySearchInput::default()
                },
                Some(scope_a),
            )
            .unwrap();
        assert_eq!(search_own_kw.len(), 1);
        assert_eq!(search_own_kw[0].title, None);
        assert_eq!(search_own_kw[0].recent_assistant_excerpt, None);

        let cands = store
            .continuity_candidates_scoped(10, Some(scope_a))
            .unwrap();
        let cand_mixed = cands
            .iter()
            .find(|c| c.continuity_id == "hc:a-plus-legacy")
            .unwrap();
        assert_eq!(cand_mixed.title, None);

        // 2. Chain with Account A's turn only + unanchored checkpoint (through_message_id IS NULL).
        store
            .append_continuity_turn_scoped(
                ContinuityTurnInput {
                    continuity_id: "hc:a-unanchored-ckpt",
                    conversation_id: "conv-a-unanchored",
                    workspace_id: Some("w-a"),
                    project_id: None,
                    title: Some("Unanchored Title"),
                    message_id: "m-a-2",
                    role: "user",
                    text: "account A unanchored turn",
                    fingerprint: None,
                    observed_at: 200,
                },
                Some(scope_a),
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO continuity_checkpoints (
                    continuity_id, checkpoint_id, through_message_id, summary, created_at
                 ) VALUES ('hc:a-unanchored-ckpt', 'ckpt-null', NULL, 'Unanchored summary', 210)",
                [],
            )
            .unwrap();
        let resumed_unanchored = store
            .continuity_resume_scoped("hc:a-unanchored-ckpt", 32, Some(scope_a))
            .unwrap()
            .unwrap();
        assert_eq!(resumed_unanchored.turns.len(), 1);
        assert_eq!(resumed_unanchored.checkpoint, None);
        assert_eq!(resumed_unanchored.title, None);

        // 3. Pure Account A chain with checkpoint anchored to A's message keeps title & checkpoint.
        store
            .append_continuity_turn_scoped(
                ContinuityTurnInput {
                    continuity_id: "hc:pure-a",
                    conversation_id: "conv-pure-a",
                    workspace_id: Some("w-a"),
                    project_id: None,
                    title: Some("Pure A Title"),
                    message_id: "m-pure-a-1",
                    role: "user",
                    text: "pure account A turn",
                    fingerprint: None,
                    observed_at: 300,
                },
                Some(scope_a),
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO continuity_checkpoints (
                    continuity_id, checkpoint_id, through_message_id, summary, created_at
                 ) VALUES ('hc:pure-a', 'ckpt-pure', 'm-pure-a-1', 'Pure A summary', 310)",
                [],
            )
            .unwrap();
        let resumed_pure_a = store
            .continuity_resume_scoped("hc:pure-a", 32, Some(scope_a))
            .unwrap()
            .unwrap();
        assert_eq!(resumed_pure_a.title.as_deref(), Some("Pure A Title"));
        assert_eq!(resumed_pure_a.checkpoint.as_deref(), Some("Pure A summary"));

        // 4. Blank-account N-1 turn added before PR8 downgrades hc:pure-a to mixed for Account A.
        store
            .conn
            .execute(
                "INSERT INTO continuity_turns (
                    continuity_id, conversation_id, message_id, role, text, observed_at,
                    provider, account_ref
                 ) VALUES ('hc:pure-a', 'conv-pure-a', 'm-unscoped', 'assistant', 'unscoped injection', 320, 'legacy', '')",
                [],
            )
            .unwrap();
        let downgraded = store
            .continuity_resume_scoped("hc:pure-a", 32, Some(scope_a))
            .unwrap()
            .unwrap();
        assert_eq!(downgraded.turns.len(), 1);
        assert_eq!(downgraded.turns[0].message_id, "m-pure-a-1");
        assert_eq!(downgraded.title, None);
        assert_eq!(downgraded.checkpoint, None);
        let search_injected = store
            .continuity_search_scoped(
                ContinuitySearchInput {
                    query: Some("unscoped injection"),
                    limit: 5,
                    ..ContinuitySearchInput::default()
                },
                Some(scope_a),
            )
            .unwrap();
        assert!(search_injected.is_empty());

        // 5. Pure legacy chain preserves turns + checkpoint for backward compatibility.
        store
            .conn
            .execute_batch(
                "INSERT INTO continuity_chains (continuity_id, title, status, created_at, updated_at)
                 VALUES ('hc:pure-legacy', 'Pure Legacy Title', 'active', 400, 410);
                 INSERT INTO continuity_turns (continuity_id, conversation_id, message_id, role, text, observed_at, provider, account_ref)
                 VALUES ('hc:pure-legacy', 'conv-pure-legacy', 'm-leg-only', 'user', 'pure legacy turn', 405, 'legacy', '');
                 INSERT INTO continuity_checkpoints (continuity_id, checkpoint_id, through_message_id, summary, created_at)
                 VALUES ('hc:pure-legacy', 'ckpt-leg', 'm-leg-only', 'Pure legacy summary', 410);",
            )
            .unwrap();
        let resumed_legacy = store
            .continuity_resume_scoped("hc:pure-legacy", 32, Some(scope_a))
            .unwrap()
            .unwrap();
        assert_eq!(resumed_legacy.turns.len(), 1);
        assert_eq!(resumed_legacy.title.as_deref(), Some("Pure Legacy Title"));
        assert_eq!(
            resumed_legacy.checkpoint.as_deref(),
            Some("Pure legacy summary")
        );
    }

    #[test]
    fn continuity_for_conversation_scoped_preserves_legacy_strict_time_segmentation() {
        let store = StateStore::open(":memory:").unwrap();
        let scope_a = ContinuityAccountScope {
            provider: "chatgpt",
            account_ref: "bra_acct_a",
            space_ref: None,
            session_ref: Some("brs_a"),
        };
        store
            .conn
            .execute_batch(
                "INSERT INTO continuity_chains
                    (continuity_id, project_id, status, created_at, updated_at)
                 VALUES
                    ('hc:seg-1', 'project-legacy', 'active', 90, 110),
                    ('hc:seg-2', 'project-legacy', 'active', 190, 210);
                 INSERT INTO continuity_bindings
                    (continuity_id, conversation_id, workspace_id, bound_at)
                 VALUES
                    ('hc:seg-1', 'conv-legacy-seg', 'w1', 100),
                    ('hc:seg-2', 'conv-legacy-seg', 'w2', 200);
                 INSERT INTO continuity_turns
                    (continuity_id, conversation_id, message_id, role, text, observed_at)
                 VALUES
                    ('hc:seg-1', 'conv-legacy-seg', 'm1', 'user', 'seg 1', 100),
                    ('hc:seg-2', 'conv-legacy-seg', 'm2', 'user', 'seg 2', 200);",
            )
            .unwrap();

        // Both hc:seg-1 and hc:seg-2 are pure legacy chains with strictly increasing turns:
        // scoped lookup preserves legacy strict time segmentation.
        assert_eq!(
            store
                .continuity_for_conversation_scoped("conv-legacy-seg", Some(scope_a))
                .unwrap(),
            Some("hc:seg-2".to_owned())
        );

        // Overlapping timestamps fail closed as continuity_binding_ambiguous.
        store
            .conn
            .execute(
                "INSERT INTO continuity_turns
                    (continuity_id, conversation_id, message_id, role, text, observed_at)
                 VALUES ('hc:seg-1', 'conv-legacy-seg', 'm3', 'assistant', 'overlap', 200)",
                [],
            )
            .unwrap();
        assert_eq!(
            store
                .continuity_for_conversation_scoped("conv-legacy-seg", Some(scope_a))
                .unwrap_err(),
            "continuity_binding_ambiguous"
        );
    }

    #[test]
    fn continuity_for_conversation_unscoped_fails_closed_across_distinct_accounts_with_non_overlapping_turns()
     {
        let mut store = StateStore::open(":memory:").unwrap();
        let scope_a = ContinuityAccountScope {
            provider: "chatgpt",
            account_ref: "bra_acct_a",
            space_ref: None,
            session_ref: Some("brs_a"),
        };
        let scope_b = ContinuityAccountScope {
            provider: "chatgpt",
            account_ref: "bra_acct_b",
            space_ref: None,
            session_ref: Some("brs_b"),
        };
        store
            .append_continuity_turn_scoped(
                ContinuityTurnInput {
                    continuity_id: "hc:acct-a-seg",
                    conversation_id: "conv-shared-seg",
                    workspace_id: Some("w1"),
                    project_id: Some("g-p-proj1"),
                    title: None,
                    message_id: "msg-a-1",
                    role: "user",
                    text: "account A turn",
                    fingerprint: None,
                    observed_at: 100,
                },
                Some(scope_a),
            )
            .unwrap();
        store
            .append_continuity_turn_scoped(
                ContinuityTurnInput {
                    continuity_id: "hc:acct-b-seg",
                    conversation_id: "conv-shared-seg",
                    workspace_id: Some("w2"),
                    project_id: Some("g-p-proj1"),
                    title: None,
                    message_id: "msg-b-1",
                    role: "user",
                    text: "account B turn",
                    fingerprint: None,
                    observed_at: 200,
                },
                Some(scope_b),
            )
            .unwrap();

        // Unscoped lookup across distinct accounts must fail closed even when turns are
        // non-overlapping and share a project_id.
        assert_eq!(
            store
                .continuity_for_conversation_scoped("conv-shared-seg", None)
                .unwrap_err(),
            "continuity_binding_ambiguous"
        );

        // Same-account two-segment non-overlapping chains still resolve to the newer segment.
        let same_store = StateStore::open(":memory:").unwrap();
        same_store
            .conn
            .execute_batch(
                "INSERT INTO continuity_chains
                    (continuity_id, project_id, status, created_at, updated_at)
                 VALUES
                    ('hc:same-1', 'g-p-proj1', 'active', 90, 110),
                    ('hc:same-2', 'g-p-proj1', 'active', 190, 210);
                 INSERT INTO continuity_bindings
                    (continuity_id, conversation_id, workspace_id, bound_at)
                 VALUES
                    ('hc:same-1', 'conv-same-seg', 'w1', 100),
                    ('hc:same-2', 'conv-same-seg', 'w2', 200);
                 INSERT INTO continuity_turns
                    (continuity_id, conversation_id, message_id, role, text, observed_at, provider, account_ref)
                 VALUES
                    ('hc:same-1', 'conv-same-seg', 'msg-s-1', 'user', 'same account seg 1', 100, 'chatgpt', 'bra_acct_a'),
                    ('hc:same-2', 'conv-same-seg', 'msg-s-2', 'user', 'same account seg 2', 200, 'chatgpt', 'bra_acct_a');",
            )
            .unwrap();
        assert_eq!(
            same_store
                .continuity_for_conversation_scoped("conv-same-seg", None)
                .unwrap(),
            Some("hc:same-2".to_owned())
        );

        // Pure-legacy two-segment non-overlapping chains still resolve to the newer segment.
        let legacy_store = StateStore::open(":memory:").unwrap();
        legacy_store
            .conn
            .execute_batch(
                "INSERT INTO continuity_chains
                    (continuity_id, project_id, status, created_at, updated_at)
                 VALUES
                    ('hc:leg-1', 'g-p-proj1', 'active', 90, 110),
                    ('hc:leg-2', 'g-p-proj1', 'active', 190, 210);
                 INSERT INTO continuity_bindings
                    (continuity_id, conversation_id, workspace_id, bound_at)
                 VALUES
                    ('hc:leg-1', 'conv-leg-seg', 'w1', 100),
                    ('hc:leg-2', 'conv-leg-seg', 'w2', 200);
                 INSERT INTO continuity_turns
                    (continuity_id, conversation_id, message_id, role, text, observed_at)
                 VALUES
                    ('hc:leg-1', 'conv-leg-seg', 'm1', 'user', 'leg 1', 100),
                    ('hc:leg-2', 'conv-leg-seg', 'm2', 'user', 'leg 2', 200);",
            )
            .unwrap();
        assert_eq!(
            legacy_store
                .continuity_for_conversation_scoped("conv-leg-seg", None)
                .unwrap(),
            Some("hc:leg-2".to_owned())
        );
    }

    #[test]
    fn unscoped_append_fails_closed_when_sole_active_chain_is_account_owned() {
        let mut store = StateStore::open(":memory:").unwrap();
        let scope_a = ContinuityAccountScope {
            provider: "chatgpt",
            account_ref: "bra_acct_a",
            space_ref: None,
            session_ref: Some("brs_a"),
        };
        store
            .append_continuity_turn_scoped(
                ContinuityTurnInput {
                    continuity_id: "hc:sole-acct-a",
                    conversation_id: "conv-sole-acct",
                    workspace_id: Some("w1"),
                    project_id: None,
                    title: Some("Account A Sole Chain"),
                    message_id: "m-acct-1",
                    role: "user",
                    text: "owned by A",
                    fingerprint: None,
                    observed_at: 100,
                },
                Some(scope_a),
            )
            .unwrap();

        // Unscoped append with a fresh continuity_id must NOT adopt Account A's sole active chain.
        assert_eq!(
            store
                .append_continuity_turn_scoped(
                    ContinuityTurnInput {
                        continuity_id: "hc:unscoped-fresh",
                        conversation_id: "conv-sole-acct",
                        workspace_id: Some("w1"),
                        project_id: None,
                        title: None,
                        message_id: "m-unscoped-1",
                        role: "user",
                        text: "unscoped write",
                        fingerprint: None,
                        observed_at: 200,
                    },
                    None,
                )
                .unwrap_err(),
            "continuity_account_scope_unavailable"
        );
        // Unscoped append targeting Account A's continuity_id directly also fails closed.
        assert_eq!(
            store
                .append_continuity_turn_scoped(
                    ContinuityTurnInput {
                        continuity_id: "hc:sole-acct-a",
                        conversation_id: "conv-sole-acct",
                        workspace_id: Some("w1"),
                        project_id: None,
                        title: None,
                        message_id: "m-unscoped-2",
                        role: "user",
                        text: "unscoped hijack",
                        fingerprint: None,
                        observed_at: 201,
                    },
                    None,
                )
                .unwrap_err(),
            "continuity_account_scope_unavailable"
        );
        let resumed = store
            .continuity_resume_scoped("hc:sole-acct-a", 16, Some(scope_a))
            .unwrap()
            .unwrap();
        assert_eq!(resumed.turns.len(), 1);

        // Pure-legacy sole active chain still canonicalizes cleanly when unscoped.
        store
            .append_continuity_turn_scoped(
                ContinuityTurnInput {
                    continuity_id: "hc:pure-legacy-sole",
                    conversation_id: "conv-pure-legacy",
                    workspace_id: Some("w-leg"),
                    project_id: None,
                    title: None,
                    message_id: "m-leg-1",
                    role: "user",
                    text: "legacy 1",
                    fingerprint: None,
                    observed_at: 100,
                },
                None,
            )
            .unwrap();
        let (_, owner) = store
            .append_continuity_turn_scoped(
                ContinuityTurnInput {
                    continuity_id: "hc:pure-legacy-new",
                    conversation_id: "conv-pure-legacy",
                    workspace_id: Some("w-leg"),
                    project_id: None,
                    title: None,
                    message_id: "m-leg-2",
                    role: "user",
                    text: "legacy 2",
                    fingerprint: None,
                    observed_at: 110,
                },
                None,
            )
            .unwrap();
        assert_eq!(owner, "hc:pure-legacy-sole");
    }

    /// user can see a stalled continuity journal | Given a state database with a
    /// journaled turn | When doctor probes it read-only | Then the probe reports
    /// the last write time and counts, and a missing database stays absent
    /// instead of being created.
    #[test]
    fn continuity_journal_probe_reports_last_write_without_mutating_state() {
        let state_db_dir = temp_dir();
        let mut store = StateStore::open_in_dir(&state_db_dir, "state").unwrap();
        store
            .append_continuity_turn(ContinuityTurnInput {
                continuity_id: "hc:probe",
                conversation_id: "conv-probe",
                workspace_id: Some("w1"),
                project_id: None,
                title: None,
                message_id: "m1",
                role: "user",
                text: "doctor 需要看到 journal 的最后写入时间",
                fingerprint: None,
                observed_at: 1_700_000_123_456,
            })
            .unwrap();
        let state_db_path = state_db_dir.join("state.db");
        let probe = probe_continuity_journal(&state_db_path)
            .unwrap()
            .expect("existing database is probed");
        assert_eq!(probe.last_turn_at, Some(1_700_000_123_456));
        assert_eq!(probe.last_binding_at, Some(1_700_000_123_456));
        assert_eq!(probe.turn_count, 1);
        assert_eq!(probe.chain_count, 1);
        drop(store);

        let missing = probe_continuity_journal(&state_db_dir.join("absent.db")).unwrap();
        assert!(missing.is_none());
        assert!(
            !state_db_dir.join("absent.db").exists(),
            "doctor must never create a state database"
        );
        std::fs::remove_dir_all(state_db_dir).ok();
    }

    #[test]
    fn continuity_search_filters_identity_and_returns_bounded_confirmation_evidence() {
        let mut store = StateStore::open(":memory:").unwrap();
        let rows = [
            (
                "hc:alpha",
                "conv-a",
                "w19",
                "project-a",
                "Alpha release work",
                "msg-a-user",
                "user",
                "continue the v0.4.2 release qualification and continuity search",
                100,
            ),
            (
                "hc:alpha",
                "conv-a",
                "w19",
                "project-a",
                "Alpha release work",
                "msg-a-assistant",
                "assistant",
                "release gate is green; continuity search still needs confirmation coverage",
                101,
            ),
            (
                "hc:beta",
                "conv-b",
                "w20",
                "project-b",
                "Beta provider work",
                "msg-b-user",
                "user",
                "continue provider migration",
                200,
            ),
        ];
        for (
            continuity_id,
            conversation_id,
            workspace_id,
            project_id,
            title,
            message_id,
            role,
            text,
            observed_at,
        ) in rows
        {
            store
                .append_continuity_turn(ContinuityTurnInput {
                    continuity_id,
                    conversation_id,
                    workspace_id: Some(workspace_id),
                    project_id: Some(project_id),
                    title: Some(title),
                    message_id,
                    role,
                    text,
                    fingerprint: None,
                    observed_at,
                })
                .unwrap();
        }

        let by_workspace = store
            .continuity_search(ContinuitySearchInput {
                workspace_id: Some("w19"),
                limit: 5,
                ..ContinuitySearchInput::default()
            })
            .unwrap();
        assert_eq!(by_workspace.len(), 1);
        assert_eq!(by_workspace[0].continuity_id, "hc:alpha");
        assert_eq!(by_workspace[0].workspace_ids, vec!["w19"]);
        assert!(
            by_workspace[0]
                .recent_user_excerpt
                .as_deref()
                .unwrap()
                .contains("continuity search")
        );
        assert!(
            by_workspace[0]
                .recent_assistant_excerpt
                .as_deref()
                .unwrap()
                .contains("confirmation coverage")
        );

        let by_project = store
            .continuity_search(ContinuitySearchInput {
                project_id: Some("project-a"),
                limit: 5,
                ..ContinuitySearchInput::default()
            })
            .unwrap();
        assert_eq!(by_project.len(), 1);
        assert_eq!(by_project[0].continuity_id, "hc:alpha");

        let by_conversation = store
            .continuity_search(ContinuitySearchInput {
                conversation_id: Some("conv-b"),
                limit: 5,
                ..ContinuitySearchInput::default()
            })
            .unwrap();
        assert_eq!(by_conversation.len(), 1);
        assert_eq!(by_conversation[0].continuity_id, "hc:beta");

        let by_text = store
            .continuity_search(ContinuitySearchInput {
                query: Some("qualification"),
                limit: 5,
                ..ContinuitySearchInput::default()
            })
            .unwrap();
        assert_eq!(by_text.len(), 1);
        assert_eq!(by_text[0].continuity_id, "hc:alpha");

        let all = store
            .continuity_search(ContinuitySearchInput {
                limit: 5,
                ..ContinuitySearchInput::default()
            })
            .unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].continuity_id, "hc:beta");
        assert_eq!(all[1].continuity_id, "hc:alpha");

        let long = "x".repeat(300);
        assert_eq!(bounded_continuity_excerpt(&long).chars().count(), 241);
    }

    #[test]
    fn schema_v5_migrates_through_work_memory_v6_to_latest_without_losing_continuity() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        for migration in MIGRATIONS.iter().take(5) {
            conn.execute_batch(migration).unwrap();
        }
        conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, '5')",
            [META_SCHEMA_VERSION],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO continuity_chains(
                continuity_id, title, project_id, status, created_at, updated_at
             ) VALUES ('hc:legacy', 'Legacy', 'project-old', 'active', 10, 11)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO continuity_turns(
                continuity_id, conversation_id, message_id, role, text, fingerprint, observed_at
             ) VALUES ('hc:legacy', 'conv-old', 'msg-old', 'user', 'legacy continuity survives', NULL, 11)",
            [],
        )
        .unwrap();
        drop(conn);

        let mut store = StateStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        let legacy = store.continuity_resume("hc:legacy", 8).unwrap().unwrap();
        assert_eq!(legacy.turns.len(), 1);
        assert_eq!(legacy.turns[0].text, "legacy continuity survives");
        let indexed: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM continuity_memory_fts
                 WHERE continuity_id = 'hc:legacy' AND source_id = 'msg-old'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(indexed, 1);
        store
            .append_continuity_turn(ContinuityTurnInput {
                continuity_id: "hc:legacy",
                conversation_id: "conv-old",
                workspace_id: None,
                project_id: Some("project-old"),
                title: None,
                message_id: "msg-after-v6",
                role: "assistant",
                text: "post migration continuity remains searchable",
                fingerprint: None,
                observed_at: 12,
            })
            .unwrap();
        store
            .bind_work_memory(WorkMemoryBindingInput {
                continuity_id: "hc:legacy",
                project_ref: "project:legacy",
                repo_id: "github.com/whshang/herdr-mcp",
                work_chain_id: "wc_dddddddddddddddddddddddddddddddd",
                provider: "chatgpt",
                account_ref: None,
                space_ref: None,
                session_ref: "legacy-session",
                bound_at: 13,
            })
            .unwrap();
        let hits = store
            .work_memory_search(
                "project:legacy",
                "github.com/whshang/herdr-mcp",
                "wc_dddddddddddddddddddddddddddddddd",
                "post migration searchable",
                5,
            )
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].source_id, "msg-after-v6");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn work_memory_is_provider_qualified_checkpointed_and_partition_searchable() {
        let mut store = StateStore::open(":memory:").unwrap();
        store
            .bind_work_memory(WorkMemoryBindingInput {
                continuity_id: "wm:alpha",
                project_ref: "project:herdr-mcp",
                repo_id: "github.com/whshang/herdr-mcp",
                work_chain_id: "wc_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                provider: "chatgpt",
                account_ref: Some("account-a"),
                space_ref: Some("project-space"),
                session_ref: "shared-session",
                bound_at: 100,
            })
            .unwrap();
        store
            .bind_work_memory(WorkMemoryBindingInput {
                continuity_id: "wm:alpha",
                project_ref: "project:herdr-mcp",
                repo_id: "github.com/whshang/herdr-mcp",
                work_chain_id: "wc_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                provider: "gemini",
                account_ref: Some("account-b"),
                space_ref: Some("project-space"),
                session_ref: "shared-session",
                bound_at: 101,
            })
            .unwrap();

        let empty_resume = store
            .work_memory_resume_by_partition(
                "project:herdr-mcp",
                "github.com/whshang/herdr-mcp",
                "wc_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                32,
            )
            .unwrap()
            .unwrap();
        assert_eq!(empty_resume.checkpoint_revision, 0);
        assert!(empty_resume.checkpoint.is_none());
        assert!(empty_resume.turns.is_empty());
        assert!(empty_resume.evidence.is_empty());

        let partition_conflict = store
            .bind_work_memory(WorkMemoryBindingInput {
                continuity_id: "wm:alpha-alias",
                project_ref: "project:herdr-mcp",
                repo_id: "github.com/whshang/herdr-mcp",
                work_chain_id: "wc_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                provider: "chatgpt",
                account_ref: Some("account-a"),
                space_ref: Some("project-space"),
                session_ref: "alias-session",
                bound_at: 102,
            })
            .unwrap_err();
        assert_eq!(partition_conflict, "work_memory_partition_already_bound");
        let chatgpt_turn = store
            .append_work_memory_turn(WorkMemoryTurnInput {
                continuity_id: "wm:alpha",
                provider: "chatgpt",
                account_ref: Some("account-a"),
                space_ref: Some("project-space"),
                session_ref: "shared-session",
                provider_message_ref: "same-message-id",
                role: "user",
                text: "implement alpha2 work memory",
                fingerprint: None,
                observed_at: 110,
            })
            .unwrap();
        assert!(chatgpt_turn.inserted);
        let gemini_turn = store
            .append_work_memory_turn(WorkMemoryTurnInput {
                continuity_id: "wm:alpha",
                provider: "gemini",
                account_ref: Some("account-b"),
                space_ref: Some("project-space"),
                session_ref: "shared-session",
                provider_message_ref: "same-message-id",
                role: "assistant",
                text: "gemini resumes the same work chain",
                fingerprint: None,
                observed_at: 111,
            })
            .unwrap();
        assert!(gemini_turn.inserted);
        assert_ne!(chatgpt_turn.message_id, gemini_turn.message_id);
        let evidence = store
            .append_work_memory_evidence(WorkMemoryEvidenceInput {
                continuity_id: "wm:alpha",
                kind: "result",
                content: "alpha2 portable-evidence-keyword result",
                provider: Some("gemini"),
                account_ref: Some("account-b"),
                space_ref: Some("project-space"),
                session_ref: Some("shared-session"),
                portable_source: Some(WorkMemoryPortableSourceInput {
                    repo_id: "github.com/whshang/herdr-mcp",
                    commit_sha: "0123456789abcdef0123456789abcdef01234567",
                    repo_relative_path: "crates/herdr-mcp/src/state_store.rs",
                    line_start: Some(1),
                    line_end: Some(10),
                }),
                created_at: 112,
            })
            .unwrap();
        assert!(evidence.evidence_id.starts_with("ev_"));
        assert_eq!(evidence.sha256.len(), 64);
        assert!(evidence.portable_ref.is_some());

        for source in [
            WorkMemoryPortableSourceInput {
                repo_id: "github.com/whshang/herdr-mcp",
                commit_sha: "e9281b4",
                repo_relative_path: "crates/herdr-mcp/src/state_store.rs",
                line_start: None,
                line_end: None,
            },
            WorkMemoryPortableSourceInput {
                repo_id: "github.com/whshang/herdr-mcp",
                commit_sha: "0123456789abcdef0123456789abcdef01234567",
                repo_relative_path: "/Users/example/private",
                line_start: None,
                line_end: None,
            },
            WorkMemoryPortableSourceInput {
                repo_id: "github.com/whshang/herdr-mcp",
                commit_sha: "0123456789abcdef0123456789abcdef01234567",
                repo_relative_path: "https://example.invalid/source",
                line_start: None,
                line_end: None,
            },
        ] {
            assert!(
                store
                    .append_work_memory_evidence(WorkMemoryEvidenceInput {
                        continuity_id: "wm:alpha",
                        kind: "result",
                        content: "must not become portable",
                        provider: None,
                        account_ref: None,
                        space_ref: None,
                        session_ref: None,
                        portable_source: Some(source),
                        created_at: 113,
                    })
                    .is_err()
            );
        }

        let ungrounded = store
            .put_work_memory_checkpoint(WorkMemoryCheckpointInput {
                continuity_id: "wm:alpha",
                expected_checkpoint_revision: 0,
                summary: "Ungrounded",
                checkpoint_json: r#"{"goal":"invalid"}"#,
                through_message_id: None,
                through_evidence_id: None,
                created_at: 119,
            })
            .unwrap_err();
        assert_eq!(ungrounded, "work_memory_checkpoint_invalid");

        let checkpoint = store
            .put_work_memory_checkpoint(WorkMemoryCheckpointInput {
                continuity_id: "wm:alpha",
                expected_checkpoint_revision: 0,
                summary: "Alpha2 checkpoint",
                checkpoint_json: r#"{"goal":"ship alpha2","planner":"chatgpt"}"#,
                through_message_id: Some(&gemini_turn.message_id),
                through_evidence_id: Some(&evidence.evidence_id),
                created_at: 120,
            })
            .unwrap();
        assert_eq!(checkpoint.revision, 1);
        let conflict = store
            .put_work_memory_checkpoint(WorkMemoryCheckpointInput {
                continuity_id: "wm:alpha",
                expected_checkpoint_revision: 0,
                summary: "stale",
                checkpoint_json: r#"{"stale":true}"#,
                through_message_id: Some(&gemini_turn.message_id),
                through_evidence_id: Some(&evidence.evidence_id),
                created_at: 121,
            })
            .unwrap_err();
        assert_eq!(conflict, "work_memory_checkpoint_revision_conflict:1");

        let resume = store
            .work_memory_resume_by_partition(
                "project:herdr-mcp",
                "github.com/whshang/herdr-mcp",
                "wc_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                32,
            )
            .unwrap()
            .unwrap();
        assert_eq!(resume.project_ref, "project:herdr-mcp");
        assert_eq!(resume.repo_id, "github.com/whshang/herdr-mcp");
        assert_eq!(resume.work_chain_id, "wc_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(resume.checkpoint_revision, 1);
        assert_eq!(resume.checkpoint.as_ref().unwrap().revision, 1);
        assert_eq!(resume.turns.len(), 2);
        assert_eq!(resume.turns[0].provider, "chatgpt");
        assert_eq!(resume.turns[1].provider, "gemini");
        assert_eq!(resume.evidence.len(), 1);
        assert_eq!(
            resume.evidence_refs,
            vec![evidence.portable_ref.clone().unwrap()]
        );

        store
            .bind_work_memory(WorkMemoryBindingInput {
                continuity_id: "wm:beta",
                project_ref: "project:herdr-mcp",
                repo_id: "github.com/whshang/herdr-mcp",
                work_chain_id: "wc_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                provider: "chatgpt",
                account_ref: Some("account-a"),
                space_ref: Some("project-space"),
                session_ref: "beta-session",
                bound_at: 200,
            })
            .unwrap();
        store
            .append_work_memory_evidence(WorkMemoryEvidenceInput {
                continuity_id: "wm:beta",
                kind: "result",
                content: "alpha2 portable-evidence-keyword belongs to beta",
                provider: None,
                account_ref: None,
                space_ref: None,
                session_ref: None,
                portable_source: None,
                created_at: 201,
            })
            .unwrap();

        let ranked_evidence = store
            .append_work_memory_evidence(WorkMemoryEvidenceInput {
                continuity_id: "wm:alpha",
                kind: "result",
                content: "alpha2 portable-evidence-keyword result result result result result result",
                provider: None,
                account_ref: None,
                space_ref: None,
                session_ref: None,
                portable_source: None,
                created_at: 202,
            })
            .unwrap();

        let hits = store
            .work_memory_search(
                "project:herdr-mcp",
                "github.com/whshang/herdr-mcp",
                "wc_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "portable-evidence-keyword result",
                10,
            )
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].source_kind, "evidence");
        assert_eq!(hits[0].source_id, ranked_evidence.evidence_id);
    }

    #[cfg(unix)]
    #[test]
    fn open_in_dir_tightens_existing_dir_and_rejects_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let store = StateStore::open_in_dir(&dir, "state.db").unwrap();
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        drop(store);

        let real = dir.join("real.sqlite");
        std::fs::write(&real, b"").unwrap();
        let link = dir.join("linked.sqlite");
        symlink(&real, &link).unwrap();
        let error = StateStore::open(&link).unwrap_err();
        assert!(error.contains("symlink"));

        let real_dir = temp_dir();
        std::fs::create_dir_all(&real_dir).unwrap();
        let linked_dir = temp_dir();
        symlink(&real_dir, &linked_dir).unwrap();
        let error = StateStore::open_in_dir(&linked_dir, "state.db").unwrap_err();
        assert!(error.contains("symlink"));

        std::fs::remove_file(&linked_dir).ok();
        std::fs::remove_dir_all(&real_dir).ok();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn closed_exec_sessions_query_settled_records() {
        let store = StateStore::open(":memory:").unwrap();
        store
            .record_exec_running("es_running", 100, Some(100), 1000)
            .unwrap();
        store
            .record_exec_running("es_closed_a", 101, Some(101), 1100)
            .unwrap();
        store
            .settle_exec_session("es_closed_a", "closed", Some(1150), Some(0), None, 5000)
            .unwrap();
        store
            .record_exec_running("es_closed_b", 102, Some(102), 1200)
            .unwrap();
        store
            .settle_exec_session(
                "es_closed_b",
                "closed",
                Some(1250),
                Some(1),
                Some("SIGTERM"),
                2000,
            )
            .unwrap();

        let single = store
            .get_closed_exec_session("es_closed_a")
            .unwrap()
            .unwrap();
        assert_eq!(single.session_id, "es_closed_a");
        assert_eq!(single.started_at_ms, 1100);
        assert_eq!(single.ended_at_ms, Some(1150));
        assert_eq!(single.exit_code, Some(0));
        assert_eq!(single.signal, None);
        assert_eq!(single.expires_at_ms, Some(5000));

        assert!(
            store
                .get_closed_exec_session("es_running")
                .unwrap()
                .is_none()
        );

        store
            .record_exec_running("es_tie_alpha", 103, Some(103), 1280)
            .unwrap();
        store
            .settle_exec_session("es_tie_alpha", "closed", Some(1300), Some(0), None, 2000)
            .unwrap();
        // Same start/end timestamps as es_tie_alpha: only the session_id tie-break
        // may decide the order, and LIFO insertion must not leak into the result.
        store
            .record_exec_running("es_tie_beta", 104, Some(104), 1280)
            .unwrap();
        store
            .settle_exec_session("es_tie_beta", "closed", Some(1300), Some(0), None, 2000)
            .unwrap();

        // At t=1500 every closed session is unexpired, and the most recently
        // completed session comes first so a bounded loader keeps a hot set.
        // Equal timestamps fall back to started_at then session_id, descending.
        let unexpired = store.closed_exec_sessions(1500, 10).unwrap();
        assert_eq!(unexpired.len(), 4);
        assert_eq!(unexpired[0].session_id, "es_tie_beta");
        assert_eq!(unexpired[1].session_id, "es_tie_alpha");
        assert_eq!(unexpired[2].session_id, "es_closed_b");
        assert_eq!(unexpired[3].session_id, "es_closed_a");

        // The limit keeps the same newest-first prefix, never an arbitrary slice.
        let limited = store.closed_exec_sessions(1500, 2).unwrap();
        assert_eq!(limited.len(), 2);
        assert_eq!(limited[0].session_id, "es_tie_beta");
        assert_eq!(limited[1].session_id, "es_tie_alpha");

        // At t=3000, es_closed_b and both tie sessions (expires_at=2000) are filtered out
        let filtered = store.closed_exec_sessions(3000, 10).unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].session_id, "es_closed_a");
    }

    #[test]
    fn schema_v5_upgrades_through_latest_without_losing_continuity() {
        let path = temp_db_path();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
                .unwrap();
            for migration in MIGRATIONS.iter().take(5) {
                conn.execute_batch(migration).unwrap();
            }
            conn.execute(
                "INSERT INTO meta (key, value) VALUES (?1, '5')",
                [META_SCHEMA_VERSION],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO continuity_chains(
                    continuity_id, title, project_id, status, created_at, updated_at
                 ) VALUES ('wm:pre-v6', 'pre-v6', 'project-v5', 'active', 1, 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO continuity_turns(
                    continuity_id, conversation_id, message_id, role, text, observed_at
                 ) VALUES ('wm:pre-v6', 'conversation-v5', 'message-v5', 'user', 'persist-v5', 2)",
                [],
            )
            .unwrap();
        }

        let store = StateStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(
            store
                .scalar_i64(
                    "SELECT COUNT(*) FROM continuity_chains WHERE continuity_id = 'wm:pre-v6'"
                )
                .unwrap(),
            Some(1)
        );
        assert_eq!(
            store
                .scalar_text(
                    "SELECT text FROM continuity_turns WHERE continuity_id = 'wm:pre-v6' AND message_id = 'message-v5'"
                )
                .unwrap()
                .as_deref(),
            Some("persist-v5")
        );
        let tables = store.table_names().unwrap();
        for table in [
            "continuity_evidence",
            "browser_endpoints",
            "browser_provider_state",
            "browser_resources",
            "browser_dispatches",
        ] {
            assert!(tables.contains(&table.to_owned()), "missing {table}");
        }
        assert!(!tables.contains(&"browser_delivery_events".to_owned()));
        drop(store);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn schema_v6_upgrades_through_browser_registry_without_losing_continuity() {
        let path = temp_db_path();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
                .unwrap();
            for migration in MIGRATIONS.iter().take(6) {
                conn.execute_batch(migration).unwrap();
            }
            conn.execute(
                "INSERT INTO meta (key, value) VALUES (?1, '6')",
                [META_SCHEMA_VERSION],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO continuity_chains(
                    continuity_id, title, status, created_at, updated_at,
                    project_ref, repo_id, work_chain_id
                 ) VALUES (
                    'wm:pre-v7', 'pre-v7', 'active', 1, 1,
                    'project:browser', 'git.example.com/team/repo',
                    'wc_0123456789abcdef0123456789abcdef'
                 )",
                [],
            )
            .unwrap();
        }

        let store = StateStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(
            store
                .scalar_i64(
                    "SELECT COUNT(*) FROM continuity_chains WHERE continuity_id = 'wm:pre-v7'"
                )
                .unwrap(),
            Some(1)
        );
        let tables = store.table_names().unwrap();
        for table in [
            "browser_endpoints",
            "browser_provider_state",
            "browser_resources",
            "browser_resource_locators",
            "browser_session_reservations",
            "browser_dispatches",
        ] {
            assert!(tables.contains(&table.to_owned()), "missing {table}");
        }
        drop(store);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn schema_v15_migrates_gates_and_refuses_pre_gate_binary_reopen() {
        let path = temp_db_path();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
                .unwrap();
            for migration in MIGRATIONS.iter().take(15) {
                conn.execute_batch(migration).unwrap();
            }
            conn.execute(
                "INSERT INTO meta (key, value) VALUES (?1, '15')",
                [META_SCHEMA_VERSION],
            )
            .unwrap();
            conn.execute("INSERT INTO operations (op_id, kind, phase, state, result_json, created_at, updated_at) VALUES ('pre-gate-task', 'herdr_prompt_task', 'active', 'running', '{}', 1, 1)", []).unwrap();
            assert!(
                !list_names(
                    &conn,
                    "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name",
                )
                .unwrap()
                .contains(&"browser_session_archive_intents".to_owned())
            );
        }

        let store = StateStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(
            store
                .operation_ledger("pre-gate-task")
                .unwrap()
                .unwrap()
                .state
                .as_deref(),
            Some("running")
        );

        assert!(
            store
                .table_names()
                .unwrap()
                .contains(&"browser_session_archive_intents".to_owned())
        );
        assert!(
            store
                .table_names()
                .unwrap()
                .contains(&"task_decision_gates".to_owned())
        );
        drop(store);

        // An old reader would ignore blocking gates. Rollback must fail closed
        // and use a pre-migration backup rather than silently bypass a gate.
        let old_binary_conn = open_connection(Some(&path)).unwrap();
        let error = migrate_to(&old_binary_conn, 15, &MIGRATIONS[..15]).unwrap_err();
        assert!(error.to_string().contains("newer"), "{error}");
        drop(old_binary_conn);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn schema_v7_upgrades_through_v11_and_preserves_browser_registry() {
        let path = temp_db_path();
        let endpoint_ref;
        let session_ref;
        let tables_before;
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
                .unwrap();
            for migration in MIGRATIONS.iter().take(7) {
                conn.execute_batch(migration).unwrap();
            }
            conn.execute(
                "INSERT INTO meta (key, value) VALUES (?1, '7')",
                [META_SCHEMA_VERSION],
            )
            .unwrap();
            endpoint_ref =
                browser_opaque_ref("bep_", &["browser-endpoint-v1", "device-v7", "profile-v7"]);
            session_ref = browser_opaque_ref(
                "br_",
                &[
                    "browser-resource-v1",
                    &endpoint_ref,
                    "chatgpt",
                    "session",
                    "",
                    "native-v7",
                ],
            );
            conn.execute(
                "INSERT INTO browser_endpoints(
                    endpoint_ref, device_id, browser_family, extension_version,
                    first_observed_at, last_observed_at
                 ) VALUES (?1, 'device-v7', 'chrome', '0.1.90', 1, 1)",
                [&endpoint_ref],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO browser_provider_state(
                    endpoint_ref, provider, adapter_protocol_version,
                    observation_generation, capabilities_json, observed_at
                 ) VALUES (?1, 'chatgpt', 1, 7, '{\"operations\":[]}', 1)",
                [&endpoint_ref],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO browser_resources(
                    resource_ref, endpoint_ref, provider, kind, parent_ref,
                    native_identity_sha256, observation_generation,
                    first_observed_at, last_observed_at
                 ) VALUES (?1, ?2, 'chatgpt', 'session', '', ?3, 7, 1, 1)",
                params![session_ref, endpoint_ref, sha256_text("native-v7")],
            )
            .unwrap();
            tables_before = list_names(
                &conn,
                "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name",
            )
            .unwrap();
        }

        let store = StateStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert!(store.browser_endpoint(&endpoint_ref).unwrap().is_some());
        assert!(store.browser_resource(&session_ref).unwrap().is_some());
        let tables_after = store.table_names().unwrap();
        let new_tables = tables_after
            .iter()
            .filter(|table| !tables_before.contains(table))
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(
            new_tables,
            vec![
                "agent_tasks",
                "browser_caller_sessions",
                "browser_cross_device_caller_sessions",
                "browser_dispatches",
                "browser_resource_locators",
                "browser_session_archive_intents",
                "browser_session_reservations",
                "browser_source_turns",
                "mutation_leases",
                "task_decision_gates",
                "work_events",
                "work_state"
            ]
        );
        assert!(!tables_after.contains(&"browser_delivery_events".to_owned()));
        drop(store);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn schema_v8_upgrades_through_latest_without_losing_browser_registry() {
        let path = temp_db_path();
        let endpoint_ref;
        let session_ref;
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
                .unwrap();
            for migration in MIGRATIONS.iter().take(8) {
                conn.execute_batch(migration).unwrap();
            }
            conn.execute(
                "INSERT INTO meta (key, value) VALUES (?1, '8')",
                [META_SCHEMA_VERSION],
            )
            .unwrap();
            endpoint_ref =
                browser_opaque_ref("bep_", &["browser-endpoint-v1", "device-v8", "profile-v8"]);
            session_ref = browser_opaque_ref(
                "br_",
                &[
                    "browser-resource-v1",
                    &endpoint_ref,
                    "chatgpt",
                    "session",
                    "",
                    "native-v8",
                ],
            );
            conn.execute(
                "INSERT INTO browser_endpoints(
                    endpoint_ref, device_id, browser_family, extension_version,
                    first_observed_at, last_observed_at
                 ) VALUES (?1, 'device-v8', 'chrome', '0.1.90', 1, 1)",
                [&endpoint_ref],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO browser_provider_state(
                    endpoint_ref, provider, adapter_protocol_version,
                    observation_generation, capabilities_json, observed_at
                 ) VALUES (?1, 'chatgpt', 1, 8, '{\"operations\":[]}', 1)",
                [&endpoint_ref],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO browser_resources(
                    resource_ref, endpoint_ref, provider, kind, parent_ref,
                    native_identity_sha256, observation_generation,
                    first_observed_at, last_observed_at
                 ) VALUES (?1, ?2, 'chatgpt', 'session', '', ?3, 8, 1, 1)",
                params![session_ref, endpoint_ref, sha256_text("native-v8")],
            )
            .unwrap();
        }

        let store = StateStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert!(store.browser_endpoint(&endpoint_ref).unwrap().is_some());
        assert!(store.browser_resource(&session_ref).unwrap().is_some());
        let tables = store.table_names().unwrap();
        assert!(tables.contains(&"browser_resource_locators".to_owned()));
        assert!(tables.contains(&"browser_session_reservations".to_owned()));
        assert!(tables.contains(&"browser_dispatches".to_owned()));
        assert_eq!(
            store
                .scalar_i64(
                    "SELECT COUNT(*) FROM pragma_table_info('browser_dispatches') WHERE name = 'parent_dispatch_id'",
                )
                .unwrap(),
            Some(1)
        );
        assert_eq!(
            store
                .scalar_i64(
                    "SELECT COUNT(*) FROM pragma_table_info('browser_dispatches') WHERE name IN ('accepted_user_message_ref', 'result_assistant_message_ref', 'result_turn_message_id', 'result_evidence_id', 'result_settled_at')",
                )
                .unwrap(),
            Some(5)
        );
        assert_eq!(
            store
                .scalar_i64(
                    "SELECT COUNT(*) FROM pragma_table_info('browser_session_reservations') WHERE name IN ('request_digest', 'delivery_state', 'accepted_user_message_ref')",
                )
                .unwrap(),
            Some(3)
        );
        drop(store);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn schema_v11_upgrades_to_v12_with_result_settlement_columns() {
        let path = temp_db_path();
        let dispatch_id;
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
                .unwrap();
            for migration in MIGRATIONS.iter().take(11) {
                conn.execute_batch(migration).unwrap();
            }
            conn.execute(
                "INSERT INTO meta (key, value) VALUES (?1, '11')",
                [META_SCHEMA_VERSION],
            )
            .unwrap();
            dispatch_id = browser_opaque_ref(
                "bd_",
                &[
                    "browser-dispatch-v1",
                    "bep_v11",
                    "chatgpt",
                    "browser_dispatch.submit",
                    "v11-key",
                ],
            );
            // A pre-v12 dispatch row is migrated in place and keeps NULL result
            // columns until a real settlement writes them.
            conn.execute(
                "INSERT INTO browser_endpoints(
                    endpoint_ref, device_id, browser_family, extension_version,
                    first_observed_at, last_observed_at
                 ) VALUES ('bep_v11', 'device-v11', 'chrome', '0.1.91', 1, 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO browser_provider_state(
                    endpoint_ref, provider, adapter_protocol_version,
                    observation_generation, capabilities_json, observed_at
                 ) VALUES ('bep_v11', 'chatgpt', 1, 7, '{\"operations\":[]}', 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO browser_resources(
                    resource_ref, endpoint_ref, provider, kind, parent_ref,
                    native_identity_sha256, observation_generation,
                    first_observed_at, last_observed_at
                 ) VALUES ('br_v11', 'bep_v11', 'chatgpt', 'session', '', 'sha-v11', 7, 1, 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO browser_dispatches(
                    dispatch_id, endpoint_ref, provider, operation, target_session_ref,
                    request_digest, message_digest, required_apps_json, expected_generation,
                    idempotency_key_digest, delivery_state, created_at, updated_at
                 ) VALUES (?1, 'bep_v11', 'chatgpt', 'browser_dispatch.submit', 'br_v11',
                    'req-v11', 'msg-v11', '[]', 7, 'v11-key', 'uncertain', 1, 1)",
                [&dispatch_id],
            )
            .unwrap();
        }

        let store = StateStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        let migrated = store.browser_dispatch(&dispatch_id).unwrap().unwrap();
        assert_eq!(migrated.delivery_state, BrowserDeliveryState::Uncertain);
        assert!(migrated.accepted_user_message_ref.is_none());
        assert!(migrated.result_assistant_message_ref.is_none());
        assert!(migrated.result_turn_message_id.is_none());
        assert!(migrated.result_evidence_id.is_none());
        assert!(migrated.result_settled_at.is_none());
        assert_eq!(
            store
                .scalar_i64(
                    "SELECT COUNT(*) FROM pragma_table_info('browser_session_reservations') WHERE name = 'accepted_user_message_ref'",
                )
                .unwrap(),
            Some(1)
        );
        drop(store);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn schema_v13_upgrades_to_v14_with_source_turn_table() {
        let path = temp_db_path();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
                .unwrap();
            for migration in MIGRATIONS.iter().take(13) {
                conn.execute_batch(migration).unwrap();
            }
            conn.execute(
                "INSERT INTO meta (key, value) VALUES (?1, '13')",
                [META_SCHEMA_VERSION],
            )
            .unwrap();
        }
        let store = StateStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(
            store
                .scalar_i64("SELECT COUNT(*) FROM pragma_table_info('browser_source_turns')")
                .unwrap(),
            Some(5)
        );
        for column in [
            "session_ref",
            "expected_generation",
            "user_text_sha256",
            "observed_at",
            "canonical_user_text_sha256",
        ] {
            assert_eq!(
                store
                    .scalar_i64(&format!(
                        "SELECT COUNT(*) FROM pragma_table_info('browser_source_turns') WHERE name = '{column}'"
                    ))
                    .unwrap(),
                Some(1),
                "missing browser_source_turns column {column}"
            );
        }
        assert_eq!(
            store
                .scalar_i64(
                    "SELECT COUNT(*) FROM pragma_table_info('browser_source_turns') \
                     WHERE name IN ('user_text', 'text', 'message')",
                )
                .unwrap(),
            Some(0),
            "durable source turns must store only the user-text digest"
        );
        drop(store);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn schema_v14_upgrades_to_v15_with_hashed_caller_session_bindings() {
        let path = temp_db_path();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
                .unwrap();
            for migration in MIGRATIONS.iter().take(14) {
                conn.execute_batch(migration).unwrap();
            }
            conn.execute(
                "INSERT INTO meta (key, value) VALUES (?1, '14')",
                [META_SCHEMA_VERSION],
            )
            .unwrap();
        }
        let store = StateStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(
            store
                .scalar_i64("SELECT COUNT(*) FROM pragma_table_info('browser_caller_sessions')")
                .unwrap(),
            Some(6)
        );
        assert_eq!(
            store
                .scalar_i64(
                    "SELECT COUNT(*) FROM pragma_table_info('browser_caller_sessions') \
                     WHERE name IN ('caller_session', 'opaque_session_id', 'native_identity')",
                )
                .unwrap(),
            Some(0),
            "raw host conversation/session identities must not be persisted"
        );
        drop(store);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn browser_caller_session_binding_is_hashed_durable_and_never_retargets() {
        const DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        const PROFILE: &str = "caller-session-profile-seed";
        const PRINCIPAL: &str = "connector:conn_current_chat_test";
        const OPAQUE_SESSION: &str = "opaque-openai-session-abc123";
        let path = temp_db_path();
        let session_ref;
        let other_session_ref;
        {
            let mut store = StateStore::open(&path).unwrap();
            let endpoint = store
                .register_browser_endpoint(BrowserEndpointRegistrationInput {
                    device_id: DEVICE,
                    profile_seed: PROFILE,
                    browser_family: "chrome",
                    extension_version: "0.1.92",
                    observed_at: 10,
                })
                .unwrap();
            store
                .observe_browser_provider(BrowserProviderObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    adapter_protocol_version: 1,
                    observation_generation: 7,
                    capabilities_json: r#"{"operations":["session.archive"]}"#,
                    observed_at: 11,
                })
                .unwrap();
            let account = store
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "account",
                    parent_ref: None,
                    native_identity: "account-current-chat-test",
                    display_label: None,
                    observation_generation: 7,
                    observed_at: 12,
                })
                .unwrap();
            let session = store
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&account.resource_ref),
                    native_identity: "native-conversation-a",
                    display_label: None,
                    observation_generation: 7,
                    observed_at: 13,
                })
                .unwrap();
            let other = store
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&account.resource_ref),
                    native_identity: "native-conversation-b",
                    display_label: None,
                    observation_generation: 7,
                    observed_at: 14,
                })
                .unwrap();
            session_ref = session.resource_ref;
            other_session_ref = other.resource_ref;
            store
                .bind_browser_caller_session(PRINCIPAL, "chatgpt", OPAQUE_SESSION, &session_ref, 20)
                .unwrap();
            assert_eq!(
                store
                    .resolve_browser_caller_session(PRINCIPAL, "chatgpt", OPAQUE_SESSION)
                    .unwrap()
                    .as_deref(),
                Some(session_ref.as_str())
            );
            assert_eq!(
                store
                    .scalar_text(
                        "SELECT caller_session_sha256 FROM browser_caller_sessions LIMIT 1"
                    )
                    .unwrap()
                    .as_deref(),
                Some(sha256_text(OPAQUE_SESSION).as_str())
            );
            assert_eq!(
                store
                    .bind_browser_caller_session(
                        PRINCIPAL,
                        "chatgpt",
                        OPAQUE_SESSION,
                        &other_session_ref,
                        21,
                    )
                    .unwrap_err(),
                "browser_caller_session_conflict"
            );
        }
        let reopened = StateStore::open(&path).unwrap();
        assert_eq!(
            reopened
                .resolve_browser_caller_session(PRINCIPAL, "chatgpt", OPAQUE_SESSION)
                .unwrap()
                .as_deref(),
            Some(session_ref.as_str())
        );
        drop(reopened);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn unregistered_source_turn_evidence_is_bounded_per_provider_and_digest() {
        // #771: the record classifies one diagnostic reason and must never
        // become a second binding or ambiguity source, so it is scoped to one
        // exact digest, bounded, and expires.
        let path = temp_db_path();
        let mut store = StateStore::open(&path).unwrap();
        let digest = "a".repeat(64);
        let other_digest = "b".repeat(64);
        let now = 1_000_000_i64;
        store
            .record_unregistered_browser_source_turn("chatgpt", &digest, now)
            .unwrap();
        assert!(store.browser_source_turn_unregistered("chatgpt", &digest, now + 1));
        assert!(!store.browser_source_turn_unregistered("chatgpt", &other_digest, now + 1));
        assert!(!store.browser_source_turn_unregistered("other", &digest, now + 1));
        // A repeat refreshes the entry instead of duplicating it.
        store
            .record_unregistered_browser_source_turn("chatgpt", &digest, now + 2)
            .unwrap();
        assert_eq!(store.unregistered_source_turns.len(), 1);
        assert!(store.browser_source_turn_unregistered(
            "chatgpt",
            &digest,
            now + 2 + BROWSER_UNREGISTERED_SOURCE_TURN_TTL_MS
        ));
        // Past the window the evidence is gone: the generic reason returns.
        assert!(!store.browser_source_turn_unregistered(
            "chatgpt",
            &digest,
            now + 3 + BROWSER_UNREGISTERED_SOURCE_TURN_TTL_MS
        ));
        // Over capacity the oldest entry is evicted, never unbounded.
        for index in 0..BROWSER_UNREGISTERED_SOURCE_TURN_CAPACITY {
            let digest = format!("{:064x}", index);
            store
                .record_unregistered_browser_source_turn("chatgpt", &digest, now + 10)
                .unwrap();
        }
        assert_eq!(
            store.unregistered_source_turns.len(),
            BROWSER_UNREGISTERED_SOURCE_TURN_CAPACITY
        );
        // The oldest entry is the one recorded before the cap was reached.
        assert!(!store.browser_source_turn_unregistered("chatgpt", &digest, now + 11));
        let oldest = format!("{:064x}", 0);
        assert!(store.browser_source_turn_unregistered("chatgpt", &oldest, now + 11));
        let newest = format!("{:064x}", BROWSER_UNREGISTERED_SOURCE_TURN_CAPACITY - 1);
        assert!(store.browser_source_turn_unregistered("chatgpt", &newest, now + 11));
        // Malformed evidence is rejected instead of widening the record.
        assert!(
            store
                .record_unregistered_browser_source_turn("chatgpt", "not-a-digest", now)
                .is_err()
        );
        assert!(
            store
                .record_unregistered_browser_source_turn("chatgpt", &digest, -1)
                .is_err()
        );
        drop(store);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn legacy_and_rollback_written_source_turns_are_never_evidence() {
        let path = temp_db_path();
        let legacy_session = format!("br_{}", "a".repeat(64));
        let rolled_back_session = format!("br_{}", "b".repeat(64));
        let legacy_digest = "c".repeat(64);
        let rolled_back_digest = "d".repeat(64);
        let current_digest = "e".repeat(64);
        let now = 100_000_i64;
        {
            let mut store = StateStore::open(&path).unwrap();
            // A row exactly as a pre-#741 binary wrote it: no canonical column.
            store
                .conn
                .execute(
                    "INSERT INTO browser_source_turns(
                         session_ref, expected_generation, user_text_sha256, observed_at
                     ) VALUES (?1, 1, ?2, ?3)",
                    params![legacy_session, legacy_digest, now],
                )
                .unwrap();
            // A current row later overwritten by an older binary after rollback:
            // only user_text_sha256 changes, the canonical column goes stale.
            store
                .observe_browser_source_turn(&rolled_back_session, 1, &current_digest, now)
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO browser_source_turns(
                         session_ref, expected_generation, user_text_sha256, observed_at
                     ) VALUES (?1, 1, ?2, ?3)
                     ON CONFLICT(session_ref) DO UPDATE SET
                         user_text_sha256 = excluded.user_text_sha256,
                         observed_at = excluded.observed_at",
                    params![rolled_back_session, rolled_back_digest, now + 1],
                )
                .unwrap();
        }
        let mut store = StateStore::open(&path).unwrap();
        for digest in [&legacy_digest, &rolled_back_digest, &current_digest] {
            assert_eq!(
                store
                    .resolve_browser_source_turn(digest, now + 10)
                    .unwrap_err(),
                "browser_current_turn_not_found",
                "{digest}"
            );
        }
        // Re-observing through the current writer restores the evidence.
        store
            .observe_browser_source_turn(&legacy_session, 1, &legacy_digest, now + 20)
            .unwrap();
        assert_eq!(
            store
                .resolve_browser_source_turn(&legacy_digest, now + 30)
                .unwrap(),
            (legacy_session.clone(), 1)
        );
        drop(store);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn browser_source_turns_keep_latest_and_survive_reopen() {
        let path = temp_db_path();
        let session = format!("br_{}", "a".repeat(64));
        let other = format!("br_{}", "b".repeat(64));
        let first = "c".repeat(64);
        let second = "d".repeat(64);
        let now = 100_000_i64;

        {
            let mut store = StateStore::open(&path).unwrap();
            store
                .observe_browser_source_turn(&session, 7, &first, now)
                .unwrap();
            // A newer observation supersedes the previous turn for the session.
            store
                .observe_browser_source_turn(&session, 8, &second, now + 1_000)
                .unwrap();
            assert_eq!(
                store
                    .resolve_browser_source_turn(&first, now + 2_000)
                    .unwrap_err(),
                "browser_current_turn_not_found"
            );
            assert_eq!(
                store
                    .resolve_browser_source_turn(&second, now + 2_000)
                    .unwrap(),
                (session.clone(), 8)
            );
            // A late-arriving older observation must not overwrite the newer turn.
            store
                .observe_browser_source_turn(&session, 7, &first, now + 500)
                .unwrap();
            assert_eq!(
                store
                    .resolve_browser_source_turn(&first, now + 2_000)
                    .unwrap_err(),
                "browser_current_turn_not_found"
            );
            assert_eq!(
                store
                    .resolve_browser_source_turn(&second, now + 2_000)
                    .unwrap(),
                (session.clone(), 8)
            );
            // Far beyond the retired 5-minute window but inside 24h retention.
            assert_eq!(
                store
                    .resolve_browser_source_turn(&second, now + 30 * 60 * 1000)
                    .unwrap(),
                (session.clone(), 8)
            );
        }

        {
            let mut reopened = StateStore::open(&path).unwrap();
            assert_eq!(
                reopened
                    .resolve_browser_source_turn(&second, now + 60_000)
                    .unwrap(),
                (session.clone(), 8)
            );
            // Past the 24h retention window the turn is pruned, not resolved.
            assert_eq!(
                reopened
                    .resolve_browser_source_turn(&second, now + 24 * 60 * 60 * 1000 + 2_000)
                    .unwrap_err(),
                "browser_current_turn_not_found"
            );
            assert_eq!(
                reopened
                    .scalar_i64("SELECT COUNT(*) FROM browser_source_turns")
                    .unwrap(),
                Some(0)
            );
        }

        {
            let mut store = StateStore::open(&path).unwrap();
            store
                .observe_browser_source_turn(&session, 8, &second, now)
                .unwrap();
            store
                .observe_browser_source_turn(&other, 9, &second, now + 1)
                .unwrap();
            assert_eq!(
                store
                    .resolve_browser_source_turn(&second, now + 2)
                    .unwrap_err(),
                "browser_current_turn_ambiguous"
            );
        }
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn browser_session_archive_intents_are_durable_rebind_and_never_replay_uncertain() {
        let path = temp_db_path();
        let source_digest = sha256_text("archive this conversation");
        let request_digest = sha256_text("archive-request");
        let idempotency_digest = sha256_text("archive-idempotency");
        let second_source_digest = sha256_text("archive another conversation");
        let second_request_digest = sha256_text("archive-request-2");
        let second_idempotency_digest = sha256_text("archive-idempotency-2");
        let session_a;
        let session_b;
        {
            let mut store = StateStore::open(&path).unwrap();
            let (endpoint_ref, first, second) = browser_dispatch_fixture(&mut store, 7, "archive");
            session_a = first;
            session_b = second;
            store
                .set_browser_endpoint_consent(BrowserEndpointConsentInput {
                    endpoint_ref: &endpoint_ref,
                    expected_revision: 0,
                    webchat_control_allowed: true,
                    tool_bridge_allowed: false,
                    tool_bridge_mutation_allowed: false,
                    observed_at: 6,
                })
                .unwrap();
            store
                .upsert_browser_resource_locator(
                    &session_a,
                    "https://chatgpt.com/c/archive-a",
                    7,
                    10,
                )
                .unwrap();
            store
                .observe_browser_source_turn(&session_a, 7, &source_digest, 11)
                .unwrap();
            let reserved = store
                .reserve_browser_session_archive_intent(
                    &session_a,
                    &source_digest,
                    &request_digest,
                    &idempotency_digest,
                    7,
                    12,
                )
                .unwrap();
            let archive_ref = match reserved {
                BrowserSessionArchiveIntentReservation::Reserved(record) => {
                    assert_eq!(record.state, "pending");
                    record.archive_ref
                }
                BrowserSessionArchiveIntentReservation::Existing(_) => {
                    panic!("first reserve replayed")
                }
            };
            match store
                .reserve_browser_session_archive_intent(
                    &session_a,
                    &source_digest,
                    &request_digest,
                    &idempotency_digest,
                    7,
                    13,
                )
                .unwrap()
            {
                BrowserSessionArchiveIntentReservation::Existing(record) => {
                    assert_eq!(record.archive_ref, archive_ref)
                }
                BrowserSessionArchiveIntentReservation::Reserved(_) => panic!("duplicate reserve"),
            }
            assert_eq!(
                store
                    .reserve_browser_session_archive_intent(
                        &session_a,
                        &source_digest,
                        &sha256_text("conflicting request"),
                        &idempotency_digest,
                        7,
                        14,
                    )
                    .unwrap_err(),
                "browser_archive_intent_idempotency_conflict"
            );

            // Simulate a safe Extension/provider rebind after the self-archive
            // request but before the assistant turn ends. The stable session ref
            // remains authoritative and claim must use generation 8.
            store
                .observe_browser_provider(BrowserProviderObservationInput {
                    endpoint_ref: &endpoint_ref,
                    provider: "chatgpt",
                    adapter_protocol_version: 1,
                    observation_generation: 8,
                    capabilities_json: r#"{"operations":["session.archive"]}"#,
                    observed_at: 20,
                })
                .unwrap();
            let account = store
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint_ref,
                    provider: "chatgpt",
                    kind: "account",
                    parent_ref: None,
                    native_identity: "archive-account",
                    display_label: None,
                    observation_generation: 8,
                    observed_at: 21,
                })
                .unwrap();
            let rebound_a = store
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&account.resource_ref),
                    native_identity: "archive-session-a",
                    display_label: None,
                    observation_generation: 8,
                    observed_at: 22,
                })
                .unwrap();
            let rebound_b = store
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&account.resource_ref),
                    native_identity: "archive-session-b",
                    display_label: None,
                    observation_generation: 8,
                    observed_at: 23,
                })
                .unwrap();
            assert_eq!(rebound_a.resource_ref, session_a);
            assert_eq!(rebound_b.resource_ref, session_b);
            store
                .upsert_browser_resource_locator(
                    &session_a,
                    "https://chatgpt.com/c/archive-a",
                    8,
                    24,
                )
                .unwrap();
            store
                .upsert_browser_resource_locator(
                    &session_b,
                    "https://chatgpt.com/c/archive-b",
                    8,
                    25,
                )
                .unwrap();
        }

        let mut reopened = StateStore::open(&path).unwrap();
        let claimed = reopened
            .claim_browser_session_archive_intent(&session_a, 30)
            .unwrap()
            .unwrap();
        assert_eq!(claimed.state, "claimed");
        assert_eq!(claimed.requested_generation, 7);
        assert_eq!(claimed.execution_generation, Some(8));
        assert_eq!(claimed.claim_attempt, 1);
        assert!(
            reopened
                .claim_browser_session_archive_intent(&session_a, 31)
                .unwrap()
                .is_none()
        );

        // Explicit not-delivered evidence is the only completion allowed to
        // become retryable again.
        let retryable = reopened
            .complete_browser_session_archive_intent(
                &claimed.archive_ref,
                8,
                claimed.claim_attempt,
                BrowserDeliveryState::NotApplied,
                32,
            )
            .unwrap();
        assert_eq!(retryable.state, "pending");
        let claimed_again = reopened
            .claim_browser_session_archive_intent(&session_a, 33)
            .unwrap()
            .unwrap();
        assert_eq!(claimed_again.claim_attempt, 2);
        let begun = reopened
            .begin_browser_session_archive_intent(
                &claimed_again.archive_ref,
                8,
                claimed_again.claim_attempt,
                34,
            )
            .unwrap();
        assert_eq!(begun.state, "uncertain");
        assert_eq!(
            reopened
                .begin_browser_session_archive_intent(
                    &claimed_again.archive_ref,
                    8,
                    claimed_again.claim_attempt,
                    34,
                )
                .unwrap_err(),
            "browser_archive_intent_already_begun"
        );
        let uncertain = reopened
            .complete_browser_session_archive_intent(
                &claimed_again.archive_ref,
                8,
                claimed_again.claim_attempt,
                BrowserDeliveryState::Uncertain,
                35,
            )
            .unwrap();
        assert_eq!(uncertain.state, "uncertain");
        assert!(
            reopened
                .claim_browser_session_archive_intent(&session_a, 36)
                .unwrap()
                .is_none()
        );

        // A different exact source turn can independently settle applied.
        reopened
            .observe_browser_source_turn(&session_b, 8, &second_source_digest, 40)
            .unwrap();
        let second = match reopened
            .reserve_browser_session_archive_intent(
                &session_b,
                &second_source_digest,
                &second_request_digest,
                &second_idempotency_digest,
                8,
                41,
            )
            .unwrap()
        {
            BrowserSessionArchiveIntentReservation::Reserved(record) => record,
            BrowserSessionArchiveIntentReservation::Existing(_) => panic!("unexpected replay"),
        };
        let second_claim = reopened
            .claim_browser_session_archive_intent(&session_b, 42)
            .unwrap()
            .unwrap();
        assert_eq!(second_claim.archive_ref, second.archive_ref);
        assert_eq!(second_claim.claim_attempt, 1);
        assert!(
            reopened
                .claim_browser_session_archive_intent(
                    &session_b,
                    42 + BROWSER_ARCHIVE_CLAIM_LEASE_MS - 1,
                )
                .unwrap()
                .is_none()
        );
        let reclaimed = reopened
            .claim_browser_session_archive_intent(
                &session_b,
                42 + BROWSER_ARCHIVE_CLAIM_LEASE_MS + 1,
            )
            .unwrap()
            .unwrap();
        assert_eq!(reclaimed.claim_attempt, 2);
        assert_eq!(
            reopened
                .begin_browser_session_archive_intent(
                    &second_claim.archive_ref,
                    8,
                    second_claim.claim_attempt,
                    42 + BROWSER_ARCHIVE_CLAIM_LEASE_MS + 2,
                )
                .unwrap_err(),
            "browser_archive_intent_claim_conflict"
        );
        let begun = reopened
            .begin_browser_session_archive_intent(
                &reclaimed.archive_ref,
                8,
                reclaimed.claim_attempt,
                42 + BROWSER_ARCHIVE_CLAIM_LEASE_MS + 3,
            )
            .unwrap();
        assert_eq!(begun.state, "uncertain");
        let applied = reopened
            .complete_browser_session_archive_intent(
                &reclaimed.archive_ref,
                8,
                reclaimed.claim_attempt,
                BrowserDeliveryState::Applied,
                42 + BROWSER_ARCHIVE_CLAIM_LEASE_MS + 4,
            )
            .unwrap();
        assert_eq!(applied.state, "applied");
        assert!(
            reopened
                .claim_browser_session_archive_intent(&session_b, 44)
                .unwrap()
                .is_none()
        );
        drop(reopened);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn schema_v12_upgrades_to_v13_with_nullable_connector_authorization() {
        let path = temp_db_path();
        let dispatch_id;
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
                .unwrap();
            for migration in MIGRATIONS.iter().take(12) {
                conn.execute_batch(migration).unwrap();
            }
            conn.execute(
                "INSERT INTO meta (key, value) VALUES (?1, '12')",
                [META_SCHEMA_VERSION],
            )
            .unwrap();
            dispatch_id = browser_opaque_ref(
                "bd_",
                &[
                    "browser-dispatch-v1",
                    "bep_v12",
                    "chatgpt",
                    "browser_dispatch.submit",
                    "v12-key",
                ],
            );
            conn.execute(
                "INSERT INTO browser_endpoints(
                    endpoint_ref, device_id, browser_family, extension_version,
                    first_observed_at, last_observed_at
                 ) VALUES ('bep_v12', 'device-v12', 'chrome', '0.1.91', 1, 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO browser_provider_state(
                    endpoint_ref, provider, adapter_protocol_version,
                    observation_generation, capabilities_json, observed_at
                 ) VALUES ('bep_v12', 'chatgpt', 1, 7, '{\"operations\":[]}', 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO browser_resources(
                    resource_ref, endpoint_ref, provider, kind, parent_ref,
                    native_identity_sha256, observation_generation,
                    first_observed_at, last_observed_at
                 ) VALUES ('br_v12', 'bep_v12', 'chatgpt', 'session', '', 'sha-v12', 7, 1, 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO browser_dispatches(
                    dispatch_id, endpoint_ref, provider, operation, target_session_ref,
                    request_digest, message_digest, required_apps_json, expected_generation,
                    idempotency_key_digest, delivery_state, created_at, updated_at
                 ) VALUES (?1, 'bep_v12', 'chatgpt', 'browser_dispatch.submit', 'br_v12',
                    'req-v12', 'msg-v12', '[]', 7, 'v12-key', 'uncertain', 1, 1)",
                [&dispatch_id],
            )
            .unwrap();
        }

        let store = StateStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        let migrated = store.browser_dispatch(&dispatch_id).unwrap().unwrap();
        assert!(migrated.authorization_principal_ref.is_none());
        assert!(migrated.authorization_connector_id.is_none());
        assert!(migrated.authorization_grant_generation.is_none());
        assert_eq!(
            store
                .scalar_i64(
                    "SELECT COUNT(*) FROM pragma_table_info('browser_dispatches')
                     WHERE name IN ('authorization_principal_ref', 'authorization_connector_id', 'authorization_grant_generation')",
                )
                .unwrap(),
            Some(3)
        );
        drop(store);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn browser_dispatch_replay_is_durable_conflicting_and_provider_neutral() {
        const RAW_NATIVE_IDENTITY: &str = "sentinel-provider-native-identity-987";
        const RAW_MESSAGE: &str = "sentinel raw browser message must never persist";
        let path = temp_db_path();
        let dispatch_id;
        let mut actuation_count = 0usize;
        {
            let mut store = StateStore::open(&path).unwrap();
            assert_eq!(store.path(), Some(path.as_path()));
            let (endpoint_ref, session_ref, other_session_ref) =
                browser_dispatch_fixture(&mut store, 7, RAW_NATIVE_IDENTITY);
            let required_apps = ["herdr"];
            let request_digest = sha256_text("provider-neutral-request");
            let message_digest = sha256_text(RAW_MESSAGE);
            let idempotency_key_digest = sha256_text("caller-idempotency-key");
            let connector_id = "conn_auditconnector123";
            let principal_ref = "connector:conn_auditconnector123";
            let input = BrowserDispatchReserveInput {
                endpoint_ref: &endpoint_ref,
                provider: "chatgpt",
                operation: "browser_dispatch.submit",
                target_session_ref: &session_ref,
                request_digest: &request_digest,
                message_digest: &message_digest,
                message_canonical_digest: None,
                reasoning_effort: Some("balanced"),
                required_apps: &required_apps,
                expected_generation: 7,
                idempotency_key_digest: &idempotency_key_digest,
                parent_dispatch_id: None,
                authorization: Some(BrowserDispatchAuthorizationInput {
                    principal_ref,
                    connector_id,
                    grant_generation: 7,
                }),
                work_chain_id: Some("wc_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                lane_id: Some("lane-alpha"),
                created_at: 10,
            };
            let BrowserDispatchReservation::Reserved(reserved) =
                store.reserve_browser_dispatch(input).unwrap()
            else {
                panic!("first reservation must be new");
            };
            actuation_count += 1;
            dispatch_id = reserved.dispatch_id.clone();
            assert_eq!(actuation_count, 1);
            let conflict = store
                .reserve_browser_dispatch(BrowserDispatchReserveInput {
                    target_session_ref: &other_session_ref,
                    ..input
                })
                .unwrap_err();
            assert_eq!(conflict, "browser_dispatch_idempotency_conflict");
            let conflict = store
                .reserve_browser_dispatch(BrowserDispatchReserveInput {
                    request_digest: &sha256_text("different-request"),
                    ..input
                })
                .unwrap_err();
            assert_eq!(conflict, "browser_dispatch_idempotency_conflict");
            let conflict = store
                .reserve_browser_dispatch(BrowserDispatchReserveInput {
                    expected_generation: 8,
                    ..input
                })
                .unwrap_err();
            assert_eq!(conflict, "browser_dispatch_idempotency_conflict");
        }
        {
            let mut reopened = StateStore::open(&path).unwrap();
            let endpoint_ref = reopened
                .scalar_text(
                    "SELECT endpoint_ref FROM browser_dispatches WHERE dispatch_id = \
                     (SELECT dispatch_id FROM browser_dispatches LIMIT 1)",
                )
                .unwrap()
                .unwrap();
            let session_ref = reopened
                .scalar_text("SELECT target_session_ref FROM browser_dispatches LIMIT 1")
                .unwrap()
                .unwrap();
            let required_apps = ["herdr"];
            let request_digest = sha256_text("provider-neutral-request");
            let message_digest = sha256_text(RAW_MESSAGE);
            let idempotency_key_digest = sha256_text("caller-idempotency-key");
            let connector_id = "conn_auditconnector123";
            let principal_ref = "connector:conn_auditconnector123";
            let BrowserDispatchReservation::Existing(existing) = reopened
                .reserve_browser_dispatch(BrowserDispatchReserveInput {
                    endpoint_ref: &endpoint_ref,
                    provider: "chatgpt",
                    operation: "browser_dispatch.submit",
                    target_session_ref: &session_ref,
                    request_digest: &request_digest,
                    message_digest: &message_digest,
                    message_canonical_digest: None,
                    reasoning_effort: Some("balanced"),
                    required_apps: &required_apps,
                    expected_generation: 7,
                    idempotency_key_digest: &idempotency_key_digest,
                    parent_dispatch_id: None,
                    authorization: Some(BrowserDispatchAuthorizationInput {
                        principal_ref,
                        connector_id,
                        grant_generation: 7,
                    }),
                    work_chain_id: Some("wc_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                    lane_id: Some("lane-alpha"),
                    created_at: 99,
                })
                .unwrap()
            else {
                panic!("reopen replay must return existing");
            };
            assert_eq!(existing.dispatch_id, dispatch_id);
            assert_eq!(
                existing.authorization_principal_ref.as_deref(),
                Some(principal_ref)
            );
            assert_eq!(
                existing.authorization_connector_id.as_deref(),
                Some(connector_id)
            );
            assert_eq!(existing.authorization_grant_generation, Some(7));
            assert_eq!(
                actuation_count, 1,
                "a replay after reopening the durable store must not regain actuation eligibility"
            );
            assert_eq!(
                reopened
                    .scalar_i64("SELECT COUNT(*) FROM browser_dispatches")
                    .unwrap(),
                Some(1)
            );
            reopened
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        let persisted = std::fs::read(&path).unwrap();
        assert!(
            !persisted
                .windows(RAW_NATIVE_IDENTITY.len())
                .any(|window| window == RAW_NATIVE_IDENTITY.as_bytes())
        );
        assert!(
            !persisted
                .windows(RAW_MESSAGE.len())
                .any(|window| window == RAW_MESSAGE.as_bytes())
        );
        let entries = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with(path.file_name().unwrap().to_str().unwrap()))
            .collect::<Vec<_>>();
        assert!(
            entries.iter().all(|name| {
                name == path.file_name().unwrap().to_str().unwrap()
                    || name.ends_with("-wal")
                    || name.ends_with("-shm")
            }),
            "dispatch persistence must reuse the existing SQLite path: {entries:?}"
        );
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn schema15_epoch4_reader_preserves_epoch5_dispatch_evidence_on_writeback() {
        let mut store = StateStore::open(":memory:").unwrap();
        let (endpoint_ref, session_ref, _) =
            browser_dispatch_fixture(&mut store, 7, "epoch-rollback-native");
        let request_digest = sha256_text("rollback-request");
        let message_digest = sha256_text("rollback-message");
        let canonical_digest = sha256_text("rollback canonical message");
        let key_digest = sha256_text("rollback-key");
        let BrowserDispatchReservation::Reserved(record) = store
            .reserve_browser_dispatch(BrowserDispatchReserveInput {
                endpoint_ref: &endpoint_ref,
                provider: "chatgpt",
                operation: "browser_dispatch.submit",
                target_session_ref: &session_ref,
                request_digest: &request_digest,
                message_digest: &message_digest,
                message_canonical_digest: Some(&canonical_digest),
                reasoning_effort: None,
                required_apps: &[],
                expected_generation: 7,
                idempotency_key_digest: &key_digest,
                parent_dispatch_id: None,
                authorization: None,
                work_chain_id: None,
                lane_id: None,
                created_at: 10,
            })
            .unwrap()
        else {
            panic!("expected a new browser dispatch");
        };

        // Frozen v1.0.3/schema-15 read projection: old readers never SELECT *,
        // and therefore do not interpret the new nullable canonical digest.
        const EPOCH4_SELECT: &str = "SELECT dispatch_id, endpoint_ref, provider, operation,
            target_session_ref, request_digest, message_digest,
            reasoning_effort, required_apps_json, expected_generation,
            idempotency_key_digest, parent_dispatch_id, delivery_state,
            generation_owner, work_chain_id, lane_id, created_at, updated_at,
            accepted_user_message_ref, result_assistant_message_ref,
            result_turn_message_id, result_evidence_id, result_settled_at,
            authorization_principal_ref, authorization_connector_id,
            authorization_grant_generation
            FROM browser_dispatches WHERE dispatch_id = ?1";
        let (old_message_digest, old_delivery_state) = store
            .conn
            .query_row(EPOCH4_SELECT, [&record.dispatch_id], |row| {
                Ok((row.get::<_, String>(6)?, row.get::<_, String>(12)?))
            })
            .unwrap();
        assert_eq!(old_message_digest, message_digest);
        assert_eq!(old_delivery_state, "not_applied");

        // Frozen v1.0.3 update projection leaves newer settlement evidence intact.
        store
            .conn
            .execute(
                "UPDATE browser_dispatches
                 SET delivery_state = ?2, generation_owner = ?3,
                     accepted_user_message_ref = COALESCE(?6, accepted_user_message_ref),
                     updated_at = MAX(updated_at, ?4)
                 WHERE dispatch_id = ?1 AND expected_generation = ?5",
                params![
                    record.dispatch_id,
                    "uncertain",
                    None::<i64>,
                    9,
                    7,
                    None::<String>,
                ],
            )
            .unwrap();
        let after_rollback = store
            .browser_dispatch(&record.dispatch_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            after_rollback.delivery_state,
            BrowserDeliveryState::Uncertain
        );
        assert_eq!(
            after_rollback.message_canonical_digest.as_deref(),
            Some(canonical_digest.as_str())
        );
        assert_eq!(after_rollback.updated_at, 10);
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn schema15_epoch4_pruning_and_readback_preserve_unbounded_epoch5_operations() {
        let mut store = StateStore::open(":memory:").unwrap();
        assert_eq!(
            store
                .reserve_operation("herdr_exec", "epoch5-key", "request", "epoch5-op", 10, None)
                .unwrap(),
            OperationReservation::Reserved
        );
        // Frozen v1.0.3 pruning excludes NULL expiries; its decoder already
        // reads expires_at as Option<i64> and result_json as opaque text.
        store
            .conn
            .execute(
                "DELETE FROM operations WHERE expires_at IS NOT NULL AND expires_at <= ?1",
                [i64::MAX / 2],
            )
            .unwrap();
        let (op_id, state, expiry) = store
            .conn
            .query_row(
                "SELECT op_id, request_hash, phase, state, result_json,
                        created_at, updated_at, expires_at
                 FROM operations
                 WHERE kind = ?1 AND idempotency_key = ?2",
                params!["herdr_exec", "epoch5-key"],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<i64>>(7)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(op_id, "epoch5-op");
        assert_eq!(state, "pending");
        assert_eq!(expiry, None);
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn late_dispatch_settlement_is_exact_generation_scoped_and_row_isolated() {
        let mut store = StateStore::open(":memory:").unwrap();
        let (endpoint_ref, session_ref, _) =
            browser_dispatch_fixture(&mut store, 7, "late-settlement-native");
        let request_digest = sha256_text("late-request");
        let message_digest = sha256_text("late-message");
        let required_apps: [&str; 0] = [];
        let reserve = |store: &mut StateStore, key: &str| {
            let key_digest = sha256_text(key);
            let BrowserDispatchReservation::Reserved(record) = store
                .reserve_browser_dispatch(BrowserDispatchReserveInput {
                    endpoint_ref: &endpoint_ref,
                    provider: "chatgpt",
                    operation: "browser_dispatch.submit",
                    target_session_ref: &session_ref,
                    request_digest: &request_digest,
                    message_digest: &message_digest,
                    message_canonical_digest: None,
                    reasoning_effort: None,
                    required_apps: &required_apps,
                    expected_generation: 7,
                    idempotency_key_digest: &key_digest,
                    parent_dispatch_id: None,
                    authorization: None,
                    work_chain_id: None,
                    lane_id: None,
                    created_at: 10,
                })
                .unwrap()
            else {
                panic!("expected a new browser dispatch");
            };
            store
                .update_browser_dispatch(BrowserDispatchUpdateInput {
                    dispatch_id: &record.dispatch_id,
                    expected_generation: 7,
                    delivery_state: BrowserDeliveryState::Uncertain,
                    generation_owner: None,
                    accepted_user_message_ref: None,
                    updated_at: 11,
                })
                .unwrap()
        };
        let first = reserve(&mut store, "late-key-1");
        let second = reserve(&mut store, "late-key-2");

        store
            .observe_browser_provider(BrowserProviderObservationInput {
                endpoint_ref: &endpoint_ref,
                provider: "chatgpt",
                adapter_protocol_version: 1,
                observation_generation: 8,
                capabilities_json: r#"{"operations":["composer.submit"]}"#,
                observed_at: 20,
            })
            .unwrap();

        let settled = store
            .settle_uncertain_browser_dispatch(BrowserDispatchUpdateInput {
                dispatch_id: &first.dispatch_id,
                expected_generation: 7,
                delivery_state: BrowserDeliveryState::Applied,
                generation_owner: Some(7),
                accepted_user_message_ref: None,
                updated_at: 21,
            })
            .unwrap();
        assert_eq!(settled.delivery_state, BrowserDeliveryState::Applied);
        assert_eq!(settled.generation_owner, Some(7));
        assert_eq!(
            store
                .browser_dispatch(&second.dispatch_id)
                .unwrap()
                .unwrap()
                .delivery_state,
            BrowserDeliveryState::Uncertain,
            "late evidence may settle only its original dispatch row"
        );
        assert_eq!(
            store
                .settle_uncertain_browser_dispatch(BrowserDispatchUpdateInput {
                    dispatch_id: &second.dispatch_id,
                    expected_generation: 8,
                    delivery_state: BrowserDeliveryState::Applied,
                    generation_owner: Some(8),
                    accepted_user_message_ref: None,
                    updated_at: 22,
                })
                .unwrap_err(),
            "stale_capability_generation"
        );
        assert_eq!(
            store
                .settle_uncertain_browser_dispatch(BrowserDispatchUpdateInput {
                    dispatch_id: &first.dispatch_id,
                    expected_generation: 7,
                    delivery_state: BrowserDeliveryState::ResourceUnavailable,
                    generation_owner: None,
                    accepted_user_message_ref: None,
                    updated_at: 23,
                })
                .unwrap_err(),
            "browser_dispatch_already_settled"
        );
    }

    #[test]
    fn browser_dispatch_state_and_generation_fences_fail_closed() {
        for state in [
            "not_applied",
            "applied",
            "uncertain",
            "rejected",
            "browser_offline",
            "resource_unavailable",
            "stopped",
        ] {
            assert_eq!(BrowserDeliveryState::parse(state).unwrap().as_str(), state);
        }
        assert_eq!(
            BrowserDeliveryState::parse("delivered").unwrap_err(),
            "browser_delivery_state_invalid"
        );

        let mut store = StateStore::open(":memory:").unwrap();
        let (endpoint_ref, session_ref, _) =
            browser_dispatch_fixture(&mut store, 7, "generation-fence");
        let request_digest = sha256_text("request");
        let message_digest = sha256_text("message");
        let idempotency_key_digest = sha256_text("generation-key");
        let required_apps = ["herdr"];
        let BrowserDispatchReservation::Reserved(reserved) = store
            .reserve_browser_dispatch(BrowserDispatchReserveInput {
                endpoint_ref: &endpoint_ref,
                provider: "chatgpt",
                operation: "browser_dispatch.submit",
                target_session_ref: &session_ref,
                request_digest: &request_digest,
                message_digest: &message_digest,
                message_canonical_digest: None,
                reasoning_effort: Some("thorough"),
                required_apps: &required_apps,
                expected_generation: 7,
                idempotency_key_digest: &idempotency_key_digest,
                parent_dispatch_id: None,
                authorization: None,
                work_chain_id: None,
                lane_id: None,
                created_at: 10,
            })
            .unwrap()
        else {
            panic!("expected reserved dispatch");
        };
        assert_eq!(
            store
                .update_browser_dispatch(BrowserDispatchUpdateInput {
                    dispatch_id: &reserved.dispatch_id,
                    expected_generation: 7,
                    delivery_state: BrowserDeliveryState::Applied,
                    generation_owner: Some(8),
                    accepted_user_message_ref: None,
                    updated_at: 11,
                })
                .unwrap_err(),
            "browser_generation_owner_mismatch"
        );
        let owned = store
            .update_browser_dispatch(BrowserDispatchUpdateInput {
                dispatch_id: &reserved.dispatch_id,
                expected_generation: 7,
                delivery_state: BrowserDeliveryState::Applied,
                generation_owner: Some(7),
                accepted_user_message_ref: None,
                updated_at: 12,
            })
            .unwrap();
        assert_eq!(owned.generation_owner, Some(7));

        store
            .observe_browser_provider(BrowserProviderObservationInput {
                endpoint_ref: &endpoint_ref,
                provider: "chatgpt",
                adapter_protocol_version: 1,
                observation_generation: 8,
                capabilities_json: r#"{"operations":["composer.submit","generation.status","generation.stop"]}"#,
                observed_at: 20,
            })
            .unwrap();
        assert_eq!(
            store
                .update_browser_dispatch(BrowserDispatchUpdateInput {
                    dispatch_id: &reserved.dispatch_id,
                    expected_generation: 7,
                    delivery_state: BrowserDeliveryState::Stopped,
                    generation_owner: Some(7),
                    accepted_user_message_ref: None,
                    updated_at: 21,
                })
                .unwrap_err(),
            "stale_capability_generation",
            "stored generation_owner is evidence and cannot authorize stale work"
        );
        assert_eq!(
            store
                .reserve_browser_dispatch(BrowserDispatchReserveInput {
                    idempotency_key_digest: &sha256_text("new-key-after-advance"),
                    created_at: 22,
                    ..BrowserDispatchReserveInput {
                        endpoint_ref: &endpoint_ref,
                        provider: "chatgpt",
                        operation: "browser_dispatch.submit",
                        target_session_ref: &session_ref,
                        request_digest: &request_digest,
                        message_digest: &message_digest,
                        message_canonical_digest: None,
                        reasoning_effort: Some("thorough"),
                        required_apps: &required_apps,
                        expected_generation: 7,
                        idempotency_key_digest: &idempotency_key_digest,
                        parent_dispatch_id: None,
                        authorization: None,
                        work_chain_id: None,
                        lane_id: None,
                        created_at: 10,
                    }
                })
                .unwrap_err(),
            "stale_capability_generation"
        );
    }

    fn applied_submit_fixture(
        store: &mut StateStore,
        work_chain_id: Option<&str>,
        message: &str,
        idempotency_key: &str,
    ) -> (String, String) {
        let (endpoint_ref, session_ref, _) =
            browser_dispatch_fixture(store, 7, &format!("settle-{idempotency_key}"));
        if let Some(work_chain_id) = work_chain_id {
            store
                .bind_work_memory(WorkMemoryBindingInput {
                    continuity_id: "wm:settle",
                    project_ref: "project:settle",
                    repo_id: "github.com/whshang/herdr-mcp",
                    work_chain_id,
                    provider: "chatgpt",
                    account_ref: None,
                    space_ref: None,
                    session_ref: &session_ref,
                    bound_at: 1,
                })
                .unwrap();
        }
        let message_digest = sha256_text(message);
        let request_digest = sha256_text(&format!("request-{idempotency_key}"));
        let key_digest = sha256_text(idempotency_key);
        let required_apps: [&str; 0] = [];
        let BrowserDispatchReservation::Reserved(dispatch) = store
            .reserve_browser_dispatch(BrowserDispatchReserveInput {
                endpoint_ref: &endpoint_ref,
                provider: "chatgpt",
                operation: "browser_dispatch.submit",
                target_session_ref: &session_ref,
                request_digest: &request_digest,
                message_digest: &message_digest,
                message_canonical_digest: None,
                reasoning_effort: None,
                required_apps: &required_apps,
                expected_generation: 7,
                idempotency_key_digest: &key_digest,
                parent_dispatch_id: None,
                authorization: None,
                work_chain_id,
                lane_id: work_chain_id.map(|_| "lane-settle"),
                created_at: 10,
            })
            .unwrap()
        else {
            panic!("expected a reserved dispatch");
        };
        store
            .update_browser_dispatch(BrowserDispatchUpdateInput {
                dispatch_id: &dispatch.dispatch_id,
                expected_generation: 7,
                delivery_state: BrowserDeliveryState::Applied,
                generation_owner: Some(7),
                accepted_user_message_ref: None,
                updated_at: 11,
            })
            .unwrap();
        (endpoint_ref, dispatch.dispatch_id)
    }

    fn work_memory_result_counts(store: &StateStore) -> (i64, i64) {
        let turns = store
            .scalar_i64(
                "SELECT COUNT(*) FROM continuity_turns WHERE continuity_id = 'wm:settle' AND role = 'assistant'",
            )
            .unwrap()
            .unwrap_or(0);
        let evidence = store
            .scalar_i64(
                "SELECT COUNT(*) FROM continuity_evidence WHERE continuity_id = 'wm:settle' AND kind = 'browser_result'",
            )
            .unwrap()
            .unwrap_or(0);
        (turns, evidence)
    }

    #[test]
    fn browser_dispatch_result_settlement_is_exact_idempotent_and_conflict_aware() {
        const WORK_CHAIN: &str = "wc_cccccccccccccccccccccccccccccccc";
        let mut store = StateStore::open(":memory:").unwrap();
        let (_endpoint_ref, dispatch_id) = applied_submit_fixture(
            &mut store,
            Some(WORK_CHAIN),
            "distinct worker assignment text",
            "settle-key-1",
        );
        let linked = store
            .update_browser_dispatch(BrowserDispatchUpdateInput {
                dispatch_id: &dispatch_id,
                expected_generation: 7,
                delivery_state: BrowserDeliveryState::Applied,
                generation_owner: Some(7),
                accepted_user_message_ref: Some("provider-user-1"),
                updated_at: 12,
            })
            .unwrap();
        assert_eq!(
            linked.accepted_user_message_ref.as_deref(),
            Some("provider-user-1")
        );

        let exact = store
            .settle_browser_dispatch_result_for_dispatch(
                &dispatch_id,
                BrowserDispatchResultInput {
                    provider: "chatgpt",
                    session_ref: &store
                        .browser_dispatch(&dispatch_id)
                        .unwrap()
                        .unwrap()
                        .target_session_ref,
                    expected_generation: 7,
                    accepted_user_message_ref: "provider-user-1",
                    assistant_message_ref: "provider-assistant-1",
                    assistant_text: "final worker answer",
                    observed_at: 13,
                },
            )
            .unwrap();
        assert!(!exact.replayed);
        assert_eq!(
            exact.dispatch.result_assistant_message_ref.as_deref(),
            Some("provider-assistant-1")
        );
        assert_eq!(exact.dispatch.result_settled_at, Some(13));
        assert!(exact.evidence_id.starts_with("ev_"));
        assert!(!exact.turn_message_id.is_empty());
        assert_eq!(work_memory_result_counts(&store), (1, 1));

        let replay = store
            .settle_browser_dispatch_result(BrowserDispatchResultInput {
                provider: "chatgpt",
                session_ref: &store
                    .browser_dispatch(&dispatch_id)
                    .unwrap()
                    .unwrap()
                    .target_session_ref,
                expected_generation: 7,
                accepted_user_message_ref: "provider-user-1",
                assistant_message_ref: "provider-assistant-1",
                assistant_text: "final worker answer",
                observed_at: 14,
            })
            .unwrap();
        assert!(replay.replayed);
        assert_eq!(replay.turn_message_id, exact.turn_message_id);
        assert_eq!(replay.evidence_id, exact.evidence_id);
        assert_eq!(
            work_memory_result_counts(&store),
            (1, 1),
            "replay must not append a second turn or evidence record"
        );

        let session_ref = store
            .browser_dispatch(&dispatch_id)
            .unwrap()
            .unwrap()
            .target_session_ref;
        assert_eq!(
            store
                .settle_browser_dispatch_result(BrowserDispatchResultInput {
                    provider: "chatgpt",
                    session_ref: &session_ref,
                    expected_generation: 7,
                    accepted_user_message_ref: "provider-user-1",
                    assistant_message_ref: "provider-assistant-2",
                    assistant_text: "a different conflicting answer",
                    observed_at: 15,
                })
                .unwrap_err(),
            "browser_dispatch_result_conflict",
            "a different assistant message for an already-settled dispatch must fail closed"
        );
        assert_eq!(work_memory_result_counts(&store), (1, 1));

        assert_eq!(
            store
                .settle_browser_dispatch_result(BrowserDispatchResultInput {
                    provider: "chatgpt",
                    session_ref: &session_ref,
                    expected_generation: 7,
                    accepted_user_message_ref: "provider-user-wrong",
                    assistant_message_ref: "provider-assistant-3",
                    assistant_text: "unknown turn must not guess",
                    observed_at: 16,
                })
                .unwrap_err(),
            "browser_dispatch_result_unmatched"
        );
        assert_eq!(
            store
                .settle_browser_dispatch_result(BrowserDispatchResultInput {
                    provider: "chatgpt",
                    session_ref: &format!("br_{}", "f".repeat(64)),
                    expected_generation: 7,
                    accepted_user_message_ref: "provider-user-1",
                    assistant_message_ref: "provider-assistant-4",
                    assistant_text: "wrong session must not settle",
                    observed_at: 17,
                })
                .unwrap_err(),
            "browser_dispatch_result_unmatched"
        );
        assert_eq!(
            store
                .settle_browser_dispatch_result(BrowserDispatchResultInput {
                    provider: "chatgpt",
                    session_ref: &session_ref,
                    expected_generation: 8,
                    accepted_user_message_ref: "provider-user-1",
                    assistant_message_ref: "provider-assistant-5",
                    assistant_text: "wrong generation must not settle",
                    observed_at: 18,
                })
                .unwrap_err(),
            "browser_dispatch_result_unmatched"
        );
        let projection = store.browser_dispatch(&dispatch_id).unwrap().unwrap();
        assert!(projection.result_assistant_message_ref.is_some());
        assert_eq!(
            projection.accepted_user_message_ref.as_deref(),
            Some("provider-user-1")
        );
    }

    #[test]
    fn browser_dispatch_result_settlement_keeps_work_memory_optional() {
        let mut store = StateStore::open(":memory:").unwrap();
        let (_endpoint_ref, dispatch_id) = applied_submit_fixture(
            &mut store,
            None,
            "standalone browser dispatch",
            "settle-no-chain",
        );
        store
            .update_browser_dispatch(BrowserDispatchUpdateInput {
                dispatch_id: &dispatch_id,
                expected_generation: 7,
                delivery_state: BrowserDeliveryState::Applied,
                generation_owner: Some(7),
                accepted_user_message_ref: Some("provider-user-no-chain"),
                updated_at: 12,
            })
            .unwrap();
        let session_ref = store
            .browser_dispatch(&dispatch_id)
            .unwrap()
            .unwrap()
            .target_session_ref;

        let settled = store
            .settle_browser_dispatch_result(BrowserDispatchResultInput {
                provider: "chatgpt",
                session_ref: &session_ref,
                expected_generation: 7,
                accepted_user_message_ref: "provider-user-no-chain",
                assistant_message_ref: "provider-assistant-no-chain",
                assistant_text: "standalone answer",
                observed_at: 13,
            })
            .unwrap();
        assert!(!settled.replayed);
        assert!(settled.turn_message_id.is_empty());
        assert!(settled.evidence_id.is_empty());
        assert_eq!(work_memory_result_counts(&store), (0, 0));
        assert_eq!(
            settled.dispatch.result_assistant_message_ref.as_deref(),
            Some("provider-assistant-no-chain")
        );
        assert!(settled.dispatch.result_turn_message_id.is_none());
        assert!(settled.dispatch.result_evidence_id.is_none());
        assert_eq!(settled.dispatch.result_settled_at, Some(13));

        let replay = store
            .settle_browser_dispatch_result(BrowserDispatchResultInput {
                provider: "chatgpt",
                session_ref: &session_ref,
                expected_generation: 7,
                accepted_user_message_ref: "provider-user-no-chain",
                assistant_message_ref: "provider-assistant-no-chain",
                assistant_text: "standalone answer",
                observed_at: 14,
            })
            .unwrap();
        assert!(replay.replayed);
        assert!(replay.turn_message_id.is_empty());
        assert!(replay.evidence_id.is_empty());
        assert_eq!(work_memory_result_counts(&store), (0, 0));
    }

    #[test]
    fn browser_dispatch_result_settlement_keeps_missing_work_memory_binding_optional() {
        const WORK_CHAIN: &str = "wc_ffffffffffffffffffffffffffffffff";
        let mut store = StateStore::open(":memory:").unwrap();
        let (_endpoint_ref, dispatch_id) = applied_submit_fixture(
            &mut store,
            Some(WORK_CHAIN),
            "chain-bound browser dispatch without work memory",
            "settle-chain-without-memory",
        );
        store
            .conn
            .execute(
                "DELETE FROM continuity_chains WHERE continuity_id = 'wm:settle'",
                [],
            )
            .unwrap();
        store
            .update_browser_dispatch(BrowserDispatchUpdateInput {
                dispatch_id: &dispatch_id,
                expected_generation: 7,
                delivery_state: BrowserDeliveryState::Applied,
                generation_owner: Some(7),
                accepted_user_message_ref: Some("provider-user-chain-without-memory"),
                updated_at: 12,
            })
            .unwrap();
        let session_ref = store
            .browser_dispatch(&dispatch_id)
            .unwrap()
            .unwrap()
            .target_session_ref;

        let settled = store
            .settle_browser_dispatch_result(BrowserDispatchResultInput {
                provider: "chatgpt",
                session_ref: &session_ref,
                expected_generation: 7,
                accepted_user_message_ref: "provider-user-chain-without-memory",
                assistant_message_ref: "provider-assistant-chain-without-memory",
                assistant_text: "chain-bound answer without work memory",
                observed_at: 13,
            })
            .unwrap();

        assert!(!settled.replayed);
        assert!(settled.turn_message_id.is_empty());
        assert!(settled.evidence_id.is_empty());
        assert_eq!(work_memory_result_counts(&store), (0, 0));
        assert_eq!(
            settled.dispatch.result_assistant_message_ref.as_deref(),
            Some("provider-assistant-chain-without-memory")
        );
        assert!(settled.dispatch.result_turn_message_id.is_none());
        assert!(settled.dispatch.result_evidence_id.is_none());
        assert_eq!(settled.dispatch.result_settled_at, Some(13));
    }

    #[test]
    fn browser_dispatch_result_settlement_survives_store_reopen() {
        let path = temp_db_path();
        let dispatch_id;
        {
            let mut store = StateStore::open(&path).unwrap();
            let (_endpoint_ref, created_dispatch_id) = applied_submit_fixture(
                &mut store,
                None,
                "persistent browser dispatch",
                "settle-reopen",
            );
            dispatch_id = created_dispatch_id;
            store
                .update_browser_dispatch(BrowserDispatchUpdateInput {
                    dispatch_id: &dispatch_id,
                    expected_generation: 7,
                    delivery_state: BrowserDeliveryState::Applied,
                    generation_owner: Some(7),
                    accepted_user_message_ref: Some("provider-user-reopen"),
                    updated_at: 12,
                })
                .unwrap();
            let session_ref = store
                .browser_dispatch(&dispatch_id)
                .unwrap()
                .unwrap()
                .target_session_ref;
            store
                .settle_browser_dispatch_result(BrowserDispatchResultInput {
                    provider: "chatgpt",
                    session_ref: &session_ref,
                    expected_generation: 7,
                    accepted_user_message_ref: "provider-user-reopen",
                    assistant_message_ref: "provider-assistant-reopen",
                    assistant_text: "durable answer after restart",
                    observed_at: 13,
                })
                .unwrap();
        }

        let reopened = StateStore::open(&path).unwrap();
        let dispatch = reopened.browser_dispatch(&dispatch_id).unwrap().unwrap();
        assert_eq!(dispatch.delivery_state, BrowserDeliveryState::Applied);
        assert_eq!(dispatch.generation_owner, Some(7));
        assert_eq!(
            dispatch.result_assistant_message_ref.as_deref(),
            Some("provider-assistant-reopen")
        );
        assert_eq!(dispatch.result_settled_at, Some(13));
        drop(reopened);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn duplicate_same_text_dispatches_disambiguate_results_by_provider_user_message() {
        const WORK_CHAIN: &str = "wc_dddddddddddddddddddddddddddddddd";
        let mut store = StateStore::open(":memory:").unwrap();
        let (endpoint_ref, session_ref, _) =
            browser_dispatch_fixture(&mut store, 7, "duplicate-text");
        store
            .bind_work_memory(WorkMemoryBindingInput {
                continuity_id: "wm:settle",
                project_ref: "project:settle",
                repo_id: "github.com/whshang/herdr-mcp",
                work_chain_id: WORK_CHAIN,
                provider: "chatgpt",
                account_ref: None,
                space_ref: None,
                session_ref: &session_ref,
                bound_at: 1,
            })
            .unwrap();
        let message = "byte-identical worker instruction";
        let message_digest = sha256_text(message);
        let mut dispatch_ids = Vec::new();
        for (key, request) in [("dup-key-a", "req-a"), ("dup-key-b", "req-b")] {
            let request_digest = sha256_text(request);
            let key_digest = sha256_text(key);
            let required_apps: [&str; 0] = [];
            let BrowserDispatchReservation::Reserved(dispatch) = store
                .reserve_browser_dispatch(BrowserDispatchReserveInput {
                    endpoint_ref: &endpoint_ref,
                    provider: "chatgpt",
                    operation: "browser_dispatch.submit",
                    target_session_ref: &session_ref,
                    request_digest: &request_digest,
                    message_digest: &message_digest,
                    message_canonical_digest: None,
                    reasoning_effort: None,
                    required_apps: &required_apps,
                    expected_generation: 7,
                    idempotency_key_digest: &key_digest,
                    parent_dispatch_id: None,
                    authorization: None,
                    work_chain_id: Some(WORK_CHAIN),
                    lane_id: Some("lane-dup"),
                    created_at: 10,
                })
                .unwrap()
            else {
                panic!("expected distinct dispatches for distinct idempotency keys");
            };
            store
                .update_browser_dispatch(BrowserDispatchUpdateInput {
                    dispatch_id: &dispatch.dispatch_id,
                    expected_generation: 7,
                    delivery_state: BrowserDeliveryState::Applied,
                    generation_owner: Some(7),
                    accepted_user_message_ref: None,
                    updated_at: 11,
                })
                .unwrap();
            dispatch_ids.push(dispatch.dispatch_id);
        }
        assert_ne!(dispatch_ids[0], dispatch_ids[1]);
        store
            .record_browser_dispatch_accepted_message(&dispatch_ids[0], 7, "user-a", 12)
            .unwrap();
        store
            .record_browser_dispatch_accepted_message(&dispatch_ids[1], 7, "user-b", 12)
            .unwrap();

        let a = store
            .settle_browser_dispatch_result(BrowserDispatchResultInput {
                provider: "chatgpt",
                session_ref: &session_ref,
                expected_generation: 7,
                accepted_user_message_ref: "user-a",
                assistant_message_ref: "assistant-a",
                assistant_text: "answer a",
                observed_at: 13,
            })
            .unwrap();
        assert_eq!(a.dispatch.dispatch_id, dispatch_ids[0]);
        assert!(
            store
                .browser_dispatch(&dispatch_ids[1])
                .unwrap()
                .unwrap()
                .result_assistant_message_ref
                .is_none(),
            "a result for user-a must not settle the byte-identical user-b dispatch"
        );
        let b = store
            .settle_browser_dispatch_result(BrowserDispatchResultInput {
                provider: "chatgpt",
                session_ref: &session_ref,
                expected_generation: 7,
                accepted_user_message_ref: "user-b",
                assistant_message_ref: "assistant-b",
                assistant_text: "answer b",
                observed_at: 14,
            })
            .unwrap();
        assert_eq!(b.dispatch.dispatch_id, dispatch_ids[1]);
        assert_eq!(work_memory_result_counts(&store), (2, 2));
    }

    #[test]
    fn browser_dispatch_result_answer_follows_evidence_to_turn_and_rejects_mismatches() {
        const WORK_CHAIN: &str = "wc_abababababababababababababababab";
        let mut store = StateStore::open(":memory:").unwrap();
        let (_endpoint_ref, dispatch_id) = applied_submit_fixture(
            &mut store,
            Some(WORK_CHAIN),
            "answer readback prompt",
            "answer-readback-key",
        );
        let session_ref = store
            .browser_dispatch(&dispatch_id)
            .unwrap()
            .unwrap()
            .target_session_ref;
        store
            .update_browser_dispatch(BrowserDispatchUpdateInput {
                dispatch_id: &dispatch_id,
                expected_generation: 7,
                delivery_state: BrowserDeliveryState::Applied,
                generation_owner: Some(7),
                accepted_user_message_ref: Some("user-msg-1"),
                updated_at: 12,
            })
            .unwrap();
        let settled = store
            .settle_browser_dispatch_result_for_dispatch(
                &dispatch_id,
                BrowserDispatchResultInput {
                    provider: "chatgpt",
                    session_ref: &session_ref,
                    expected_generation: 7,
                    accepted_user_message_ref: "user-msg-1",
                    assistant_message_ref: "assistant-msg-1",
                    assistant_text: "exact settled assistant body",
                    observed_at: 13,
                },
            )
            .unwrap();
        assert_eq!(
            store
                .browser_dispatch_result_answer(&settled.dispatch)
                .unwrap(),
            Some("exact settled assistant body".to_owned())
        );

        let mut mismatched = settled.dispatch.clone();
        mismatched.result_assistant_message_ref = Some("wrong-assistant-ref".to_owned());
        assert_eq!(
            store.browser_dispatch_result_answer(&mismatched).unwrap(),
            None
        );

        let (_endpoint_no_scope, no_scope_id) =
            applied_submit_fixture(&mut store, None, "no scope prompt", "answer-no-scope-key");
        let no_scope_session = store
            .browser_dispatch(&no_scope_id)
            .unwrap()
            .unwrap()
            .target_session_ref;
        store
            .update_browser_dispatch(BrowserDispatchUpdateInput {
                dispatch_id: &no_scope_id,
                expected_generation: 7,
                delivery_state: BrowserDeliveryState::Applied,
                generation_owner: Some(7),
                accepted_user_message_ref: Some("user-msg-no-scope"),
                updated_at: 14,
            })
            .unwrap();
        let no_scope_settled = store
            .settle_browser_dispatch_result_for_dispatch(
                &no_scope_id,
                BrowserDispatchResultInput {
                    provider: "chatgpt",
                    session_ref: &no_scope_session,
                    expected_generation: 7,
                    accepted_user_message_ref: "user-msg-no-scope",
                    assistant_message_ref: "assistant-msg-no-scope",
                    assistant_text: "no continuity scope answer",
                    observed_at: 15,
                },
            )
            .unwrap();
        assert_eq!(
            store
                .browser_dispatch_result_answer(&no_scope_settled.dispatch)
                .unwrap(),
            None
        );
    }

    #[test]
    fn browser_dispatch_result_answer_scope_query_avoids_continuity_chains_scan() {
        const WORK_CHAIN: &str = "wc_cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";
        let mut store = StateStore::open(":memory:").unwrap();

        let plan_sql = format!("EXPLAIN QUERY PLAN {BROWSER_DISPATCH_ANSWER_SCOPE_SQL}");
        let mut stmt = store.conn.prepare(&plan_sql).unwrap();
        let details: Vec<String> = stmt
            .query_map(["chatgpt", "br_test", WORK_CHAIN], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        drop(stmt);
        let plan_text = details.join(" | ");
        assert!(
            !plan_text.contains("SCAN continuity_chains"),
            "unexpected full scan of continuity_chains: {plan_text}"
        );
        assert!(
            plan_text.contains("idx_continuity_provider_session"),
            "expected indexed provider-session lookup: {plan_text}"
        );

        let (_endpoint_ref, dispatch_id) = applied_submit_fixture(
            &mut store,
            Some(WORK_CHAIN),
            "indexed scope prompt",
            "indexed-scope-key",
        );
        let session_ref = store
            .browser_dispatch(&dispatch_id)
            .unwrap()
            .unwrap()
            .target_session_ref;
        store
            .update_browser_dispatch(BrowserDispatchUpdateInput {
                dispatch_id: &dispatch_id,
                expected_generation: 7,
                delivery_state: BrowserDeliveryState::Applied,
                generation_owner: Some(7),
                accepted_user_message_ref: Some("user-msg-idx"),
                updated_at: 12,
            })
            .unwrap();
        let settled = store
            .settle_browser_dispatch_result_for_dispatch(
                &dispatch_id,
                BrowserDispatchResultInput {
                    provider: "chatgpt",
                    session_ref: &session_ref,
                    expected_generation: 7,
                    accepted_user_message_ref: "user-msg-idx",
                    assistant_message_ref: "assistant-msg-idx",
                    assistant_text: "indexed settled answer",
                    observed_at: 13,
                },
            )
            .unwrap();
        assert_eq!(
            store
                .browser_dispatch_result_answer(&settled.dispatch)
                .unwrap(),
            Some("indexed settled answer".to_owned())
        );

        // Inactive chain must fail closed (Ok(None)).
        store
            .conn
            .execute(
                "UPDATE continuity_chains SET status = 'archived' WHERE work_chain_id = ?1",
                [WORK_CHAIN],
            )
            .unwrap();
        assert_eq!(
            store
                .browser_dispatch_result_answer(&settled.dispatch)
                .unwrap(),
            None
        );
    }

    #[test]
    fn browser_dispatch_result_answer_rejects_ambiguous_active_work_chain_across_sessions() {
        const WORK_CHAIN: &str = "wc_dededededededededededededededede";
        let mut store = StateStore::open(":memory:").unwrap();
        let (_endpoint_ref, dispatch_id) = applied_submit_fixture(
            &mut store,
            Some(WORK_CHAIN),
            "multi chain ambiguity prompt",
            "multi-chain-ambiguity-key",
        );
        let session_ref = store
            .browser_dispatch(&dispatch_id)
            .unwrap()
            .unwrap()
            .target_session_ref;
        store
            .update_browser_dispatch(BrowserDispatchUpdateInput {
                dispatch_id: &dispatch_id,
                expected_generation: 7,
                delivery_state: BrowserDeliveryState::Applied,
                generation_owner: Some(7),
                accepted_user_message_ref: Some("user-msg-ambig"),
                updated_at: 12,
            })
            .unwrap();
        let settled = store
            .settle_browser_dispatch_result_for_dispatch(
                &dispatch_id,
                BrowserDispatchResultInput {
                    provider: "chatgpt",
                    session_ref: &session_ref,
                    expected_generation: 7,
                    accepted_user_message_ref: "user-msg-ambig",
                    assistant_message_ref: "assistant-msg-ambig",
                    assistant_text: "ambiguous chain answer",
                    observed_at: 13,
                },
            )
            .unwrap();

        // Add a second active continuity chain with the same work_chain_id bound
        // to a different provider session. Even though the (provider, session_ref)
        // join matches only one chain, the work_chain_id itself is ambiguous and
        // must fail closed (Ok(None)).
        store
            .conn
            .execute(
                "INSERT INTO continuity_chains (
                     continuity_id, title, status, work_chain_id, created_at, updated_at
                 ) VALUES ('cnt_sibling_ambig', 'sibling', 'active', ?1, 20, 20)",
                [WORK_CHAIN],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO continuity_provider_bindings (
                     continuity_id, provider, account_ref, space_ref, session_ref, bound_at
                 ) VALUES ('cnt_sibling_ambig', 'chatgpt', '', '', 'br_other_session', 20)",
                [],
            )
            .unwrap();
        assert_eq!(
            store
                .browser_dispatch_result_answer(&settled.dispatch)
                .unwrap(),
            None
        );

        // Archiving the sibling active chain restores unambiguous ownership.
        store
            .conn
            .execute(
                "UPDATE continuity_chains SET status = 'archived' WHERE continuity_id = 'cnt_sibling_ambig'",
                [],
            )
            .unwrap();
        assert_eq!(
            store
                .browser_dispatch_result_answer(&settled.dispatch)
                .unwrap(),
            Some("ambiguous chain answer".to_owned())
        );
    }

    #[test]
    fn mark_browser_dispatch_stopped_from_child_never_overwrites_settled_dispatch() {
        const WORK_CHAIN: &str = "wc_cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";
        let mut store = StateStore::open(":memory:").unwrap();
        let (endpoint_ref, dispatch_id) = applied_submit_fixture(
            &mut store,
            Some(WORK_CHAIN),
            "already settled stop check",
            "settled-stop-guard-key",
        );
        let session_ref = store
            .browser_dispatch(&dispatch_id)
            .unwrap()
            .unwrap()
            .target_session_ref;
        store
            .update_browser_dispatch(BrowserDispatchUpdateInput {
                dispatch_id: &dispatch_id,
                expected_generation: 7,
                delivery_state: BrowserDeliveryState::Applied,
                generation_owner: Some(7),
                accepted_user_message_ref: Some("user-msg-stop-guard"),
                updated_at: 12,
            })
            .unwrap();
        store
            .settle_browser_dispatch_result_for_dispatch(
                &dispatch_id,
                BrowserDispatchResultInput {
                    provider: "chatgpt",
                    session_ref: &session_ref,
                    expected_generation: 7,
                    accepted_user_message_ref: "user-msg-stop-guard",
                    assistant_message_ref: "assistant-msg-stop-guard",
                    assistant_text: "settled before stop",
                    observed_at: 13,
                },
            )
            .unwrap();

        let stop_req_digest = sha256_text("req-stop-guard");
        let empty_digest = sha256_text("");
        let stop_key_digest = sha256_text("key-stop-guard");
        let BrowserDispatchReservation::Reserved(stop_child) = store
            .reserve_browser_dispatch(BrowserDispatchReserveInput {
                endpoint_ref: &endpoint_ref,
                provider: "chatgpt",
                operation: "browser_dispatch.stop",
                target_session_ref: &session_ref,
                request_digest: &stop_req_digest,
                message_digest: &empty_digest,
                message_canonical_digest: Some(&empty_digest),
                reasoning_effort: None,
                required_apps: &[],
                expected_generation: 7,
                idempotency_key_digest: &stop_key_digest,
                parent_dispatch_id: Some(&dispatch_id),
                authorization: None,
                work_chain_id: Some(WORK_CHAIN),
                lane_id: Some("lane-settle"),
                created_at: 14,
            })
            .unwrap()
        else {
            panic!("expected reserved stop child");
        };
        store
            .update_browser_dispatch(BrowserDispatchUpdateInput {
                dispatch_id: &stop_child.dispatch_id,
                expected_generation: 7,
                delivery_state: BrowserDeliveryState::Stopped,
                generation_owner: Some(7),
                accepted_user_message_ref: None,
                updated_at: 15,
            })
            .unwrap();

        let parent_after = store
            .mark_browser_dispatch_stopped_from_child(&stop_child.dispatch_id, 16)
            .unwrap();
        assert_eq!(parent_after.delivery_state, BrowserDeliveryState::Applied);
        assert_eq!(parent_after.result_settled_at, Some(13));
        assert_eq!(
            parent_after.result_assistant_message_ref.as_deref(),
            Some("assistant-msg-stop-guard")
        );
        assert_eq!(
            store
                .update_browser_dispatch(BrowserDispatchUpdateInput {
                    dispatch_id: &dispatch_id,
                    expected_generation: 7,
                    delivery_state: BrowserDeliveryState::Stopped,
                    generation_owner: Some(7),
                    accepted_user_message_ref: None,
                    updated_at: 17,
                })
                .unwrap_err(),
            "browser_dispatch_already_settled"
        );
        assert_eq!(
            store
                .update_browser_dispatch(BrowserDispatchUpdateInput {
                    dispatch_id: &stop_child.dispatch_id,
                    expected_generation: 7,
                    delivery_state: BrowserDeliveryState::Applied,
                    generation_owner: Some(7),
                    accepted_user_message_ref: None,
                    updated_at: 18,
                })
                .unwrap_err(),
            "browser_dispatch_already_settled"
        );
        assert_eq!(work_memory_result_counts(&store), (1, 1));
    }

    #[test]
    fn browser_session_materialization_fails_closed_on_identity_ambiguity() {
        let path = temp_db_path();
        let mut store = StateStore::open(&path).unwrap();
        let (endpoint_ref, session_a, session_b) =
            browser_dispatch_fixture(&mut store, 7, "materialize-scope");
        let account_ref = store
            .browser_resource(&session_a)
            .unwrap()
            .unwrap()
            .parent_ref
            .unwrap();
        let wrong_account = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &endpoint_ref,
                provider: "chatgpt",
                kind: "account",
                parent_ref: None,
                native_identity: "materialize-scope-wrong-account",
                display_label: None,
                observation_generation: 7,
                observed_at: 6,
            })
            .unwrap();
        let wrong_session = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &endpoint_ref,
                provider: "chatgpt",
                kind: "session",
                parent_ref: Some(&wrong_account.resource_ref),
                native_identity: "materialize-scope-wrong-session",
                display_label: None,
                observation_generation: 7,
                observed_at: 7,
            })
            .unwrap();
        for (session_ref, url) in [
            (&wrong_session.resource_ref, "https://chatgpt.com/c/wrong"),
            (&session_a, "https://chatgpt.com/c/a"),
            (&session_b, "https://chatgpt.com/c/b"),
        ] {
            store
                .upsert_browser_resource_locator(session_ref, url, 7, 8)
                .unwrap();
        }
        let BrowserSessionReservation::Reserved(reservation) = store
            .reserve_browser_session(BrowserSessionReservationInput {
                endpoint_ref: &endpoint_ref,
                provider: "chatgpt",
                account_ref: &account_ref,
                space_ref: None,
                display_label: "Lane scope",
                expected_generation: 7,
                idempotency_key_digest: &sha256_text("materialize-scope-key"),
                request_digest: &sha256_text("materialize-scope-request"),
                created_at: 10,
                expires_at: 10_000,
            })
            .unwrap()
        else {
            panic!("expected a reserved browser session");
        };
        assert_eq!(
            store
                .materialize_browser_session_reservation(
                    &reservation.reservation_ref,
                    &wrong_session.resource_ref,
                    11,
                )
                .unwrap_err(),
            "browser_session_materialization_scope_mismatch"
        );
        let materialized = store
            .materialize_browser_session_reservation(&reservation.reservation_ref, &session_a, 12)
            .unwrap();
        assert_eq!(
            materialized.session_ref.as_deref(),
            Some(session_a.as_str())
        );
        assert_eq!(
            store
                .materialize_browser_session_reservation(
                    &reservation.reservation_ref,
                    &session_b,
                    15,
                )
                .unwrap_err(),
            "browser_session_materialization_conflict"
        );
    }

    #[test]
    fn browser_session_reservation_accepted_message_survives_delivery_replay() {
        let path = temp_db_path();
        let (endpoint_ref, session_ref, reservation_ref);
        let accepted = "provider-first-assignment-user";
        {
            let mut store = StateStore::open(&path).unwrap();
            let (fixture_endpoint, fixture_session, _) =
                browser_dispatch_fixture(&mut store, 7, "reservation-crash");
            endpoint_ref = fixture_endpoint;
            session_ref = fixture_session;
            let account_ref = store
                .browser_resource(&session_ref)
                .unwrap()
                .unwrap()
                .parent_ref;
            store
                .upsert_browser_resource_locator(
                    &session_ref,
                    "https://chatgpt.com/c/reservation-crash",
                    7,
                    2,
                )
                .unwrap();
            let BrowserSessionReservation::Reserved(reservation) = store
                .reserve_browser_session(BrowserSessionReservationInput {
                    endpoint_ref: &endpoint_ref,
                    provider: "chatgpt",
                    account_ref: account_ref.as_deref().unwrap(),
                    space_ref: None,
                    display_label: "reservation-crash",
                    expected_generation: 7,
                    idempotency_key_digest: &sha256_text("reservation-key"),
                    request_digest: &sha256_text("reservation-request"),
                    created_at: 10,
                    expires_at: 10_000,
                })
                .unwrap()
            else {
                panic!("expected a reserved browser session");
            };
            reservation_ref = reservation.reservation_ref;
            let accepted_uncertain = store
                .update_browser_session_reservation_delivery(
                    &reservation_ref,
                    7,
                    BrowserDeliveryState::Uncertain,
                    Some(accepted),
                    11,
                )
                .unwrap();
            assert_eq!(accepted_uncertain.delivery_state, "uncertain");
            assert_eq!(
                accepted_uncertain.accepted_user_message_ref.as_deref(),
                Some(accepted)
            );
            store
                .materialize_browser_session_reservation(&reservation_ref, &session_ref, 12)
                .unwrap();
            let applied = store
                .update_browser_session_reservation_delivery(
                    &reservation_ref,
                    7,
                    BrowserDeliveryState::Applied,
                    None,
                    13,
                )
                .unwrap();
            assert_eq!(applied.accepted_user_message_ref.as_deref(), Some(accepted));
            // A conflicting accepted ref for the same reservation fails closed.
            assert_eq!(
                store
                    .update_browser_session_reservation_delivery(
                        &reservation_ref,
                        7,
                        BrowserDeliveryState::Applied,
                        Some("different-user"),
                        14,
                    )
                    .unwrap_err(),
                "browser_session_accepted_message_conflict"
            );
        }
        // Reopen: the accepted ref survives the crash window and is carried into
        // the synthesized dispatch by the caller (browser_session_create_success).
        {
            let mut reopened = StateStore::open(&path).unwrap();
            let reservation = reopened
                .browser_session_reservation(&reservation_ref)
                .unwrap()
                .unwrap();
            assert_eq!(reservation.delivery_state, "applied");
            assert_eq!(
                reservation.accepted_user_message_ref.as_deref(),
                Some(accepted)
            );
            let request_digest = sha256_text("synthesized-request");
            let message_digest = sha256_text("synthesized message");
            let key_digest = sha256_text("reservation-key");
            let required_apps: [&str; 0] = [];
            let BrowserDispatchReservation::Reserved(dispatch) = reopened
                .reserve_browser_dispatch(BrowserDispatchReserveInput {
                    endpoint_ref: &endpoint_ref,
                    provider: "chatgpt",
                    operation: "browser_dispatch.submit",
                    target_session_ref: &session_ref,
                    request_digest: &request_digest,
                    message_digest: &message_digest,
                    message_canonical_digest: None,
                    reasoning_effort: None,
                    required_apps: &required_apps,
                    expected_generation: 7,
                    idempotency_key_digest: &key_digest,
                    parent_dispatch_id: None,
                    authorization: None,
                    work_chain_id: None,
                    lane_id: None,
                    created_at: 20,
                })
                .unwrap()
            else {
                panic!("expected synthesized dispatch");
            };
            reopened
                .update_browser_dispatch(BrowserDispatchUpdateInput {
                    dispatch_id: &dispatch.dispatch_id,
                    expected_generation: 7,
                    delivery_state: BrowserDeliveryState::Applied,
                    generation_owner: Some(7),
                    accepted_user_message_ref: None,
                    updated_at: 21,
                })
                .unwrap();
            let carried = reopened
                .record_browser_dispatch_accepted_message(
                    &dispatch.dispatch_id,
                    7,
                    reservation.accepted_user_message_ref.as_deref().unwrap(),
                    22,
                )
                .unwrap();
            assert_eq!(carried.accepted_user_message_ref.as_deref(), Some(accepted));
        }
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn browser_registration_and_tool_bridge_changes_preserve_epoch_4_consent() {
        const DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        for legacy_consent in [None, Some(false), Some(true)] {
            let path = temp_db_path();
            let endpoint_ref;
            {
                let mut store = StateStore::open(&path).unwrap();
                let endpoint = store
                    .register_browser_endpoint(BrowserEndpointRegistrationInput {
                        device_id: DEVICE,
                        profile_seed: "rollback-consent-profile-seed",
                        browser_family: "chrome",
                        extension_version: "1.1.0",
                        observed_at: 10,
                    })
                    .unwrap();
                endpoint_ref = endpoint.endpoint_ref;
                assert!(endpoint.webchat_control_allowed);

                // Frozen v1.0.3 consent writer: only this legacy user action
                // establishes an explicit WebChat grant or deny.
                if let Some(allowed) = legacy_consent {
                    assert_eq!(
                        store
                            .conn
                            .execute(
                                "UPDATE browser_endpoints
                                 SET webchat_control_allowed = ?2,
                                     tool_bridge_allowed = ?3,
                                     tool_bridge_mutation_allowed = ?4,
                                     consent_revision = consent_revision + 1,
                                     last_observed_at = MAX(last_observed_at, ?5)
                                 WHERE endpoint_ref = ?1 AND consent_revision = ?6",
                                params![endpoint_ref, i64::from(allowed), 0, 0, 11, 0],
                            )
                            .unwrap(),
                        1
                    );
                }
                let expected_revision = i64::from(legacy_consent.is_some());
                let registered = store
                    .register_browser_endpoint(BrowserEndpointRegistrationInput {
                        device_id: DEVICE,
                        profile_seed: "rollback-consent-profile-seed",
                        browser_family: "ego",
                        extension_version: "1.1.1",
                        observed_at: 12,
                    })
                    .unwrap();
                assert_eq!(registered.endpoint_ref, endpoint_ref);
                assert_eq!(registered.browser_family, "ego");
                assert_eq!(registered.extension_version, "1.1.1");
                assert_eq!(registered.consent_revision, expected_revision);
                assert!(registered.webchat_control_allowed);
                let read_epoch_4 = || {
                    store
                        .conn
                        .query_row(
                            "SELECT webchat_control_allowed FROM browser_endpoints
                             WHERE endpoint_ref = ?1",
                            params![endpoint_ref],
                            |row| Ok(row.get::<_, i64>(0)? != 0),
                        )
                        .unwrap()
                };
                assert_eq!(read_epoch_4(), legacy_consent.unwrap_or(false));

                // Both compatibility payload values must leave rollback consent
                // untouched while the supported 1.1 Tool Bridge switches work.
                for (offset, compatibility_value) in [true, false].into_iter().enumerate() {
                    let consent = store
                        .set_browser_endpoint_consent(BrowserEndpointConsentInput {
                            endpoint_ref: &endpoint_ref,
                            expected_revision: expected_revision + offset as i64,
                            webchat_control_allowed: compatibility_value,
                            tool_bridge_allowed: compatibility_value,
                            tool_bridge_mutation_allowed: compatibility_value,
                            observed_at: 13 + offset as i64,
                        })
                        .unwrap();
                    assert!(consent.webchat_control_allowed);
                    assert_eq!(consent.tool_bridge_allowed, compatibility_value);
                    assert_eq!(consent.tool_bridge_mutation_allowed, compatibility_value);
                    assert_eq!(
                        consent.consent_revision,
                        expected_revision + offset as i64 + 1
                    );
                    assert_eq!(
                        store
                            .conn
                            .query_row(
                                "SELECT webchat_control_allowed FROM browser_endpoints
                                 WHERE endpoint_ref = ?1",
                                params![endpoint_ref],
                                |row| row.get::<_, i64>(0),
                            )
                            .unwrap(),
                        i64::from(legacy_consent.unwrap_or(false))
                    );
                }
            }
            // A separate SQLite connection represents rollback without a DB
            // restore. Epoch 4 uses this exact boolean decoding rule.
            let epoch_4 = Connection::open(&path).unwrap();
            let allowed = epoch_4
                .query_row(
                    "SELECT webchat_control_allowed FROM browser_endpoints
                     WHERE endpoint_ref = ?1",
                    params![endpoint_ref],
                    |row| Ok(row.get::<_, i64>(0)? != 0),
                )
                .unwrap();
            assert_eq!(allowed, legacy_consent.unwrap_or(false));
            drop(epoch_4);
            let reopened = StateStore::open(&path).unwrap();
            assert!(
                reopened
                    .browser_endpoint(&endpoint_ref)
                    .unwrap()
                    .unwrap()
                    .webchat_control_allowed
            );
            assert!(reopened.browser_endpoints(64).unwrap()[0].webchat_control_allowed);
            drop(reopened);
            std::fs::remove_file(&path).ok();
            std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
            std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
        }
    }

    #[test]
    fn browser_registry_is_local_opaque_fenced_and_fail_closed() {
        const DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        const PROFILE_SEED: &str = "profile-seed-0123456789abcdef";
        let mut store = StateStore::open(":memory:").unwrap();

        let endpoint = store
            .register_browser_endpoint(BrowserEndpointRegistrationInput {
                device_id: DEVICE,
                profile_seed: PROFILE_SEED,
                browser_family: "chrome",
                extension_version: "0.1.90",
                observed_at: 10,
            })
            .unwrap();
        assert!(endpoint.endpoint_ref.starts_with("bep_"));
        assert!(!endpoint.endpoint_ref.contains(PROFILE_SEED));
        assert_eq!(endpoint.device_id, DEVICE);
        assert!(endpoint.webchat_control_allowed);
        assert!(!endpoint.tool_bridge_allowed);
        assert!(!endpoint.tool_bridge_mutation_allowed);

        assert_eq!(endpoint.consent_revision, 0);

        // CAS conflict when expected_revision does not match current revision.
        assert_eq!(
            store
                .set_browser_endpoint_consent(BrowserEndpointConsentInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    expected_revision: 5,
                    webchat_control_allowed: true,
                    tool_bridge_allowed: true,
                    tool_bridge_mutation_allowed: true,
                    observed_at: 11,
                })
                .unwrap_err(),
            "browser_consent_cas_conflict"
        );

        // Tool Bridge consent mutation from revision 0 -> 1 keeps WebChat control enabled.
        let consent = store
            .set_browser_endpoint_consent(BrowserEndpointConsentInput {
                endpoint_ref: &endpoint.endpoint_ref,
                expected_revision: 0,
                webchat_control_allowed: true,
                tool_bridge_allowed: true,
                tool_bridge_mutation_allowed: true,
                observed_at: 11,
            })
            .unwrap();
        assert!(consent.webchat_control_allowed);
        assert!(consent.tool_bridge_allowed);
        assert!(consent.tool_bridge_mutation_allowed);
        assert_eq!(consent.consent_revision, 1);

        // A legacy false WebChat field leaves the 1.1 enabled projection unchanged.
        let consent_off = store
            .set_browser_endpoint_consent(BrowserEndpointConsentInput {
                endpoint_ref: &endpoint.endpoint_ref,
                expected_revision: 1,
                webchat_control_allowed: false,
                tool_bridge_allowed: false,
                tool_bridge_mutation_allowed: false,
                observed_at: 12,
            })
            .unwrap();
        assert!(consent_off.webchat_control_allowed);
        assert_eq!(consent_off.consent_revision, 2);

        // A stale revision still fails closed and cannot overwrite the newer Tool Bridge state.
        assert_eq!(
            store
                .set_browser_endpoint_consent(BrowserEndpointConsentInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    expected_revision: 1,
                    webchat_control_allowed: true,
                    tool_bridge_allowed: true,
                    tool_bridge_mutation_allowed: false,
                    observed_at: 13,
                })
                .unwrap_err(),
            "browser_consent_cas_conflict"
        );
        // Verify the current WebChat projection remains enabled.
        let current_ep = store
            .browser_endpoint(&endpoint.endpoint_ref)
            .unwrap()
            .unwrap();
        assert!(current_ep.webchat_control_allowed);
        assert_eq!(current_ep.consent_revision, 2);

        // Valid widening with current revision 2 -> 3
        let consent_widen = store
            .set_browser_endpoint_consent(BrowserEndpointConsentInput {
                endpoint_ref: &endpoint.endpoint_ref,
                expected_revision: 2,
                webchat_control_allowed: true,
                tool_bridge_allowed: true,
                tool_bridge_mutation_allowed: true,
                observed_at: 14,
            })
            .unwrap();
        assert!(consent_widen.webchat_control_allowed);
        assert_eq!(consent_widen.consent_revision, 3);

        assert_eq!(
            store
                .set_browser_endpoint_consent(BrowserEndpointConsentInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    expected_revision: 3,
                    webchat_control_allowed: false,
                    tool_bridge_allowed: false,
                    tool_bridge_mutation_allowed: true,
                    observed_at: 15,
                })
                .unwrap_err(),
            "browser_consent_hierarchy_invalid"
        );

        // Re-registration is idempotent and never resets locally granted consent or revision.
        let re_registered = store
            .register_browser_endpoint(BrowserEndpointRegistrationInput {
                device_id: DEVICE,
                profile_seed: PROFILE_SEED,
                browser_family: "chrome",
                extension_version: "0.1.91",
                observed_at: 16,
            })
            .unwrap();
        assert_eq!(re_registered.endpoint_ref, endpoint.endpoint_ref);
        assert!(re_registered.tool_bridge_mutation_allowed);
        assert_eq!(re_registered.consent_revision, 3);
        assert_eq!(re_registered.extension_version, "0.1.91");

        // Browser product is observed metadata, not endpoint identity. A native
        // host that learns the real parent browser may correct a legacy
        // hard-coded family without rotating the endpoint or resetting consent.
        let migrated_family = store
            .register_browser_endpoint(BrowserEndpointRegistrationInput {
                device_id: DEVICE,
                profile_seed: PROFILE_SEED,
                browser_family: "ego",
                extension_version: "0.1.92",
                observed_at: 17,
            })
            .unwrap();
        assert_eq!(migrated_family.endpoint_ref, endpoint.endpoint_ref);
        assert_eq!(migrated_family.browser_family, "ego");
        assert_eq!(migrated_family.consent_revision, 3);
        assert!(migrated_family.tool_bridge_mutation_allowed);

        // Provider capabilities: allowlist only. Secret-like payloads that carry no
        // usable `operations` list, unknown operations, and wrong shapes fail closed.
        // Sibling keys next to a valid `operations` list are dropped, not persisted.
        for forbidden in [
            r#"{"apiKey":"secret-123"}"#,
            r#"{"password":"hunter2"}"#,
            r#"{"account_id":"user_123"}"#,
            r#"{"token":"tok_123"}"#,
            r#"{"unknown_looking_sibling":true}"#,
            r#"{"operations":["unknown.op"]}"#,
            r#"{"operations":[123]}"#,
            r#"{"operations":"not_an_array"}"#,
        ] {
            assert_eq!(
                store
                    .observe_browser_provider(BrowserProviderObservationInput {
                        endpoint_ref: &endpoint.endpoint_ref,
                        provider: "chatgpt",
                        adapter_protocol_version: 1,
                        observation_generation: 1,
                        capabilities_json: forbidden,
                        observed_at: 19,
                    })
                    .unwrap_err(),
                "browser_capabilities_invalid",
                "failed to reject forbidden capability: {forbidden}"
            );
        }

        let state_v1 = store
            .observe_browser_provider(BrowserProviderObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider: "chatgpt",
                adapter_protocol_version: 1,
                observation_generation: 1,
                capabilities_json: r#"{ "operations": ["space.list", "identity.inspect"] }"#,
                observed_at: 20,
            })
            .unwrap();
        assert_eq!(state_v1.observation_generation, 1);
        assert_eq!(
            state_v1.capabilities_json,
            r#"{"operations":["identity.inspect","space.list"]}"#
        );
        let replay = store
            .observe_browser_provider(BrowserProviderObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider: "chatgpt",
                adapter_protocol_version: 1,
                observation_generation: 1,
                capabilities_json: r#"{"operations":["identity.inspect","space.list"]}"#,
                observed_at: 21,
            })
            .unwrap();
        assert_eq!(
            replay, state_v1,
            "same generation + same state is replay-safe"
        );
        assert_eq!(
            store
                .observe_browser_provider(BrowserProviderObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    adapter_protocol_version: 1,
                    observation_generation: 1,
                    capabilities_json: r#"{"operations":["identity.inspect"]}"#,
                    observed_at: 22,
                })
                .unwrap_err(),
            "stale_capability_generation"
        );

        let account = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider: "chatgpt",
                kind: "account",
                parent_ref: None,
                native_identity: "acct-native-123",
                display_label: Some("Work account"),
                observation_generation: 1,
                observed_at: 30,
            })
            .unwrap();
        assert!(account.resource_ref.starts_with("br_"));
        assert_ne!(account.native_identity_sha256, "acct-native-123");
        assert_eq!(account.parent_ref, None);
        assert_eq!(
            store
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "account",
                    parent_ref: None,
                    native_identity: "https://chatgpt.com/raw/account",
                    display_label: None,
                    observation_generation: 1,
                    observed_at: 31,
                })
                .unwrap_err(),
            "browser_native_identity_invalid"
        );
        assert_eq!(
            store
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "space",
                    parent_ref: None,
                    native_identity: "space-without-account",
                    display_label: None,
                    observation_generation: 1,
                    observed_at: 32,
                })
                .unwrap_err(),
            "browser_resource_parent_required"
        );
        let space = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider: "chatgpt",
                kind: "space",
                parent_ref: Some(&account.resource_ref),
                native_identity: "project-native-456",
                display_label: Some("Herdr"),
                observation_generation: 1,
                observed_at: 33,
            })
            .unwrap();
        let session = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider: "chatgpt",
                kind: "session",
                parent_ref: Some(&space.resource_ref),
                native_identity: "conversation-native-789",
                display_label: Some("Alpha 3"),
                observation_generation: 1,
                observed_at: 34,
            })
            .unwrap();
        assert_eq!(
            session.parent_ref.as_deref(),
            Some(space.resource_ref.as_str())
        );

        // Same label is not silently guessed; resource identity remains the native opaque digest.
        let _other = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider: "chatgpt",
                kind: "session",
                parent_ref: Some(&space.resource_ref),
                native_identity: "conversation-native-other",
                display_label: Some("Alpha 3"),
                observation_generation: 1,
                observed_at: 35,
            })
            .unwrap();
        assert_eq!(
            store
                .resolve_browser_resource(BrowserResourceResolveInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&space.resource_ref),
                    display_label: Some("Alpha 3"),
                    expected_observation_generation: Some(1),
                })
                .unwrap_err(),
            "browser_resource_ambiguous"
        );
        assert_eq!(
            store
                .resolve_browser_resource(BrowserResourceResolveInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&space.resource_ref),
                    display_label: Some("missing"),
                    expected_observation_generation: Some(1),
                })
                .unwrap_err(),
            "browser_resource_not_found"
        );

        let state_v2 = store
            .observe_browser_provider(BrowserProviderObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider: "chatgpt",
                adapter_protocol_version: 1,
                observation_generation: 2,
                capabilities_json: r#"{"operations":["identity.inspect","space.create","space.list"]}"#,
                observed_at: 40,
            })
            .unwrap();
        assert_eq!(state_v2.observation_generation, 2);
        assert_eq!(
            store
                .resolve_browser_resource(BrowserResourceResolveInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&space.resource_ref),
                    display_label: Some("Alpha 3"),
                    expected_observation_generation: Some(1),
                })
                .unwrap_err(),
            "stale_capability_generation"
        );
        assert_eq!(
            store
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&space.resource_ref),
                    native_identity: "conversation-native-new-generation",
                    display_label: None,
                    observation_generation: 1,
                    observed_at: 41,
                })
                .unwrap_err(),
            "stale_capability_generation"
        );
        assert_eq!(
            store
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&space.resource_ref),
                    native_identity: "conversation-native-new-generation",
                    display_label: None,
                    observation_generation: 2,
                    observed_at: 42,
                })
                .unwrap_err(),
            "stale_capability_generation",
            "a parent observed under generation 1 must be re-observed before generation-2 children"
        );

        // The schema contains no field capable of persisting either raw local secret.
        let endpoint_columns = store
            .conn
            .prepare("PRAGMA table_info(browser_endpoints)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let resource_columns = store
            .conn
            .prepare("PRAGMA table_info(browser_resources)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(!endpoint_columns.iter().any(|name| name.contains("seed")));
        assert!(
            !resource_columns
                .iter()
                .any(|name| name == "native_identity")
        );
    }

    #[test]
    fn browser_provider_capabilities_store_only_allowlisted_adapter_metadata() {
        let adapter_shape = r#"{"schema_version":1,"operations":["composer.submit","session.create","generation.status","generation.stop","session.archive","session.inspect","session.open","composer.select_tool"],"input_modalities":["text"],"output_modalities":["text"],"limits":{"attachment_count":{"status":"known","max":0,"authority":"browser_control_v1"},"provider_message_chars":{"status":"unknown","authority":"provider"},"provider_response_timeout_ms":{"status":"unknown","authority":"provider"},"provider_model_reasoning_combinations":{"status":"unknown","authority":"provider"}},"apiKey":"must-not-be-persisted"}"#;
        let normalized = normalize_browser_capabilities(adapter_shape).unwrap();
        let normalized_value: serde_json::Value = serde_json::from_str(&normalized).unwrap();
        assert_eq!(normalized_value["schema_version"], 1);
        assert_eq!(
            normalized_value["input_modalities"],
            serde_json::json!(["text"])
        );
        assert_eq!(
            normalized_value["output_modalities"],
            serde_json::json!(["text"])
        );
        assert_eq!(
            normalized_value["limits"]["attachment_count"]["status"],
            "known"
        );
        assert_eq!(normalized_value["limits"]["attachment_count"]["max"], 0);
        assert_eq!(
            normalized_value["limits"]["provider_message_chars"]["status"],
            "unknown"
        );
        assert!(!normalized.contains("apiKey"));
        assert_eq!(
            normalize_browser_capabilities(r#"{"operations":[]}"#).unwrap(),
            r#"{"operations":[]}"#
        );
        // Duplicates collapse and legacy operation-only snapshots remain stable.
        assert_eq!(
            normalize_browser_capabilities(
                r#"{"operations":["session.create","session.create","space.list"]}"#
            )
            .unwrap(),
            r#"{"operations":["session.create","space.list"]}"#
        );
        for invalid in [
            r#"{}"#,
            r#"{"schema_version":1,"input_modalities":["text"]}"#,
            r#"{"operations":"session.create"}"#,
            r#"{"operations":[1]}"#,
            r#"{"operations":["unknown.operation"]}"#,
            r#"{"schema_version":1,"operations":["session.create"],"input_modalities":"text"}"#,
            r#"{"schema_version":1,"operations":["session.create"],"limits":{"attachment_count":{"status":"known","authority":"browser_control_v1"}}}"#,
            r#"{"schema_version":1,"operations":["session.create"],"limits":{"provider_model_reasoning_combinations":{"status":"known","authority":"provider"}}}"#,
            r#""not-an-object""#,
            r#"[]"#,
            r#"null"#,
        ] {
            assert_eq!(
                normalize_browser_capabilities(invalid).unwrap_err(),
                "browser_capabilities_invalid",
                "must reject {invalid}"
            );
        }
        let too_many = format!(
            r#"{{"operations":[{}]}}"#,
            (0..65)
                .map(|_| r#""session.create""#)
                .collect::<Vec<_>>()
                .join(",")
        );
        assert_eq!(
            normalize_browser_capabilities(&too_many).unwrap_err(),
            "browser_capabilities_invalid"
        );
        let oversized = format!(
            r#"{{"operations":["session.create"],"padding":"{}"}}"#,
            "x".repeat(17 * 1024)
        );
        assert_eq!(
            normalize_browser_capabilities(&oversized).unwrap_err(),
            "browser_capabilities_invalid"
        );
    }

    #[test]
    fn browser_canonical_url_lookup_is_fail_closed_on_multiple_sessions() {
        const DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        const URL: &str =
            "https://chatgpt.com/g/g-p-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/c/conversation-1";

        fn observe_session(
            store: &mut StateStore,
            seed: &str,
            identity: &str,
            observed_at: i64,
        ) -> String {
            let endpoint = store
                .register_browser_endpoint(BrowserEndpointRegistrationInput {
                    device_id: DEVICE,
                    profile_seed: seed,
                    browser_family: "ego",
                    extension_version: "0.1.91",
                    observed_at,
                })
                .unwrap();
            store
                .observe_browser_provider(BrowserProviderObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    adapter_protocol_version: 1,
                    observation_generation: observed_at,
                    capabilities_json: r#"{"operations":["session.inspect"]}"#,
                    observed_at,
                })
                .unwrap();
            let account_identity = format!("{identity}-account");
            let account = store
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "account",
                    parent_ref: None,
                    native_identity: &account_identity,
                    display_label: None,
                    observation_generation: observed_at,
                    observed_at,
                })
                .unwrap();
            let session = store
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&account.resource_ref),
                    native_identity: identity,
                    display_label: None,
                    observation_generation: observed_at,
                    observed_at,
                })
                .unwrap();
            store
                .upsert_browser_resource_locator(
                    &session.resource_ref,
                    URL,
                    observed_at,
                    observed_at,
                )
                .unwrap();
            session.resource_ref
        }

        let mut store = StateStore::open(":memory:").unwrap();
        let older = observe_session(&mut store, "seed-old-endpoint", "conversation-old", 100);
        assert_eq!(
            store
                .browser_session_ref_for_canonical_url(URL)
                .unwrap()
                .as_deref(),
            Some(older.as_str())
        );
        // A second distinct session observing the same canonical URL is ambiguous at
        // once, regardless of how much newer its observation is. Recency must never
        // break the tie, so a stricter timestamp here must still fail closed.
        let newer = observe_session(&mut store, "seed-new-endpoint", "conversation-new", 200);
        assert!(!newer.is_empty());
        assert_eq!(
            store
                .browser_session_ref_for_canonical_url(URL)
                .unwrap_err(),
            "browser_canonical_url_ambiguous"
        );
        // Re-observing the same single session under the same URL is not an ambiguity,
        // and a late lower-timestamp locator must not change the single-session answer.
        let mut store = StateStore::open(":memory:").unwrap();
        let singleton =
            observe_session(&mut store, "seed-only-endpoint", "conversation-single", 300);
        store
            .upsert_browser_resource_locator(&singleton, URL, 300, 150)
            .unwrap();
        assert_eq!(
            store
                .browser_session_ref_for_canonical_url(URL)
                .unwrap()
                .as_deref(),
            Some(singleton.as_str())
        );
        // A second distinct session on the same URL stays fail-closed even when it ties
        // the newest observation.
        observe_session(&mut store, "seed-tied-endpoint", "conversation-tied", 300);
        assert_eq!(
            store
                .browser_session_ref_for_canonical_url(URL)
                .unwrap_err(),
            "browser_canonical_url_ambiguous"
        );
        assert_eq!(
            store
                .browser_session_ref_for_canonical_url("https://chatgpt.com/c/never-observed")
                .unwrap(),
            None
        );
    }

    /// Register one provider account generation on `profile_seed`'s endpoint the
    /// way an account identity change looks on a single browser profile: a new
    /// account-scoped Space and the same conversation native identity. Returns
    /// the endpoint ref and the session locator owner.
    fn observe_browser_session_url(
        store: &mut StateStore,
        provider: &str,
        profile_seed: &str,
        generation: i64,
        account_identity: &str,
        url: &str,
        observed_at: i64,
    ) -> (String, String) {
        let endpoint = store
            .register_browser_endpoint(BrowserEndpointRegistrationInput {
                device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                profile_seed,
                browser_family: "ego",
                extension_version: "0.1.91",
                observed_at,
            })
            .unwrap();
        store
            .observe_browser_provider(BrowserProviderObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider,
                adapter_protocol_version: 1,
                observation_generation: generation,
                capabilities_json: r#"{"operations":["session.inspect"]}"#,
                observed_at,
            })
            .unwrap();
        let account = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider,
                kind: "account",
                parent_ref: None,
                native_identity: account_identity,
                display_label: None,
                observation_generation: generation,
                observed_at,
            })
            .unwrap();
        let space = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider,
                kind: "space",
                parent_ref: Some(&account.resource_ref),
                native_identity: &format!("{account_identity}-space"),
                display_label: None,
                observation_generation: generation,
                observed_at,
            })
            .unwrap();
        let session = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider,
                kind: "session",
                parent_ref: Some(&space.resource_ref),
                native_identity: "shared-conversation",
                display_label: None,
                observation_generation: generation,
                observed_at,
            })
            .unwrap();
        store
            .upsert_browser_resource_locator(&session.resource_ref, url, generation, observed_at)
            .unwrap();
        (endpoint.endpoint_ref, session.resource_ref)
    }

    #[test]
    fn retiring_stale_browser_session_locators_resolves_the_current_generation_session() {
        const PROFILE_SEED: &str = "seed-shared-endpoint";
        const URL: &str = "https://chatgpt.com/g/g-p-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/c/6adafccc-88a4-83e9-9917-968bae77e514";

        let mut store = StateStore::open(":memory:").unwrap();
        let (_, account_a_session) = observe_browser_session_url(
            &mut store,
            "chatgpt",
            PROFILE_SEED,
            1,
            "account-a",
            URL,
            100,
        );
        assert_eq!(
            store
                .browser_session_ref_for_canonical_url(URL)
                .unwrap()
                .as_deref(),
            Some(account_a_session.as_str())
        );

        // Account identity change: the provider generation advances and the same
        // Project/conversation is re-registered under the new account's Space on
        // the same endpoint. Account A's session is never re-observed.
        let (_, account_b_session) = observe_browser_session_url(
            &mut store,
            "chatgpt",
            PROFILE_SEED,
            2,
            "account-b",
            URL,
            200,
        );
        assert_ne!(account_a_session, account_b_session);
        assert_eq!(
            store
                .browser_session_ref_for_canonical_url(URL)
                .unwrap()
                .as_deref(),
            Some(account_b_session.as_str()),
            "a stale-generation session must stop making the URL ambiguous"
        );
        assert_eq!(
            store
                .browser_session_ref_for_canonical_url_for_adapters(URL, &["chatgpt", "claude"])
                .unwrap()
                .as_deref(),
            Some(account_b_session.as_str())
        );
        assert!(
            store
                .browser_resource_locator(&account_a_session)
                .unwrap()
                .is_none(),
            "the stale locator is disposable and must be retired"
        );
        assert_eq!(
            store
                .browser_resource_locator(&account_b_session)
                .unwrap()
                .unwrap()
                .canonical_url,
            URL
        );
        // Retirement drops disposable locators only: the provider-identity row
        // that dispatches and archive intents reference stays.
        assert_eq!(
            store
                .browser_resource(&account_a_session)
                .unwrap()
                .unwrap()
                .kind,
            "session"
        );
        assert_eq!(
            store
                .browser_resource(&account_a_session)
                .unwrap()
                .unwrap()
                .endpoint_ref,
            store
                .browser_resource(&account_b_session)
                .unwrap()
                .unwrap()
                .endpoint_ref
        );

        // Residue left by a pre-fix runtime. The current code can no longer write
        // a stale locator, so the retired row is re-inserted directly to prove the
        // sweep removes exactly one locator and stays idempotent.
        store
            .conn
            .execute(
                "INSERT OR REPLACE INTO browser_resource_locators(
                    resource_ref, canonical_url, observation_generation, observed_at
                 ) VALUES (?1, ?2, ?3, ?4)",
                params![&account_a_session, URL, 1, 100],
            )
            .unwrap();
        assert_eq!(
            store
                .browser_session_ref_for_canonical_url(URL)
                .unwrap_err(),
            "browser_canonical_url_ambiguous"
        );
        assert_eq!(store.retire_stale_browser_session_locators().unwrap(), 1);
        assert_eq!(
            store
                .browser_session_ref_for_canonical_url(URL)
                .unwrap()
                .as_deref(),
            Some(account_b_session.as_str())
        );
        assert_eq!(store.retire_stale_browser_session_locators().unwrap(), 0);
        assert_eq!(
            store
                .browser_session_ref_for_canonical_url(URL)
                .unwrap()
                .as_deref(),
            Some(account_b_session.as_str()),
            "a second sweep must not change the answer"
        );
        assert!(
            store
                .browser_resource_locator(&account_a_session)
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .browser_resource(&account_a_session)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn opening_the_state_store_retires_legacy_stale_browser_session_locators() {
        const URL: &str = "https://chatgpt.com/c/legacy-stale-locator";
        let path = temp_db_path();
        let (account_a_session, account_b_session) = {
            let mut store = StateStore::open(&path).unwrap();
            let (_, account_a_session) = observe_browser_session_url(
                &mut store,
                "chatgpt",
                "seed-legacy-profile",
                1,
                "account-a",
                URL,
                100,
            );
            let (_, account_b_session) = observe_browser_session_url(
                &mut store,
                "chatgpt",
                "seed-legacy-profile",
                2,
                "account-b",
                URL,
                200,
            );
            // Legacy residue: an older runtime never retired this row.
            store
                .conn
                .execute(
                    "INSERT OR REPLACE INTO browser_resource_locators(
                        resource_ref, canonical_url, observation_generation, observed_at
                     ) VALUES (?1, ?2, ?3, ?4)",
                    params![&account_a_session, URL, 1, 100],
                )
                .unwrap();
            (account_a_session, account_b_session)
        };

        // Reopening the durable store is the recovery path for a device that
        // already accumulated stale sessions under an older runtime.
        let mut reopened = StateStore::open(&path).unwrap();
        assert!(
            reopened
                .browser_resource_locator(&account_a_session)
                .unwrap()
                .is_none()
        );
        assert!(
            reopened
                .browser_resource_locator(&account_b_session)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            reopened
                .browser_session_ref_for_canonical_url(URL)
                .unwrap()
                .as_deref(),
            Some(account_b_session.as_str())
        );
        assert_eq!(reopened.retire_stale_browser_session_locators().unwrap(), 0);
        drop(reopened);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn retiring_stale_browser_session_locators_never_crosses_endpoints() {
        const URL: &str = "https://chatgpt.com/c/shared-across-endpoints";

        let mut store = StateStore::open(":memory:").unwrap();
        let (other_endpoint, other_profile_session) = observe_browser_session_url(
            &mut store,
            "chatgpt",
            "seed-other-profile",
            1,
            "other-account",
            URL,
            100,
        );
        let (_, current_session) = observe_browser_session_url(
            &mut store,
            "chatgpt",
            "seed-current-profile",
            2,
            "current-account",
            URL,
            200,
        );
        // The other browser profile moved to a new provider generation without
        // re-observing its session. Its locator is stale on its own endpoint, but
        // that endpoint has no current-generation session for this URL.
        store
            .observe_browser_provider(BrowserProviderObservationInput {
                endpoint_ref: &other_endpoint,
                provider: "chatgpt",
                adapter_protocol_version: 1,
                observation_generation: 2,
                capabilities_json: r#"{"operations":["session.inspect"]}"#,
                observed_at: 300,
            })
            .unwrap();

        assert_eq!(store.retire_stale_browser_session_locators().unwrap(), 0);
        assert!(
            store
                .browser_resource_locator(&other_profile_session)
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .browser_resource_locator(&current_session)
                .unwrap()
                .is_some()
        );
        // Two browser profiles observed this URL, so the strict lookup stays
        // fail-closed instead of routing work into another profile's session.
        assert_eq!(
            store
                .browser_session_ref_for_canonical_url(URL)
                .unwrap_err(),
            "browser_canonical_url_ambiguous"
        );
    }

    #[test]
    fn retiring_stale_browser_session_locators_never_crosses_providers() {
        const PROFILE_SEED: &str = "seed-shared-provider-endpoint";
        // Deliberately the same canonical URL for both adapters: a locator must
        // never be retired because a *different* provider has a session on it.
        const URL: &str = "https://chatgpt.com/c/shared-across-providers";

        let mut store = StateStore::open(":memory:").unwrap();
        let (endpoint_ref, chatgpt_session) = observe_browser_session_url(
            &mut store,
            "chatgpt",
            PROFILE_SEED,
            1,
            "account-chatgpt",
            URL,
            100,
        );
        // A second adapter on the same endpoint (same device + browser profile)
        // observes the same URL at its own current generation.
        let (_, claude_session) = observe_browser_session_url(
            &mut store,
            "claude",
            PROFILE_SEED,
            1,
            "account-claude",
            URL,
            200,
        );
        // The chatgpt provider generation moves on without re-observing the
        // chatgpt session, while the claude session stays current on its own
        // provider.
        store
            .observe_browser_provider(BrowserProviderObservationInput {
                endpoint_ref: &endpoint_ref,
                provider: "chatgpt",
                adapter_protocol_version: 1,
                observation_generation: 2,
                capabilities_json: r#"{"operations":["session.inspect"]}"#,
                observed_at: 300,
            })
            .unwrap();

        // The claude session is current, but it is not a chatgpt current session,
        // so the stale chatgpt locator must survive.
        assert_eq!(store.retire_stale_browser_session_locators().unwrap(), 0);
        assert!(
            store
                .browser_resource_locator(&chatgpt_session)
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .browser_resource_locator(&claude_session)
                .unwrap()
                .is_some()
        );
        // A single chatgpt session still resolves through the chatgpt-scoped
        // lookup, while an adapter set that admits both providers stays
        // fail-closed on the shared URL.
        assert_eq!(
            store
                .browser_session_ref_for_canonical_url(URL)
                .unwrap()
                .as_deref(),
            Some(chatgpt_session.as_str())
        );
        assert_eq!(
            store
                .browser_session_ref_for_canonical_url_for_adapters(URL, &["chatgpt", "claude"])
                .unwrap_err(),
            "browser_canonical_url_ambiguous"
        );

        // Once chatgpt re-observes the shared URL at its new generation, a
        // current chatgpt session exists, so the stale chatgpt locator is
        // retired while the claude locator on the same URL is kept.
        let (_, chatgpt_current_session) = observe_browser_session_url(
            &mut store,
            "chatgpt",
            PROFILE_SEED,
            2,
            "account-chatgpt-next",
            URL,
            400,
        );
        assert!(
            store
                .browser_resource_locator(&chatgpt_session)
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .browser_resource_locator(&claude_session)
                .unwrap()
                .is_some()
        );
        // The claude provider generation then moves on with no current claude
        // session, so its locator is kept as well.
        store
            .observe_browser_provider(BrowserProviderObservationInput {
                endpoint_ref: &endpoint_ref,
                provider: "claude",
                adapter_protocol_version: 1,
                observation_generation: 2,
                capabilities_json: r#"{"operations":["session.inspect"]}"#,
                observed_at: 500,
            })
            .unwrap();
        assert_eq!(store.retire_stale_browser_session_locators().unwrap(), 0);
        assert!(
            store
                .browser_resource_locator(&claude_session)
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .browser_resource_locator(&chatgpt_current_session)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn retiring_stale_browser_session_locators_keeps_locators_without_a_current_session() {
        const URL: &str = "https://chatgpt.com/c/has-no-current-session";

        let mut store = StateStore::open(":memory:").unwrap();
        let (endpoint_ref, historical_session) = observe_browser_session_url(
            &mut store,
            "chatgpt",
            "seed-single-profile",
            1,
            "account-a",
            URL,
            100,
        );
        // The provider generation advanced but nothing was re-observed, so no
        // session is current and no locator may be dropped.
        store
            .observe_browser_provider(BrowserProviderObservationInput {
                endpoint_ref: &endpoint_ref,
                provider: "chatgpt",
                adapter_protocol_version: 1,
                observation_generation: 2,
                capabilities_json: r#"{"operations":["session.inspect"]}"#,
                observed_at: 200,
            })
            .unwrap();

        assert_eq!(store.retire_stale_browser_session_locators().unwrap(), 0);
        assert!(
            store
                .browser_resource_locator(&historical_session)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            store
                .browser_session_ref_for_canonical_url(URL)
                .unwrap()
                .as_deref(),
            Some(historical_session.as_str())
        );
    }

    #[test]
    fn retiring_stale_browser_session_locators_keeps_two_current_sessions_ambiguous() {
        const URL: &str = "https://chatgpt.com/c/two-current-sessions";

        let mut store = StateStore::open(":memory:").unwrap();
        let (_, first_session) = observe_browser_session_url(
            &mut store,
            "chatgpt",
            "seed-shared-profile-seed",
            1,
            "account-a",
            URL,
            100,
        );
        let (_, second_session) = observe_browser_session_url(
            &mut store,
            "chatgpt",
            "seed-shared-profile-seed",
            1,
            "account-b",
            URL,
            200,
        );
        assert_ne!(first_session, second_session);

        // Both sessions are current for the same URL, so they are genuinely
        // indistinguishable: nothing is retired and both lookups stay fail-closed.
        assert_eq!(store.retire_stale_browser_session_locators().unwrap(), 0);
        assert!(
            store
                .browser_resource_locator(&first_session)
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .browser_resource_locator(&second_session)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            store
                .browser_session_ref_for_canonical_url(URL)
                .unwrap_err(),
            "browser_canonical_url_ambiguous"
        );
        assert_eq!(
            store
                .browser_current_generation_source_session_ref(URL)
                .unwrap_err(),
            "browser_canonical_url_ambiguous"
        );
    }

    #[test]
    fn browser_session_url_lookup_is_adapter_scoped() {
        use crate::state_store::{
            BrowserEndpointRegistrationInput, BrowserProviderObservationInput,
            BrowserResourceObservationInput,
        };
        const CLAUDE_URL: &str = "https://claude.ai/chat/5d2a9c3e-1f4b-4a6d-8e2f-0b7c9d1e3a5b";
        const ADAPTERS: &[&str] = &["chatgpt", "claude", "grok"];
        const DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";

        let observe_provider_session = |store: &mut StateStore,
                                        seed: &str,
                                        provider: &str,
                                        identity: &str,
                                        url: &str,
                                        observed_at: i64|
         -> String {
            let endpoint = store
                .register_browser_endpoint(BrowserEndpointRegistrationInput {
                    device_id: DEVICE,
                    profile_seed: seed,
                    browser_family: "chrome",
                    extension_version: "0.1.91",
                    observed_at,
                })
                .unwrap();
            store
                .observe_browser_provider(BrowserProviderObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider,
                    adapter_protocol_version: 1,
                    observation_generation: observed_at,
                    capabilities_json: r#"{"operations":["session.inspect"]}"#,
                    observed_at,
                })
                .unwrap();
            let account = store
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider,
                    kind: "account",
                    parent_ref: None,
                    native_identity: &format!("{identity}-account"),
                    display_label: None,
                    observation_generation: observed_at,
                    observed_at,
                })
                .unwrap();
            let session = store
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider,
                    kind: "session",
                    parent_ref: Some(&account.resource_ref),
                    native_identity: identity,
                    display_label: None,
                    observation_generation: observed_at,
                    observed_at,
                })
                .unwrap();
            store
                .upsert_browser_resource_locator(
                    &session.resource_ref,
                    url,
                    observed_at,
                    observed_at,
                )
                .unwrap();
            session.resource_ref
        };

        // A registered claude conversation URL resolves its session through the
        // adapter-scoped lookup.
        let mut store = StateStore::open(":memory:").unwrap();
        let claude_session = observe_provider_session(
            &mut store,
            "seed-claude-endpoint",
            "claude",
            "claude-current",
            CLAUDE_URL,
            100,
        );
        assert_eq!(
            store
                .browser_session_ref_for_canonical_url_for_adapters(CLAUDE_URL, ADAPTERS)
                .unwrap()
                .as_deref(),
            Some(claude_session.as_str()),
            "a registered claude conversation URL must resolve through the adapter set"
        );

        // A chatgpt session sharing the same canonical URL with the claude
        // session stays ambiguous across providers: never newest-wins.
        observe_provider_session(
            &mut store,
            "seed-cross-provider-endpoint",
            "chatgpt",
            "chatgpt-cross",
            CLAUDE_URL,
            200,
        );
        assert_eq!(
            store
                .browser_session_ref_for_canonical_url_for_adapters(CLAUDE_URL, ADAPTERS)
                .unwrap_err(),
            "browser_canonical_url_ambiguous",
            "cross-provider duplicate URLs must stay fail-closed"
        );

        // An unregistered provider's session never resolves through the
        // adapter set, and an empty adapter set resolves nothing.
        let mut other = StateStore::open(":memory:").unwrap();
        let zai_session = observe_provider_session(
            &mut other,
            "seed-zai-endpoint",
            "z.ai",
            "zai-current",
            "https://z.ai/chat/some-conversation",
            100,
        );
        assert_eq!(
            other
                .browser_session_ref_for_canonical_url_for_adapters(
                    "https://z.ai/chat/some-conversation",
                    ADAPTERS,
                )
                .unwrap(),
            None,
            "unregistered provider sessions never resolve"
        );
        assert_eq!(
            other
                .browser_session_ref_for_canonical_url_for_adapters(
                    "https://z.ai/chat/some-conversation",
                    &[],
                )
                .unwrap(),
            None,
            "an empty adapter set resolves nothing"
        );
        assert!(!zai_session.is_empty());
    }

    #[test]
    fn browser_provider_observe_accepts_the_extension_capability_object() {
        const DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        const PROFILE_SEED: &str = "profile-seed-extension-capability";
        let mut store = StateStore::open(":memory:").unwrap();
        let endpoint = store
            .register_browser_endpoint(BrowserEndpointRegistrationInput {
                device_id: DEVICE,
                profile_seed: PROFILE_SEED,
                browser_family: "ego",
                extension_version: "0.1.91",
                observed_at: 10,
            })
            .unwrap();
        let observed = store
            .observe_browser_provider(BrowserProviderObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider: "chatgpt",
                adapter_protocol_version: 1,
                observation_generation: 1_789_378_392_882,
                capabilities_json: r#"{"schema_version":1,"operations":["composer.submit","composer.select_tool","generation.status","generation.stop","session.archive","session.inspect","session.open","session.create","session.title_projection"],"input_modalities":["text"],"output_modalities":["text"],"limits":{"attachment_count":{"status":"known","max":0,"authority":"browser_control_v1"}}}"#,
                observed_at: 11,
            })
            .unwrap();
        let observed_capabilities: serde_json::Value =
            serde_json::from_str(&observed.capabilities_json).unwrap();
        assert_eq!(observed_capabilities["schema_version"], 1);
        assert_eq!(
            observed_capabilities["input_modalities"],
            serde_json::json!(["text"])
        );
        assert!(
            observed_capabilities["operations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value.as_str() == Some("session.title_projection"))
        );
        assert_eq!(
            observed_capabilities["limits"]["attachment_count"]["max"],
            0
        );

        let reprobed = store
            .observe_browser_provider(BrowserProviderObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider: "chatgpt",
                adapter_protocol_version: 1,
                observation_generation: 1_789_378_392_883,
                capabilities_json: r#"{"schema_version":1,"operations":["composer.submit","session.inspect"],"input_modalities":["text"],"output_modalities":["text"],"limits":{"attachment_count":{"status":"known","max":0,"authority":"browser_control_v1"},"provider_message_chars":{"status":"known","max":16,"authority":"provider"}}}"#,
                observed_at: 12,
            })
            .unwrap();
        let reprobed_capabilities: serde_json::Value =
            serde_json::from_str(&reprobed.capabilities_json).unwrap();
        assert_eq!(reprobed.observation_generation, 1_789_378_392_883);
        assert_eq!(
            reprobed_capabilities["limits"]["provider_message_chars"]["max"],
            16
        );
    }

    /// user never records another account's turn | Given a project-space session and an applied settle with evidence | When the account lineage is re-scoped or left behind | Then the settlement is refused and no source turn is written
    #[test]
    fn browser_dispatch_source_turn_requires_the_exact_account_lineage() {
        const GENERATION: i64 = 7;
        let path = temp_db_path();
        let mut store = StateStore::open(&path).unwrap();
        let endpoint = store
            .register_browser_endpoint(BrowserEndpointRegistrationInput {
                device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                profile_seed: "source-turn-lineage-profile",
                browser_family: "chrome",
                extension_version: "0.1.236",
                observed_at: 1,
            })
            .unwrap();
        store
            .observe_browser_provider(BrowserProviderObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider: "chatgpt",
                adapter_protocol_version: 1,
                observation_generation: GENERATION,
                capabilities_json: r#"{"operations":["composer.submit","generation.status"]}"#,
                observed_at: 2,
            })
            .unwrap();
        let account = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider: "chatgpt",
                kind: "account",
                parent_ref: None,
                native_identity: "source-turn-lineage-account",
                display_label: None,
                observation_generation: GENERATION,
                observed_at: 3,
            })
            .unwrap();
        let space = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider: "chatgpt",
                kind: "space",
                parent_ref: Some(&account.resource_ref),
                native_identity: "source-turn-lineage-space",
                display_label: Some("Project"),
                observation_generation: GENERATION,
                observed_at: 4,
            })
            .unwrap();
        let session = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &endpoint.endpoint_ref,
                provider: "chatgpt",
                kind: "session",
                parent_ref: Some(&space.resource_ref),
                native_identity: "source-turn-lineage-session",
                display_label: None,
                observation_generation: GENERATION,
                observed_at: 5,
            })
            .unwrap();

        // A second endpoint's account stands in for a re-scoped parent.
        let foreign_endpoint = store
            .register_browser_endpoint(BrowserEndpointRegistrationInput {
                device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                profile_seed: "source-turn-lineage-foreign",
                browser_family: "chrome",
                extension_version: "0.1.236",
                observed_at: 1,
            })
            .unwrap();
        store
            .observe_browser_provider(BrowserProviderObservationInput {
                endpoint_ref: &foreign_endpoint.endpoint_ref,
                provider: "chatgpt",
                adapter_protocol_version: 1,
                observation_generation: GENERATION,
                capabilities_json: r#"{"operations":["composer.submit","generation.status"]}"#,
                observed_at: 2,
            })
            .unwrap();
        let foreign_account = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &foreign_endpoint.endpoint_ref,
                provider: "chatgpt",
                kind: "account",
                parent_ref: None,
                native_identity: "source-turn-lineage-foreign-account",
                display_label: None,
                observation_generation: GENERATION,
                observed_at: 3,
            })
            .unwrap();

        let reserve = |store: &mut StateStore, key: &str| {
            let request_digest = sha256_text(key);
            let message_digest = sha256_text(key);
            let required_apps: [&str; 0] = [];
            let BrowserDispatchReservation::Reserved(dispatch) = store
                .reserve_browser_dispatch(BrowserDispatchReserveInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    operation: "browser_dispatch.submit",
                    target_session_ref: &session.resource_ref,
                    request_digest: &request_digest,
                    message_digest: &message_digest,
                    message_canonical_digest: None,
                    reasoning_effort: None,
                    required_apps: &required_apps,
                    expected_generation: GENERATION,
                    idempotency_key_digest: &sha256_text(&format!("{key}-idempotency")),
                    parent_dispatch_id: None,
                    authorization: None,
                    work_chain_id: None,
                    lane_id: None,
                    created_at: 10,
                })
                .unwrap()
            else {
                panic!("every reservation here is new");
            };
            // The submit path claims its actuation lane as uncertain before any
            // browser command can be sent; mirror that here.
            store
                .update_browser_dispatch(BrowserDispatchUpdateInput {
                    dispatch_id: &dispatch.dispatch_id,
                    expected_generation: GENERATION,
                    delivery_state: BrowserDeliveryState::Uncertain,
                    generation_owner: None,
                    accepted_user_message_ref: None,
                    updated_at: 11,
                })
                .unwrap();
            dispatch.dispatch_id
        };
        let settle = |store: &mut StateStore, dispatch_id: &str, digest: &str, observed_at: i64| {
            store.settle_browser_dispatch_with_source_turn(
                BrowserDispatchUpdateInput {
                    dispatch_id,
                    expected_generation: GENERATION,
                    delivery_state: BrowserDeliveryState::Applied,
                    generation_owner: Some(GENERATION),
                    accepted_user_message_ref: Some("provider-user-lineage"),
                    updated_at: observed_at,
                },
                BrowserDispatchSourceTurn {
                    session_ref: &session.resource_ref,
                    user_text_sha256: digest,
                    observed_at,
                },
            )
        };
        let resolve =
            |store: &mut StateStore, digest: &str| store.resolve_browser_source_turn(digest, 200);

        // The project-space lineage is the positive path: space -> account.
        let deliverable = sha256_text("lineage positive turn");
        let positive_dispatch = reserve(&mut store, "lineage-positive");
        assert_eq!(
            settle(&mut store, &positive_dispatch, &deliverable, 100)
                .unwrap()
                .delivery_state,
            BrowserDeliveryState::Applied
        );
        assert_eq!(
            resolve(&mut store, &deliverable).unwrap(),
            (session.resource_ref.clone(), GENERATION)
        );

        // A re-scoped parent from another endpoint must refuse the settlement.
        store
            .conn
            .execute(
                "UPDATE browser_resources SET parent_ref = ?2 WHERE resource_ref = ?1",
                params![session.resource_ref, foreign_account.resource_ref],
            )
            .unwrap();
        let foreign_turn = sha256_text("lineage foreign turn");
        let foreign_dispatch = reserve(&mut store, "lineage-foreign");
        // A refused evidence fence keeps the pre-actuation uncertainty and
        // reports exactly that state back, so the caller checks the same key
        // instead of retrying with a new one.
        assert_eq!(
            settle(&mut store, &foreign_dispatch, &foreign_turn, 110)
                .unwrap()
                .delivery_state,
            BrowserDeliveryState::Uncertain
        );
        assert_eq!(
            store
                .browser_dispatch(&foreign_dispatch)
                .unwrap()
                .unwrap()
                .delivery_state,
            BrowserDeliveryState::Uncertain
        );
        assert_eq!(
            resolve(&mut store, &foreign_turn).unwrap_err(),
            "browser_current_turn_not_found"
        );
        // The same settlement attempt stays a no-evidence uncertainty: it never
        // flips to applied later or writes evidence on the second attempt.
        assert_eq!(
            settle(&mut store, &foreign_dispatch, &foreign_turn, 111)
                .unwrap()
                .delivery_state,
            BrowserDeliveryState::Uncertain
        );
        assert_eq!(
            resolve(&mut store, &foreign_turn).unwrap_err(),
            "browser_current_turn_not_found"
        );

        // A parent account left behind by a generation change refuses it too.
        store
            .conn
            .execute(
                "UPDATE browser_resources SET parent_ref = ?2 WHERE resource_ref = ?1",
                params![session.resource_ref, space.resource_ref],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE browser_resources SET observation_generation = ?2 WHERE resource_ref = ?1",
                params![account.resource_ref, GENERATION + 1],
            )
            .unwrap();
        let stale_turn = sha256_text("lineage stale turn");
        let stale_dispatch = reserve(&mut store, "lineage-stale");
        assert_eq!(
            settle(&mut store, &stale_dispatch, &stale_turn, 120)
                .unwrap()
                .delivery_state,
            BrowserDeliveryState::Uncertain
        );
        assert_eq!(
            store
                .browser_dispatch(&stale_dispatch)
                .unwrap()
                .unwrap()
                .delivery_state,
            BrowserDeliveryState::Uncertain
        );
        assert_eq!(
            resolve(&mut store, &stale_turn).unwrap_err(),
            "browser_current_turn_not_found"
        );

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn mutation_lease_readers_conflicts_renew_and_release() {
        static READ_REPO: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
            crate::state_store::mutation_leases::canonicalize_lease_path("/read-repo").unwrap()
        });
        let path = temp_db_path();
        let mut store = StateStore::open(&path).unwrap();
        let input = |holder: &'static str, intent: Option<&'static str>, now_ms| {
            MutationLeaseAcquireInput {
                project_root: READ_REPO.as_str(),
                lane_key: None,
                holder_id: holder,
                intent,
                lease_token: None,
                ttl_seconds: Some(60),
                workspace_id: Some("workspace"),
                pane_id: Some("pane"),
                branch: Some("branch"),
                now_ms,
            }
        };
        let (epoch, token_a) = match store
            .acquire_mutation_lease_for_device(input("a", Some("read"), 1_000), Some("device-a"))
            .unwrap()
        {
            MutationLeaseAcquireOutcome::Acquired {
                lease, lease_token, ..
            } => {
                assert_eq!(lease.intent, "read");
                assert_eq!(lease.readers.len(), 1);
                (lease.lease_epoch, lease_token)
            }
            other => panic!("expected first reader, got {other:?}"),
        };
        let token_b = match store
            .acquire_mutation_lease_for_device(input("b", Some("read"), 2_000), Some("device-b"))
            .unwrap()
        {
            MutationLeaseAcquireOutcome::Acquired {
                lease, lease_token, ..
            } => {
                assert_eq!(lease.lease_epoch, epoch);
                assert_eq!(lease.intent, "read");
                assert_eq!(lease.readers.len(), 2);
                let reader = lease
                    .readers
                    .iter()
                    .find(|reader| reader.holder_id == "b")
                    .unwrap();
                assert_eq!(reader.device_id.as_deref(), Some("device-b"));
                assert_eq!(reader.workspace_id.as_deref(), Some("workspace"));
                assert_eq!(reader.pane_id.as_deref(), Some("pane"));
                assert_eq!(reader.branch.as_deref(), Some("branch"));
                assert_eq!((reader.acquired_at, reader.expires_at), (2_000, 62_000));
                let json = serde_json::to_string(&lease).unwrap();
                assert!(!json.contains(&token_a));
                assert!(!json.contains(&lease_token));
                assert!(!json.contains("token_sha256"));
                lease_token
            }
            other => panic!("expected second reader, got {other:?}"),
        };
        assert_ne!(token_a, token_b);
        assert!(
            matches!(store.acquire_mutation_lease(input("writer", Some("write"), 3_000)).unwrap(),
            MutationLeaseAcquireOutcome::Conflict { active_lease, .. } if active_lease.intent == "read" && active_lease.readers.len() == 2)
        );
        fn renew(token: &str, epoch: i64) -> MutationLeaseRenewInput<'_> {
            MutationLeaseRenewInput {
                project_root: READ_REPO.as_str(),
                lane_key: None,
                holder_id: "a",
                lease_epoch: epoch,
                lease_token: Some(token),
                ttl_seconds: Some(120),
                now_ms: 4_000,
            }
        }
        assert!(matches!(
            store.renew_mutation_lease(renew(&token_b, epoch)).unwrap(),
            MutationLeaseRenewOutcome::Conflict {
                reason: "lease_token_invalid",
                ..
            }
        ));
        assert!(
            matches!(store.renew_mutation_lease(renew(&token_a, epoch)).unwrap(),
            MutationLeaseRenewOutcome::Renewed { lease, lease_token }
                if lease_token == token_a && lease.readers.iter().any(|r| r.holder_id == "a" && r.expires_at == 124_000)
                    && lease.readers.iter().any(|r| r.holder_id == "b" && r.expires_at == 62_000))
        );
        fn release<'a>(
            holder: &'a str,
            token: &'a str,
            epoch: i64,
            now_ms: i64,
        ) -> MutationLeaseReleaseInput<'a> {
            MutationLeaseReleaseInput {
                project_root: READ_REPO.as_str(),
                lane_key: None,
                holder_id: holder,
                lease_epoch: epoch,
                lease_token: Some(token),
                now_ms,
            }
        }
        assert!(
            matches!(store.release_mutation_lease(release("a", &token_a, epoch, 5_000)).unwrap(),
            MutationLeaseReleaseOutcome::Released { lease, .. } if lease.readers.len() == 1 && lease.readers[0].holder_id == "b")
        );
        assert_eq!(
            store
                .list_active_mutation_leases(Some(READ_REPO.as_str()), None, 5_000)
                .unwrap()
                .len(),
            1
        );
        assert!(
            matches!(store.release_mutation_lease(release("b", &token_b, epoch, 6_000)).unwrap(),
            MutationLeaseReleaseOutcome::Released { lease, .. } if lease.readers.is_empty())
        );
        assert!(
            store
                .list_active_mutation_leases(Some(READ_REPO.as_str()), None, 6_000)
                .unwrap()
                .is_empty()
        );
        assert!(
            matches!(store.acquire_mutation_lease(input("writer", Some("write"), 7_000)).unwrap(),
            MutationLeaseAcquireOutcome::Acquired { lease, .. } if lease.intent == "write" && lease.lease_epoch > epoch)
        );
        assert!(
            matches!(store.acquire_mutation_lease(input("reader", Some("read"), 8_000)).unwrap(),
            MutationLeaseAcquireOutcome::Conflict { active_lease, .. } if active_lease.intent == "write")
        );
        drop(store);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn mutation_lease_legacy_null_and_writer_trigger_are_conservative() {
        #[cfg(unix)]
        const LEGACY_REPO: &str = "/legacy-repo";
        #[cfg(windows)]
        const LEGACY_REPO: &str = r"C:\legacy-repo";
        #[cfg(unix)]
        const TRIGGER_REPO: &str = "/trigger-repo";
        #[cfg(windows)]
        const TRIGGER_REPO: &str = r"C:\trigger-repo";

        let legacy_repo =
            crate::state_store::mutation_leases::canonicalize_lease_path(LEGACY_REPO).unwrap();
        let trigger_repo =
            crate::state_store::mutation_leases::canonicalize_lease_path(TRIGGER_REPO).unwrap();
        let path = temp_db_path();
        let mut store = StateStore::open(&path).unwrap();
        let input = |root: &'static str, holder: &'static str, now_ms| MutationLeaseAcquireInput {
            project_root: root,
            lane_key: None,
            holder_id: holder,
            intent: Some("read"),
            lease_token: None,
            ttl_seconds: Some(60),
            workspace_id: None,
            pane_id: None,
            branch: None,
            now_ms,
        };
        store.conn.execute(
            "INSERT INTO mutation_leases (project_root, lane_key, holder_id, lease_epoch, acquired_at, updated_at, expires_at, intent) VALUES (?1, '*', 'legacy', 1, 1000, 1000, 61000, NULL)",
            [&legacy_repo],
        ).unwrap();
        assert!(
            matches!(store.acquire_mutation_lease(input(LEGACY_REPO, "reader", 2_000)).unwrap(),
            MutationLeaseAcquireOutcome::Conflict { active_lease, .. } if active_lease.intent == "write" && active_lease.readers.is_empty())
        );
        assert!(
            matches!(store.acquire_mutation_lease(input(TRIGGER_REPO, "reader", 1_000)).unwrap(),
            MutationLeaseAcquireOutcome::Acquired { lease, .. } if lease.intent == "read")
        );
        let legacy_projection: (String, i64, i64) = store.conn.query_row(
            "SELECT holder_id, lease_epoch, expires_at FROM mutation_leases WHERE project_root = ?1 AND lane_key = '*'",
            [&trigger_repo],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(legacy_projection, ("reader".to_owned(), 1, 61_000));
        store.conn.execute(
            "UPDATE mutation_leases SET holder_id = 'old-writer', lease_epoch = 2, acquired_at = 2000, updated_at = 2000, expires_at = 62000, released_at = NULL WHERE project_root = ?1 AND lane_key = '*'",
            [&trigger_repo],
        ).unwrap();
        let legacy_columns: (Option<String>, Option<String>) = store
            .conn
            .query_row(
                "SELECT intent, readers_json FROM mutation_leases WHERE project_root = ?1",
                [&trigger_repo],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(legacy_columns, (None, None));
        assert!(
            matches!(store.acquire_mutation_lease(input(TRIGGER_REPO, "reader-b", 3_000)).unwrap(),
            MutationLeaseAcquireOutcome::Conflict { active_lease, .. }
                if active_lease.intent == "write" && active_lease.holder_id == "old-writer" && active_lease.readers.is_empty())
        );
        drop(store);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn mutation_leases_fencing_conflict_expiry_and_v1_1_rollback_compatibility() {
        static REPO: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
            crate::state_store::mutation_leases::canonicalize_lease_path("/repo").unwrap()
        });
        let path = temp_db_path();
        // Pre-seed a v16 database with the original 11-column mutation_leases table (before lease_token_sha256)
        // to prove forward-additive ALTER TABLE migration works seamlessly.
        {
            let pre_conn = open_connection(Some(&path)).unwrap();
            migrate(&pre_conn).unwrap();
            pre_conn
                .execute_batch(
                    "CREATE TABLE mutation_leases (
                        project_root TEXT NOT NULL,
                        lane_key     TEXT NOT NULL DEFAULT '*',
                        holder_id    TEXT NOT NULL,
                        lease_epoch  INTEGER NOT NULL,
                        workspace_id TEXT,
                        pane_id      TEXT,
                        branch       TEXT,
                        acquired_at  INTEGER NOT NULL,
                        updated_at   INTEGER NOT NULL,
                        expires_at   INTEGER NOT NULL,
                        released_at  INTEGER,
                        PRIMARY KEY (project_root, lane_key),
                        CHECK (lease_epoch >= 1)
                    );",
                )
                .unwrap();
        }
        let mut store = StateStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);

        // 1. Acquire lease on /repo for holder-a -> epoch 1 + unpredictable lease_token
        let acq1 = store
            .acquire_mutation_lease(MutationLeaseAcquireInput {
                project_root: REPO.as_str(),
                lane_key: None,
                holder_id: "holder-a",
                lease_token: None,
                ttl_seconds: Some(60),
                workspace_id: Some("w1"),
                pane_id: Some("w1:p1"),
                branch: Some("feat/a"),
                intent: None,
                now_ms: 1_000,
            })
            .unwrap();
        let (lease1, token1) = match acq1 {
            MutationLeaseAcquireOutcome::Acquired {
                lease,
                lease_token,
                reacquired,
            } => {
                assert!(!reacquired);
                assert_eq!(lease.lease_epoch, 1);
                assert_eq!(lease.lane_key, "*");
                assert_eq!(lease.expires_at, 61_000);
                assert!(lease_token.starts_with("mlt_") && lease_token.len() == 68);
                (lease, lease_token)
            }
            other => panic!("expected Acquired, got {other:?}"),
        };

        // 2a. Spoofed re-acquire by same holder_id WITHOUT lease_token is rejected as Conflict
        let spoof_re_acq = store
            .acquire_mutation_lease(MutationLeaseAcquireInput {
                project_root: REPO.as_str(),
                lane_key: Some("*"),
                holder_id: "holder-a",
                lease_token: None,
                ttl_seconds: Some(120),
                workspace_id: None,
                pane_id: None,
                branch: None,
                intent: None,
                now_ms: 4_000,
            })
            .unwrap();
        assert!(matches!(
            spoof_re_acq,
            MutationLeaseAcquireOutcome::Conflict {
                reason: "lease_token_required",
                ..
            }
        ));

        // 2b. Idempotent re-acquire by same holder with valid lease_token keeps epoch 1 and extends expiry
        let re_acq = store
            .acquire_mutation_lease(MutationLeaseAcquireInput {
                project_root: REPO.as_str(),
                lane_key: Some("*"),
                holder_id: "holder-a",
                lease_token: Some(&token1),
                ttl_seconds: Some(120),
                workspace_id: None,
                pane_id: None,
                branch: None,
                intent: None,
                now_ms: 5_000,
            })
            .unwrap();
        match re_acq {
            MutationLeaseAcquireOutcome::Acquired {
                lease,
                lease_token,
                reacquired,
            } => {
                assert!(reacquired);
                assert_eq!(lease.lease_epoch, 1);
                assert_eq!(lease.expires_at, 125_000);
                assert_eq!(lease.workspace_id.as_deref(), Some("w1"));
                assert_eq!(lease_token, token1);
            }
            other => panic!("expected reacquired, got {other:?}"),
        }

        // 3. Another holder attempting acquire while active gets deterministic Conflict
        let conflict = store
            .acquire_mutation_lease(MutationLeaseAcquireInput {
                project_root: REPO.as_str(),
                lane_key: None,
                holder_id: "holder-b",
                lease_token: None,
                ttl_seconds: Some(60),
                workspace_id: Some("w2"),
                pane_id: None,
                branch: None,
                intent: None,
                now_ms: 10_000,
            })
            .unwrap();
        match conflict {
            MutationLeaseAcquireOutcome::Conflict {
                reason,
                active_lease,
            } => {
                assert_eq!(reason, "lease_held_by_other");
                assert_eq!(active_lease.holder_id, "holder-a");
                assert_eq!(active_lease.lease_epoch, 1);
                assert_eq!(active_lease.workspace_id.as_deref(), Some("w1"));
            }
            other => panic!("expected Conflict, got {other:?}"),
        }

        // 4. Renew fenced on (holder_id, lease_epoch, lease_token)
        let renew_wrong_holder = store
            .renew_mutation_lease(MutationLeaseRenewInput {
                project_root: REPO.as_str(),
                lane_key: None,
                holder_id: "holder-b",
                lease_epoch: 1,
                lease_token: Some(&token1),
                ttl_seconds: Some(60),
                now_ms: 20_000,
            })
            .unwrap();
        assert!(matches!(
            renew_wrong_holder,
            MutationLeaseRenewOutcome::Conflict {
                reason: "lease_held_by_other",
                ..
            }
        ));

        let renew_missing_token = store
            .renew_mutation_lease(MutationLeaseRenewInput {
                project_root: REPO.as_str(),
                lane_key: None,
                holder_id: "holder-a",
                lease_epoch: 1,
                lease_token: None,
                ttl_seconds: Some(60),
                now_ms: 20_000,
            })
            .unwrap();
        assert!(matches!(
            renew_missing_token,
            MutationLeaseRenewOutcome::Conflict {
                reason: "lease_token_required",
                ..
            }
        ));

        let renew_ok = store
            .renew_mutation_lease(MutationLeaseRenewInput {
                project_root: REPO.as_str(),
                lane_key: None,
                holder_id: "holder-a",
                lease_epoch: 1,
                lease_token: Some(&token1),
                ttl_seconds: Some(60),
                now_ms: 100_000,
            })
            .unwrap();
        assert!(matches!(
            renew_ok,
            MutationLeaseRenewOutcome::Renewed { ref lease, ref lease_token }
                if lease.expires_at == 160_000 && lease.lease_epoch == 1 && lease_token == &token1
        ));

        // 5. Expiry releases lease; next acquire advances monotonic lease_epoch to 2 and rotates token
        let acq2 = store
            .acquire_mutation_lease(MutationLeaseAcquireInput {
                project_root: REPO.as_str(),
                lane_key: None,
                holder_id: "holder-b",
                lease_token: None,
                ttl_seconds: Some(30),
                workspace_id: Some("w2"),
                pane_id: Some("w2:p1"),
                branch: Some("feat/b"),
                intent: None,
                now_ms: 160_001,
            })
            .unwrap();
        let token2 = match acq2 {
            MutationLeaseAcquireOutcome::Acquired {
                lease,
                lease_token,
                reacquired,
            } => {
                assert!(!reacquired);
                assert_eq!(lease.holder_id, "holder-b");
                assert_eq!(lease.lease_epoch, 2);
                assert_ne!(lease_token, token1);
                lease_token
            }
            other => panic!("expected Acquired epoch 2, got {other:?}"),
        };

        // Stale holder-a at epoch 1 is fenced out of renew, release, and root path check
        let stale_check = store
            .check_root_mutation_lease_for_path(
                "/repo/src/lib.rs",
                Some("holder-a"),
                Some(lease1.lease_epoch),
                Some(&token1),
                false,
                165_000,
            )
            .unwrap();
        assert!(matches!(
            stale_check,
            MutationLeaseEnforcementVerdict::Conflict {
                reason: "lease_held_by_other",
                ref active_lease,
            } if active_lease.holder_id == "holder-b" && active_lease.lease_epoch == 2
        ));

        // Path traversal (`/repo/sub/../src/lib.rs`) and unnormalizable path (`""`) fail closed!
        let dotdot_check = store
            .check_root_mutation_lease_for_path(
                "/repo/sub/../src/lib.rs",
                None,
                None,
                None,
                false,
                165_000,
            )
            .unwrap();
        assert!(matches!(
            dotdot_check,
            MutationLeaseEnforcementVerdict::Conflict {
                reason: "lease_credentials_required",
                ref active_lease,
            } if active_lease.holder_id == "holder-b" && active_lease.lease_epoch == 2
        ));

        let empty_path_check = store
            .check_root_mutation_lease_for_path(
                "",
                Some("holder-b"),
                Some(2),
                Some(&token2),
                false,
                165_000,
            )
            .unwrap();
        assert!(matches!(
            empty_path_check,
            MutationLeaseEnforcementVerdict::Conflict {
                reason: "lease_target_path_invalid",
                ..
            }
        ));

        // Session-bound caller without lease_epoch is fenced out (P2 fix)
        let session_bound_no_epoch = store
            .check_root_mutation_lease_for_path(
                "/repo/src/lib.rs",
                Some("holder-b"),
                None,
                Some(&token2),
                true,
                165_000,
            )
            .unwrap();
        assert!(matches!(
            session_bound_no_epoch,
            MutationLeaseEnforcementVerdict::Conflict {
                reason: "lease_epoch_required",
                ..
            }
        ));

        // Active holder-b with epoch 2 but wrong token is rejected
        let wrong_token_check = store
            .check_root_mutation_lease_for_path(
                "/repo/src/lib.rs",
                Some("holder-b"),
                Some(2),
                Some(&token1),
                false,
                165_000,
            )
            .unwrap();
        assert!(matches!(
            wrong_token_check,
            MutationLeaseEnforcementVerdict::Conflict {
                reason: "lease_token_invalid",
                ..
            }
        ));

        // Active holder-b with epoch 2 AND valid token2 is allowed
        let active_check = store
            .check_root_mutation_lease_for_path(
                "/repo/src/lib.rs",
                Some("holder-b"),
                Some(2),
                Some(&token2),
                false,
                165_000,
            )
            .unwrap();
        assert!(matches!(
            active_check,
            MutationLeaseEnforcementVerdict::Allowed {
                matched_lease: Some(ref m)
            } if m.lease_epoch == 2
        ));

        // Release by holder-b at epoch 2 with token2, then re-acquire advances epoch to 3
        let rel = store
            .release_mutation_lease(MutationLeaseReleaseInput {
                project_root: REPO.as_str(),
                lane_key: None,
                holder_id: "holder-b",
                lease_epoch: 2,
                lease_token: Some(&token2),
                now_ms: 170_000,
            })
            .unwrap();
        assert!(matches!(
            rel,
            MutationLeaseReleaseOutcome::Released {
                idempotent_replay: false,
                ..
            }
        ));
        assert!(
            store
                .list_active_mutation_leases(Some(REPO.as_str()), None, 170_000)
                .unwrap()
                .is_empty()
        );

        let acq3 = store
            .acquire_mutation_lease(MutationLeaseAcquireInput {
                project_root: REPO.as_str(),
                lane_key: None,
                holder_id: "holder-a",
                lease_token: None,
                ttl_seconds: Some(30),
                workspace_id: None,
                pane_id: None,
                branch: None,
                intent: None,
                now_ms: 171_000,
            })
            .unwrap();
        assert!(matches!(
            acq3,
            MutationLeaseAcquireOutcome::Acquired { ref lease, .. } if lease.lease_epoch == 3
        ));
        drop(store);

        // 6. Rollback compatibility: a pinned v1.1.x schema-16 binary opens the same DB cleanly
        let pinned_v1_1_conn = open_connection(Some(&path)).unwrap();
        migrate_to(&pinned_v1_1_conn, 16, &MIGRATIONS[..16]).unwrap();
        drop(pinned_v1_1_conn);

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn agent_tasks_parent_session_device_id_migrates_losslessly_and_supports_v16_rollback() {
        let path = temp_db_path();
        {
            let conn = open_connection(Some(&path)).unwrap();
            migrate(&conn).unwrap();
            // Simulate a pre-existing agent_tasks table without parent_session_device_id
            conn.execute_batch(
                "CREATE TABLE agent_tasks (
                    task_id TEXT PRIMARY KEY NOT NULL,
                    parent_session_ref TEXT,
                    updated_at INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO agent_tasks (task_id, parent_session_ref, updated_at)
                VALUES ('task_local_legacy', 'br_local_session', 100);",
            )
            .unwrap();
        }

        let mut store = StateStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        // Existing local row preserves parent_session_device_id IS NULL
        assert_eq!(
            store
                .agent_task_parent_session("task_local_legacy")
                .unwrap(),
            Some((Some("br_local_session".to_owned()), None))
        );
        assert_eq!(
            store
                .agent_task_parent_session_device_id("task_local_legacy")
                .unwrap(),
            None
        );

        // Record a cross-device parent session
        store
            .record_agent_task_parent_session(
                "task_cross_device",
                Some("br_remote_session"),
                Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"),
                200,
            )
            .unwrap();
        assert_eq!(
            store
                .agent_task_parent_session("task_cross_device")
                .unwrap(),
            Some((
                Some("br_remote_session".to_owned()),
                Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned())
            ))
        );
        assert_eq!(
            store
                .agent_task_parent_session_device_id("task_cross_device")
                .unwrap(),
            Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned())
        );
        // Subsequent unbound or different write must never overwrite an existing bound parent session with NULL
        store
            .record_agent_task_parent_session("task_cross_device", None, None, 300)
            .unwrap();
        assert_eq!(
            store
                .agent_task_parent_session("task_cross_device")
                .unwrap(),
            Some((
                Some("br_remote_session".to_owned()),
                Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned())
            ))
        );

        // Cross-device caller-session binding and conflict fencing
        let digest = sha256_text("cross-device turn");
        store
            .rebind_cross_device_browser_caller_session(
                "connector:conn_1",
                "chatgpt",
                "caller-session-1",
                "br_remote_session",
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                &digest,
                5,
                200,
            )
            .unwrap();
        assert_eq!(
            store
                .resolve_browser_caller_session_qualified(
                    "connector:conn_1",
                    "chatgpt",
                    "caller-session-1"
                )
                .unwrap(),
            Some((
                "br_remote_session".to_owned(),
                Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned())
            ))
        );
        assert_eq!(
            store
                .resolve_browser_caller_session("connector:conn_1", "chatgpt", "caller-session-1")
                .unwrap(),
            Some("br_remote_session".to_owned())
        );
        // Stale generation is rejected
        assert_eq!(
            store
                .rebind_cross_device_browser_caller_session(
                    "connector:conn_1",
                    "chatgpt",
                    "caller-session-1",
                    "br_remote_session",
                    "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                    &digest,
                    4,
                    201,
                )
                .unwrap_err(),
            "browser_current_turn_stale"
        );
        // Different session or device on the same caller session is rejected as conflict
        assert_eq!(
            store
                .rebind_cross_device_browser_caller_session(
                    "connector:conn_1",
                    "chatgpt",
                    "caller-session-1",
                    "br_other_session",
                    "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                    &digest,
                    6,
                    202,
                )
                .unwrap_err(),
            "browser_caller_session_conflict"
        );
        drop(store);

        // Pinned v1.1.x schema-16 binary opens the DB cleanly after rollback
        let pinned_v1_1_conn = open_connection(Some(&path)).unwrap();
        migrate_to(&pinned_v1_1_conn, 16, &MIGRATIONS[..16]).unwrap();
        drop(pinned_v1_1_conn);

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn concurrent_first_open_of_fresh_store_serializes_wal_and_migrations() {
        // A fresh on-disk store opened by several threads at once must not
        // race: the journal_mode=WAL transition and the migration chain both
        // have to serialize. Looped with a fresh DB each round because a
        // single round only sometimes exposes the WAL-enable window.
        for round in 0..20 {
            let path = temp_db_path();
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
            let mut handles = Vec::new();
            for _ in 0..8 {
                let path = path.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    barrier.wait();
                    StateStore::open(&path).and_then(|store| store.schema_version())
                }));
            }
            let mut errors = Vec::new();
            for handle in handles {
                match handle.join().expect("first-open thread joins") {
                    Ok(version) => assert_eq!(version, SCHEMA_VERSION),
                    Err(error) => errors.push(error),
                }
            }
            assert!(
                errors.is_empty(),
                "concurrent first-open errors in round {round}: {errors:?}"
            );
            std::fs::remove_file(&path).ok();
            std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
            std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn service_preflight_reads_committed_wal_without_immutable_live_open_or_sidecars() {
        let dir = std::env::temp_dir().join(format!(
            "herdr-preflight-wal-{}-{}",
            std::process::id(),
            crate::tcc_auth::unix_now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = StateStore::open_in_dir(&dir, "state").unwrap();
        store
            .stage_runtime_generation("gen-a", "/tmp/a", &"a".repeat(64), "test", 100)
            .unwrap();
        store.activate_runtime_generation("gen-a", 100).unwrap();
        drop(store);

        assert!(!dir.join("state.db-wal").exists());
        assert!(!dir.join("state.db-shm").exists());

        let preflight_a = StateStore::open_existing_for_service_preflight(&dir).unwrap();
        assert_eq!(
            preflight_a
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            "gen-a"
        );
        drop(preflight_a);
        assert!(!dir.join("state.db-wal").exists());
        assert!(!dir.join("state.db-shm").exists());

        // Keep an active WAL writer open with a committed generation B while
        // state.db main file still reflects A. Preflight must observe B and
        // leave the directory bytes untouched.
        let mut writer = StateStore::open_in_dir(&dir, "state").unwrap();
        writer
            .stage_runtime_generation("gen-b", "/tmp/b", &"b".repeat(64), "test", 200)
            .unwrap();
        writer.activate_runtime_generation("gen-b", 200).unwrap();
        assert!(dir.join("state.db-wal").exists());
        let wal_before = std::fs::read(dir.join("state.db-wal")).unwrap();
        let db_before = std::fs::read(dir.join("state.db")).unwrap();

        let preflight_b = StateStore::open_existing_for_service_preflight(&dir).unwrap();
        assert_eq!(
            preflight_b
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            "gen-b"
        );
        drop(preflight_b);
        assert_eq!(std::fs::read(dir.join("state.db-wal")).unwrap(), wal_before);
        assert_eq!(std::fs::read(dir.join("state.db")).unwrap(), db_before);

        drop(writer);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn service_preflight_pending_byte_lock_refuses_live_writer_without_shm() {
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;

        let dir = std::env::temp_dir().join(format!(
            "herdr-preflight-pending-byte-{}-{}",
            std::process::id(),
            crate::tcc_auth::unix_now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = StateStore::open_in_dir(&dir, "state").unwrap();
        store
            .stage_runtime_generation("gen-a", "/tmp/a", &"a".repeat(64), "test", 100)
            .unwrap();
        store.activate_runtime_generation("gen-a", 100).unwrap();
        drop(store);

        assert!(!dir.join("state.db-wal").exists());
        assert!(!dir.join("state.db-shm").exists());

        // Hold SQLite's PENDING_BYTE write lock in a child process without -shm.
        let db_path = dir.join("state.db");
        let (parent_sock, child_sock) = UnixStream::pair().unwrap();
        let (ready_tx, ready_rx) = UnixStream::pair().unwrap();
        let child_sock_fd = child_sock.as_raw_fd();
        let parent_sock_fd = parent_sock.as_raw_fd();
        let ready_tx_fd = ready_tx.as_raw_fd();
        let ready_rx_fd = ready_rx.as_raw_fd();
        let db_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&db_path)
            .unwrap();
        let db_fd = db_file.as_raw_fd();

        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            unsafe {
                libc::close(parent_sock_fd);
                libc::close(ready_rx_fd);
                let fl = libc::flock {
                    l_start: 0x4000_0000,
                    l_len: 512,
                    l_pid: 0,
                    l_type: libc::F_WRLCK as libc::c_short,
                    l_whence: libc::SEEK_SET as libc::c_short,
                };
                if libc::fcntl(db_fd, libc::F_SETLK, &fl) != 0 {
                    libc::_exit(2);
                }
                let ok = [1u8];
                let _ = libc::write(ready_tx_fd, ok.as_ptr().cast(), 1);
                let mut buf = [0u8; 1];
                let _ = libc::read(child_sock_fd, buf.as_mut_ptr().cast(), 1);
                libc::_exit(0);
            }
        }
        drop(child_sock);
        drop(ready_tx);
        drop(db_file);

        let mut ready = [0u8; 1];
        use std::io::Read as _;
        let mut ready_reader = ready_rx;
        ready_reader.read_exact(&mut ready).unwrap();
        assert_eq!(ready[0], 1);

        let err =
            read_existing_service_preflight(&dir, read_active_runtime_generation_in).unwrap_err();
        assert!(
            err.contains("locked by an active connection"),
            "unexpected error: {err}"
        );

        let _ = parent_sock.shutdown(std::net::Shutdown::Write);
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert_eq!(status, 0);

        // Once the writer lock clears, the single-tx preflight succeeds cleanly without sidecars.
        let gen_record = read_existing_service_preflight(&dir, read_active_runtime_generation_in)
            .unwrap()
            .unwrap();
        assert_eq!(gen_record.generation_id, "gen-a");
        assert!(!dir.join("state.db-wal").exists());
        assert!(!dir.join("state.db-shm").exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn first_open_converges_after_a_peer_holds_the_write_lock_past_busy_timeout() {
        // A peer's bootstrap can hold the write lock longer than this
        // connection's busy_timeout (cold WAL fsync, on-access antivirus scan
        // on Windows), and the peer then releases the lock. The bootstrap chain
        // is idempotent, so the open must converge inside its own budget
        // instead of failing with `database is locked`.
        //
        // The holder is released only after the opener has reported its first
        // typed lock conflict, so the test cannot pass without an actual retry,
        // and it needs no wall-clock sleep.
        let path = temp_db_path();
        drop(StateStore::open(&path).unwrap());

        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = {
            let path = path.clone();
            std::thread::spawn(move || {
                let peer = open_connection(Some(&path)).unwrap();
                peer.execute_batch("BEGIN IMMEDIATE;").unwrap();
                held_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(30))
                    .expect("opener releases the lock holder");
                peer.execute_batch("COMMIT;").unwrap();
            })
        };
        held_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("peer takes the write lock");

        let (events_tx, events_rx) = std::sync::mpsc::channel();
        let opener = {
            let path = path.clone();
            std::thread::spawn(move || {
                let mut conn = open_connection(Some(&path)).unwrap();
                watch_first_open_events(Some(events_tx));
                let converged = run_first_open_schema_chain(&mut conn, first_open_deadline());
                watch_first_open_events(None);
                (converged, conn)
            })
        };
        let mut attempts = 0;
        let mut retries = 0;
        loop {
            match events_rx.recv_timeout(std::time::Duration::from_secs(30)) {
                Ok(FirstOpenEvent::Attempt) => attempts += 1,
                Ok(FirstOpenEvent::Busy) => {
                    retries += 1;
                    break;
                }
                Err(error) => panic!("opener never hit the peer's lock: {error}"),
            }
        }
        release_tx.send(()).unwrap();
        let (converged, _conn) = opener.join().expect("opener joins");
        holder.join().expect("holder joins");
        for event in events_rx.try_iter() {
            match event {
                FirstOpenEvent::Attempt => attempts += 1,
                FirstOpenEvent::Busy => retries += 1,
            }
        }
        assert!(
            retries >= 1 && attempts >= 2,
            "the open must retry after the peer's lock (attempts={attempts}, retries={retries})"
        );
        if let Err(error) = converged {
            panic!("concurrent first-open must converge, not fail: {error}");
        }

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }

    #[test]
    fn corrupt_schema_version_text_that_reads_like_a_lock_error_is_not_retried() {
        // The retry decision uses the SQLite error code, never the message text:
        // a corrupted schema_version whose value is the literal text
        // `database is locked` is permanent damage, so the open must fail on its
        // first attempt instead of waiting out the contention budget.
        let path = temp_db_path();
        drop(StateStore::open(&path).unwrap());
        let corrupt = open_connection(Some(&path)).unwrap();
        corrupt
            .execute(
                "UPDATE meta SET value = ?1 WHERE key = ?2",
                rusqlite::params!["database is locked", META_SCHEMA_VERSION],
            )
            .unwrap();
        drop(corrupt);

        let mut conn = open_connection(Some(&path)).unwrap();
        let (events_tx, events_rx) = std::sync::mpsc::channel();
        watch_first_open_events(Some(events_tx));
        let opened = run_first_open_schema_chain(&mut conn, first_open_deadline());
        watch_first_open_events(None);
        let events: Vec<_> = events_rx.try_iter().collect();

        let error = opened.expect_err("a corrupt schema version must fail closed");
        assert!(
            error.contains("invalid meta schema_version"),
            "unexpected error: {error}"
        );
        assert_eq!(
            events,
            vec![FirstOpenEvent::Attempt],
            "a permanent error must not be retried"
        );

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("sqlite-wal")).ok();
        std::fs::remove_file(path.with_extension("sqlite-shm")).ok();
    }
}

#[cfg(all(test, target_os = "macos"))]
mod bridge_binding_tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::unix::fs::MetadataExt;

    fn ids(path: &Path) -> (u64, u64) {
        let metadata = std::fs::metadata(path).unwrap();
        (metadata.dev(), metadata.ino())
    }

    /// Uses a local binding map, never the process registry, so moving the
    /// bound dir cannot disturb stores opened by concurrent tests.
    #[test]
    fn bridge_binding_is_decided_by_identity_not_spelling() {
        let root = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("bridge-binding-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("statecfg");
        drop(StateStore::open_in_dir(&dir, "state").unwrap());
        let mut bound = BTreeMap::new();
        bound.insert(dir.clone(), (ids(&dir), ids(&dir.join("state.db"))));
        let open = |path: PathBuf| governed_open_with(&bound, &path);

        // Unrelated stores elsewhere stay ungoverned while the bound dir is intact.
        assert!(open(root.join("other").join("state.db")).is_none());
        // Spelling aliases of the intact dir resolve to the same identity.
        assert!(matches!(open(dir.join("STATE.db")), Some(Ok(_))));
        assert!(matches!(
            open(root.join(".").join("statecfg").join("state.db")),
            Some(Ok(_))
        ));
        let firmlink = Path::new("/System/Volumes/Data").join(dir.strip_prefix("/").unwrap());
        if object_identity(&firmlink) == Some(ids(&dir)) {
            assert!(matches!(open(firmlink.join("state.db")), Some(Ok(_))));
        }
        assert!(matches!(open(dir.join("other.db")), Some(Err(_))));
        // A missing intermediate followed by `..` lands in the bound dir once
        // the open creates it, so it is governed before anything is created.
        let detour = dir.join("missing").join("..").join("state.db");
        assert!(matches!(open(detour), Some(Ok(_))));
        assert!(!dir.join("missing").exists(), "governance creates nothing");
        assert!(matches!(
            open(dir.join("missing").join("..").join("other.db")),
            Some(Err(_))
        ));

        // Moved away: the same dir object refuses (bound open re-proves the
        // canonical location), and so does every other spelling or location.
        let moved = root.join("moved-away");
        std::fs::rename(&dir, &moved).unwrap();
        std::fs::remove_file(moved.join("state.db")).unwrap();
        assert!(matches!(open(moved.join("state.db")), Some(Err(_))));
        assert!(matches!(
            open(root.join("\u{17f}tatecfg").join("state.db")),
            Some(Err(_))
        ));
        assert!(matches!(
            open(root.join("STATECFG").join("state.db")),
            Some(Err(_))
        ));
        assert!(matches!(
            open(root.join("anything").join("state.db")),
            Some(Err(_))
        ));
        assert!(
            !moved.join("state.db").exists(),
            "never recreated in the moved dir"
        );
        assert!(!dir.exists(), "never recreated at the bound location");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bridge_binding_refuses_conflicting_rebind() {
        let root = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("bridge-rebind-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        // The real dir identity keeps the registry consistent for concurrent
        // tests; only the store identity differs between the two bindings.
        let dir_id = ids(&root);
        assert!(
            bind_bridge_business_store(&root, (dir_id.0, dir_id.1 ^ 1), (dir_id.0, u64::MAX))
                .is_err(),
            "a binding must name the dir object it is registered for"
        );
        bind_bridge_business_store(&root, dir_id, (dir_id.0, u64::MAX)).unwrap();
        bind_bridge_business_store(&root, dir_id, (dir_id.0, u64::MAX)).unwrap();
        assert!(bind_bridge_business_store(&root, dir_id, (dir_id.0, u64::MAX - 1)).is_err());
        // Another spelling of the same dir object (a firmlink when available,
        // otherwise any path carrying the same dir identity) is the same binding.
        let firmlink = Path::new("/System/Volumes/Data").join(root.strip_prefix("/").unwrap());
        let alias = if object_identity(&firmlink) == Some(dir_id) {
            firmlink
        } else {
            std::env::temp_dir()
        };
        assert!(bind_bridge_business_store(&alias, dir_id, (dir_id.0, u64::MAX - 1)).is_err());
        bind_bridge_business_store(&alias, dir_id, (dir_id.0, u64::MAX)).unwrap();
        unbind_bridge_business_store_for_test(&root);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unaccepted_browser_dispatch_digests_excludes_current_and_non_uncertain_rows() {
        let mut store = StateStore::open(":memory:").unwrap();
        let ep = store
            .register_browser_endpoint(BrowserEndpointRegistrationInput {
                device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                profile_seed: "digest-filter-profile-seed",
                browser_family: "chrome",
                extension_version: "0.1.271",
                observed_at: 10,
            })
            .unwrap();
        store
            .observe_browser_provider(BrowserProviderObservationInput {
                endpoint_ref: &ep.endpoint_ref,
                provider: "chatgpt",
                adapter_protocol_version: 1,
                observation_generation: 7,
                capabilities_json: r#"{"operations":["composer.submit"]}"#,
                observed_at: 11,
            })
            .unwrap();
        let acct = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &ep.endpoint_ref,
                provider: "chatgpt",
                kind: "account",
                parent_ref: None,
                native_identity: "digest-filter-account",
                display_label: None,
                observation_generation: 7,
                observed_at: 12,
            })
            .unwrap();
        let s1 = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &ep.endpoint_ref,
                provider: "chatgpt",
                kind: "session",
                parent_ref: Some(&acct.resource_ref),
                native_identity: "digest-filter-session-1",
                display_label: None,
                observation_generation: 7,
                observed_at: 13,
            })
            .unwrap();
        let s2 = store
            .observe_browser_resource(BrowserResourceObservationInput {
                endpoint_ref: &ep.endpoint_ref,
                provider: "chatgpt",
                kind: "session",
                parent_ref: Some(&acct.resource_ref),
                native_identity: "digest-filter-session-2",
                display_label: None,
                observation_generation: 7,
                observed_at: 14,
            })
            .unwrap();
        let insert = |dispatch_id: &str, session_ref: &str, state: &str, digest: &str, ts: i64| {
            store
                .conn
                .execute(
                    "INSERT INTO browser_dispatches(
                        dispatch_id, endpoint_ref, provider, operation, target_session_ref,
                        request_digest, message_digest, message_canonical_digest,
                        required_apps_json, expected_generation, idempotency_key_digest,
                        delivery_state, created_at, updated_at
                    ) VALUES (?1, ?2, 'chatgpt', 'browser_dispatch.submit', ?3,
                        ?1, ?4, ?5, '[]', 7, ?1, ?6, ?7, ?7)",
                    params![
                        dispatch_id,
                        ep.endpoint_ref,
                        session_ref,
                        digest,
                        format!("canon-{digest}"),
                        state,
                        ts
                    ],
                )
                .unwrap();
        };

        let cur_id = "bd_0000000000000000000000000000000000000000000000000000000000000001";
        let prior_uncertain = "bd_0000000000000000000000000000000000000000000000000000000000000002";
        let prior_rejected = "bd_0000000000000000000000000000000000000000000000000000000000000003";
        let prior_unavail = "bd_0000000000000000000000000000000000000000000000000000000000000004";
        let prior_applied = "bd_0000000000000000000000000000000000000000000000000000000000000005";
        let foreign_uncertain =
            "bd_0000000000000000000000000000000000000000000000000000000000000006";

        insert(cur_id, &s1.resource_ref, "uncertain", "dig-current", 50);
        insert(
            prior_uncertain,
            &s1.resource_ref,
            "uncertain",
            "dig-uncertain",
            40,
        );
        insert(
            prior_rejected,
            &s1.resource_ref,
            "rejected",
            "dig-rejected",
            41,
        );
        insert(
            prior_unavail,
            &s1.resource_ref,
            "resource_unavailable",
            "dig-unavail",
            42,
        );
        insert(
            prior_applied,
            &s1.resource_ref,
            "applied",
            "dig-applied",
            43,
        );
        insert(
            foreign_uncertain,
            &s2.resource_ref,
            "uncertain",
            "dig-foreign",
            44,
        );

        let digests = store
            .unaccepted_browser_dispatch_digests_for_session(&s1.resource_ref, cur_id, 8)
            .unwrap();
        assert_eq!(
            digests,
            vec![(
                "dig-uncertain".to_owned(),
                Some("canon-dig-uncertain".to_owned())
            )]
        );
    }
}
