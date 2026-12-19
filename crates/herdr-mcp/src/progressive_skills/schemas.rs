//! Discoverability schemas for the herdr-mcp local/private method surface.
//!
//! The canonical wire names stay owned by the parent `progressive_skills`
//! module; this module owns only the JSON schema projection, its order, and the
//! `query` substring filter.

use super::{
    BROWSER_COMPOSER_SET_APPS_METHOD, BROWSER_COMPOSER_SET_REASONING_METHOD,
    BROWSER_DISPATCH_STATUS_METHOD, BROWSER_DISPATCH_STOP_METHOD, BROWSER_DISPATCH_SUBMIT_METHOD,
    BROWSER_ENDPOINT_INSPECT_METHOD, BROWSER_ENDPOINT_LIST_METHOD, BROWSER_HANDOFF_PREPARE_METHOD,
    BROWSER_MESSAGE_APPEND_METHOD, BROWSER_PAGE_ACTION_METHOD, BROWSER_PAGE_LIFECYCLE_METHOD,
    BROWSER_RESOURCE_INSPECT_METHOD, BROWSER_RESOURCE_LIST_METHOD, BROWSER_RESOURCE_RESOLVE_METHOD,
    BROWSER_SESSION_ARCHIVE_METHOD, BROWSER_SESSION_ARCHIVE_STATUS_METHOD,
    BROWSER_SESSION_CREATE_METHOD, BROWSER_SESSION_INSPECT_METHOD, BROWSER_SESSION_OPEN_METHOD,
    BROWSER_SPACE_CREATE_METHOD, BROWSER_SPACE_INSPECT_METHOD, BROWSER_SPACE_OPEN_METHOD,
    CLEANUP_PREVIEW_METHOD, CORE_STATUS_METHOD, CORE_TERMINALS_GET_METHOD,
    CORE_TERMINALS_LIST_METHOD, CORE_TERMINALS_READ_METHOD, CORE_TERMINALS_SEND_METHOD,
    DOUBAO_IMAGE_GENERATE_METHOD, DOUBAO_IMAGE_STATUS_METHOD, EXEC_WAIT_METHOD,
    GITHUB_STATUS_METHOD, LOCAL_DESCRIBE_METHOD, LOCAL_LIST_METHOD, LOCAL_LOAD_METHOD,
    MACHINE_EXEC_METHOD, MACHINE_FILE_EDIT_METHOD, MACHINE_FILE_READ_METHOD,
    MACHINE_FILE_WRITE_METHOD, MACHINE_LIST_METHOD, ORCHESTRATION_LEASE_ACQUIRE_METHOD,
    ORCHESTRATION_LEASE_LIST_METHOD, ORCHESTRATION_LEASE_RELEASE_METHOD,
    ORCHESTRATION_LEASE_RENEW_METHOD, PLANNING_ADVISE_METHOD, REQUEST_STATUS_METHOD,
    TERMINAL_DISPATCH_AGENT_METHOD, TERMINAL_EVENTS_METHOD, TERMINAL_EXEC_METHOD,
    TERMINAL_GET_METHOD, TERMINAL_KEYS_METHOD, TERMINAL_KILL_METHOD, TERMINAL_LABEL_METHOD,
    TERMINAL_LIST_METHOD, TERMINAL_PUT_METHOD, TERMINAL_READ_METHOD, TERMINAL_RM_METHOD,
    TERMINAL_RUN_METHOD, TERMINAL_SEARCH_METHOD, TERMINAL_SEND_METHOD,
    TERMINAL_VIEW_BLOB_READ_METHOD, TERMINAL_VIEW_FORMAT_METHOD, TERMINAL_WAIT_METHOD,
    TEXT_READ_METHOD, TEXT_WRITE_METHOD, WORK_MEMORY_APPEND_EVIDENCE_METHOD,
    WORK_MEMORY_APPEND_TURN_METHOD, WORK_MEMORY_BIND_METHOD, WORK_MEMORY_CHECKPOINT_PUT_METHOD,
    WORK_MEMORY_RESUME_METHOD, WORK_MEMORY_SEARCH_METHOD, WORK_PICKUP_METHOD,
    WORKSTATION_PREFLIGHT_METHOD,
};
use crate::prompt::{
    AGENT_TASK_ACK_METHOD, AGENT_TASK_DISPATCH_METHOD, AGENT_TASK_INBOX_METHOD,
    AGENT_TASK_REPORT_METHOD, AGENT_TASK_STATUS_METHOD,
};
use serde_json::{Value, json};

pub fn local_method_schemas(query: &str) -> Vec<Value> {
    let mut schemas = vec![
        json!({
            "method": LOCAL_LIST_METHOD,
            "source": "herdr_mcp_local",
            "params": {
                "properties": {"project_root": {"type": "string"}},
                "required": [],
                "empty": true,
            },
        }),
        json!({
            "method": LOCAL_DESCRIBE_METHOD,
            "source": "herdr_mcp_local",
            "params": {
                "properties": {
                    "id": {"type": "string"},
                    "project_root": {"type": "string"},
                },
                "required": ["id"],
                "empty": false,
            },
        }),
        json!({
            "method": LOCAL_LOAD_METHOD,
            "source": "herdr_mcp_local",
            "params": {
                "properties": {
                    "ids": {"type": "array", "items": {"type": "string"}},
                    "expected_digests": {"type": "object"},
                    "omit_unchanged": {
                        "type": "boolean",
                        "description": "with a matching expected digest, return the entry with unchanged=true instead of content",
                    },
                    "project_root": {"type": "string"},
                },
                "required": ["ids"],
                "empty": false,
            },
        }),
        json!({
            "method": PLANNING_ADVISE_METHOD,
            "source": "herdr_mcp_local",
            "access": "read_only",
            "advisory_only": true,
            "params": {
                "properties": {
                    "deterministic_tool": {"type": "string"},
                    "project_root": {"type": "string"},
                    "explicit_target": {"type": "string"},
                    "requires_code_edit": {"type": "boolean"},
                    "requires_shell": {"type": "boolean"},
                    "requires_vision": {"type": "boolean"},
                    "minimum_reasoning_tier": {"type": "integer", "minimum": 0, "maximum": 255},
                    "destructive_production_mutation": {"type": "boolean"},
                    "delegates_other_workers": {"type": "boolean"},
                    "supervisor": {
                        "type": "boolean",
                        "description": "true only when the planner designates this task's agent as the one supervisor allowed to re-dispatch workers; workers never re-dispatch",
                    },
                    "independent_units": {"type": "integer", "minimum": 1, "maximum": 64},
                    "ownership_isolated": {"type": "boolean"},
                    "shared_runtime_state": {"type": "boolean"},
                },
                "required": [],
                "empty": true,
            },
        }),
        json!({
            "method": AGENT_TASK_DISPATCH_METHOD,
            "source": "herdr_mcp_local",
            "access": "mutation",
            "description": "Dispatch one task card to an existing agent (target) or to a NEW agent in one call (spawn): create the pane, start the agent, wait for interactive readiness and prompt it without separate pane.split/agent.start calls. spawn and target are mutually exclusive and spawn requires idempotency_key; a replayed key never creates a second pane, tab or agent. Not herdr_exec: an exec result (including empty or missing stdout) is that command's evidence only and is never an Agent failure. Use the dispatch result's ok/submitted/status or explicit failure and uncertainty fields to assess submission; assess worker outcome from task lifecycle, inbox or a trusted report, never from command output.",
            "params": {
                "properties": {
                    "target": {"type": "string", "maxLength": 256, "description": "Exact agent/pane or explicit @idle, @kind, @kind:idle selector. Roles choose the first idle, delegation-safe pane in live snapshot order; never broadcast (@all is rejected). Replays retain the original resolved_target and candidate evidence. Omit when spawn is present."},
                    "spawn": {
                        "type": "object",
                        "description": "One-shot spawn-and-dispatch. Validated before any side effect; the whole chain is pane create -> agent.start -> bounded readiness -> normal dispatch, all sharing ONE caller-visible deadline. status/failed_step values are validate, pane_create, agent_start, agent_ready and prompt. A chain that runs out of budget before the prompt returns a resumable checkpoint (resumable:true with phase agent_start or agent_ready and the persisted pane facts); replaying the SAME idempotency_key continues from that pane/agent and prompts once, never creating a second pane, tab or agent. Other failures keep delivery_state not_delivered when the prompt was never sent and report the created pane/agent for reclaim.",
                        "properties": {
                            "kind": {"type": "string", "maxLength": 64, "description": "Required agent kind passed to agent.start (e.g. pi, codex, claude, grok). An unsupported kind fails at failed_step agent_start with the native code."},
                            "name": {"type": "string", "maxLength": 32, "description": "Optional agent name matching [a-z][a-z0-9_-]{0,31}; defaults to kind plus a short stable suffix derived from the idempotency_key."},
                            "workspace_id": {"type": "string", "maxLength": 256, "description": "Target workspace id or unique label. Required unless cwd is inside exactly one live workspace."},
                            "cwd": {"type": "string", "maxLength": 1024, "description": "Absolute cwd inside a managed project root from the live topology; defaults to the workspace checkout path. Validated lexically, never by canonicalizing or running git."},
                            "worktree": {
                                "type": "object",
                                "description": "Optional task-owned linked worktree created before the pane. Requires workspace_id; cwd is taken from the native worktree.create receipt and the receipt is persisted with the dispatch outcome.",
                                "properties": {
                                    "branch": {"type": "string", "maxLength": 256, "description": "Required branch or ref for worktree.create."},
                                    "base": {"type": "string", "maxLength": 256, "description": "Optional base ref passed to worktree.create."},
                                    "path": {"type": "string", "maxLength": 1024, "description": "Optional absolute checkout path inside a managed project root."}
                                },
                                "required": ["branch"],
                                "additionalProperties": false
                            },
                            "tab_label": {"type": "string", "maxLength": 64, "description": "Label for the new tab (default path only); defaults to the agent name."},
                            "split_from": {"type": "string", "maxLength": 256, "description": "Optional parent pane id for pane.split. Without it the pane is created as a new tab so the agent gets the full tab width. A horizontal split still respects the readable-width floor and fails with pane_split_too_narrow."},
                            "direction": {"type": "string", "enum": ["right", "down"], "description": "Split direction; requires split_from and defaults to right."},
                            "startup_timeout_ms": {"type": "integer", "minimum": 1, "maximum": 100000, "description": "Budget for the WHOLE one-call chain (pane create + agent.start + readiness + prompt submission), not just readiness. Defaults to 25000 so it fits a WebChat herdr_call without timeout_ms (Edge cuts at 30s; the link never exceeds 60s); the local CLI waits chain + 10s and never exceeds 120s. Every step gets only what is left, and a chain that cannot reach the prompt pauses in a resumable checkpoint instead of holding an in-flight key."}
                            ,
                            "model": {"type": "string", "maxLength": 256, "description": "Optional model alias (provider/id, bare id, optional :thinking). Validated against the kind's obtainable model list before any mutation; unknown aliases and kinds without a list fail with model_alias_unknown (validated:false) and no fallback. Delivered via the agent's documented model flag; a live schema that cannot carry it fails with model_delivery_unsupported."}
                        },
                        "required": ["kind"],
                    },
                    "workspace_id": {"type": "string", "maxLength": 256, "description": "Optional workspace scope for role resolution. Not applicable with spawn (use spawn.workspace_id)."},
                    "max_concurrent": {"type": "integer", "minimum": 1, "maximum": 16, "description": "Role selectors only: cap non-terminal tasks for this exact requested_target in the bound parent session, else parent_target, else caller-less global scope. Limit rejection is not_delivered."},
                    "text": {"type": "string", "maxLength": 65536},
                    "readonly": {"type": "boolean", "default": false, "description": "Audit-only boundary: when true, any target worktree HEAD/index/worktree change during dispatch is reported as readonly_violation."},
                    "owned_paths": {"type": "array", "maxItems": 128, "items": {"type": "string", "maxLength": 4096}, "description": "Optional path allowlist for dispatch audit; paths may be relative to the project root or absolute inside it; changes outside it return scope_violation."},
                    "repair_of": {
                        "type": "string",
                        "maxLength": 128,
                        "description": "Optional terminal receipt id this dispatch repairs. Each accepted repair spends one of that receipt's three repair attempts (repair.attempts on the receipt); an exhausted lane is terminal and further repairs are refused as repair_budget_exhausted / not_delivered before anything is submitted. Cannot be combined with spawn.",
                    },
                    "parent_target": {"type": "string", "maxLength": 256},
                    "idempotency_key": {"type": "string", "maxLength": 256},
                    "stall_after_ms": {"type": "integer", "minimum": 60000, "maximum": 7200000, "description": "Liveness stall threshold; defaults to 20 minutes. Stalled is non-terminal and never redispatched automatically."},
                    "max_runtime_ms": {"type": "integer", "minimum": 60000, "maximum": 86400000, "description": "Optional wall-clock run cap from task creation. Expiry emits agent_budget_exceeded to the parent (notify-only by default; on_budget interrupt sends one explicit C-c). Never terminates the task; recorded once in task.budget_events."},
                    "on_budget": {"type": "string", "enum": ["notify", "interrupt"], "description": "Budget expiry action; requires max_runtime_ms or stall_after_ms. Default notify. interrupt additionally sends one C-c to the task's own working pane."},
                    "inject_task_identity": {
                        "type": "boolean",
                        "default": false,
                        "description": "Append a bounded task_id/dispatch_id identity line and completion hint after fingerprinting. Replays never resubmit. Both ids are separate fields; callers must not assume their values are equal.",
                    },
                    "parent_session_ref": {
                        "type": "string",
                        "maxLength": 96,
                        "description": "Exact registered browser session ref. Takes precedence over current_user_message. WebChat requires an already-existing caller-session mapping equal to this ref; never creates a mapping. An unmapped caller gets explicit_parent_session_caller_session_unmapped. Any failed identity, generation, grant or mapping check leaves the task unstamped with no fallback; first-time binding uses the source-turn path without an explicit ref.",
                    },
                    "current_user_message": {
                        "type": "string",
                        "maxLength": 262144,
                        "description": "Ignored for binding when parent_session_ref is supplied. WebChat callers: the exact current user turn text (trimmed, non-empty). When it matches the observed source turn of your ChatGPT conversation, the task is stamped with that conversation's session as parent_session_ref so its session-scoped inbox and wake can see it; binding failure never fails the dispatch and is reported as parent_session {bound:false, reason}. Pass the user's turn text verbatim, omitting the app chip or keeping it as plain @herdr-mcp (never a markdown link or quoted); on bound:false report parent_session.reason and parent_session.diagnostic to the user.",
                    },
                    "wait": {
                        "type": "object",
                        "description": "A task wait timeout is a successful checkpoint: ok:true, wait.completed:false, wait.outcome:checkpoint, with the current lifecycle/liveness snapshot. Delivery failures remain failures. Re-check status/inbox rather than redispatching.",
                        "properties": {
                            "until": {"type": "array", "items": {"type": "string"}},
                            "timeout_ms": {"type": "integer", "minimum": 1, "maximum": 60000}
                        }
                    }
                },
                "required": ["text", "idempotency_key"],
                "empty": false,
            },
        }),
        json!({
            "method": crate::prompt::decision_gates::CREATE,
            "source": "herdr_mcp_local", "access": "mutation",
            "description": "Create one blocking decision gate on a visible non-terminal task. Bounds are UTF-8 bytes; control characters and duplicate options are rejected. Open gates block ack and completion, including worker_done.",
            "params": {"properties": {
                "task_id": {"type": "string", "minLength": 1, "maxLength": 128},
                "question": {"type": "string", "minLength": 1, "maxLength": 1024},
                "options": {"type": "array", "minItems": 2, "maxItems": 8, "uniqueItems": true, "items": {"type": "string", "minLength": 1, "maxLength": 128}}
            }, "required": ["task_id", "question", "options"], "empty": false}
        }),
        json!({
            "method": crate::prompt::decision_gates::STATUS,
            "source": "herdr_mcp_local", "access": "read_only",
            "params": {"properties": {"gate_id": {"type": "string", "minLength": 1, "maxLength": 128}}, "required": ["gate_id"], "empty": false}
        }),
        json!({
            "method": crate::prompt::decision_gates::CANCEL,
            "source": "herdr_mcp_local", "access": "mutation",
            "description": "Cancel an open gate only from its creating parent scope. Bot approvals never count as owner approval.",
            "params": {"properties": {"gate_id": {"type": "string", "minLength": 1, "maxLength": 128}}, "required": ["gate_id"], "empty": false}
        }),
        json!({
            "method": crate::prompt::decision_gates::RESOLVE,
            "source": "herdr_mcp_local", "access": "mutation",
            "description": "Always rejected from MCP, WebChat, browser and agent paths with gate_resolution_requires_human. Only independent local CLI agent gate resolve with a controlling interactive TTY and exact retyped option may resolve. Best-effort local attestation, not cryptographic proof.",
            "params": {"properties": {
                "gate_id": {"type": "string", "minLength": 1, "maxLength": 128},
                "resolution": {"type": "string", "minLength": 1, "maxLength": 128}
            }, "required": ["gate_id", "resolution"], "empty": false}
        }),
        json!({
            "method": AGENT_TASK_REPORT_METHOD,
            "source": "herdr_mcp_local",
            "access": "mutation",
            "description": "Trusted local IPC only; never available to WebChat callers. Matching task_id and dispatch_id are required. worker_done is durable and accepted exactly once. Late same-turn worker_done with matching turn_id recovers DeliveryUncertain(\"activity_start_timeout\") to Completed (status_source=\"worker_done\") when boot/history fences hold; post-recovery tasks also require matching turn_id to settle. Omitting turn_id returns worker_done_turn_required; a mismatched turn_id returns task_identity_mismatch. Other settled lifecycles (including boot mismatch, history gap, or other DeliveryUncertain reasons) preserve their settled lifecycle and never re-notify the parent. Heartbeats only refresh timestamps of non-terminal tasks. Summary is capped at 2048 UTF-8 bytes after control characters are stripped.",
            "params": {
                "properties": {
                    "task_id": {"type": "string", "minLength": 1, "maxLength": 128},
                    "dispatch_id": {"type": "string", "minLength": 1, "maxLength": 128},
                    "kind": {"type": "string", "enum": ["heartbeat", "worker_done"]},
                    "turn_id": {"type": "string", "minLength": 1, "maxLength": 128},
                    "summary": {"type": "string", "maxLength": 2048}
                },
                "required": ["task_id", "dispatch_id", "kind"],
                "empty": false
            }
        }),
        json!({
            "method": AGENT_TASK_STATUS_METHOD,
            "description": "Durable lifecycle and derived liveness (active or stalled). Stalled is non-terminal; no automatic redispatch. With `target` alone, answers which task currently occupies that pane (or its most recent task summary) — no inbox page needed. With `task_id`, or `idempotency_key` + `target`, looks up one exact task.",
            "source": "herdr_mcp_local",
            "access": "read_only",
            "params": {
                "properties": {
                    "task_id": {"type": "string", "maxLength": 128},
                    "idempotency_key": {"type": "string", "maxLength": 256},
                    "target": {"type": "string", "maxLength": 256},
                },
                "required": [],
                "empty": false,
            },
        }),
        json!({
            "method": MACHINE_LIST_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "description": "Return a partitioned read-only inventory of local workstation, enrolled Edge devices, and local herdr-core hc_machines without merging namespaces.",
            "params": {
                "properties": {},
                "required": [],
                "empty": true
            }
        }),
        json!({
            "method": MACHINE_EXEC_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "write",
            "description": "Run a non-interactive command on the native workstation/enrolled-device policy plane (using command/steps/project_root/workspace/timeout_ms with herdr_exec root allowlist, lease, and TCC gates) or on an unenrolled local herdr-core hc_machine (using hc_machine with command or argv, optional cwd/project_root, and timeout_ms; steps/workspace/lease_* are rejected). device and hc_machine are mutually exclusive; cross-plane terminal_ref is refused.",
            "params": {
                "properties": {
                    "device": {"type": ["string", "null"], "minLength": 5, "maxLength": 64},
                    "hc_machine": {"type": ["string", "null"], "minLength": 1, "maxLength": 128},
                    "command": {"type": ["string", "null"], "minLength": 1},
                    "argv": {"type": ["array", "null"], "minItems": 1, "maxItems": 64, "items": {"type": "string"}},
                    "steps": {"type": ["array", "null"], "items": {"type": "object"}},
                    "cwd": {"type": ["string", "null"], "minLength": 1},
                    "project_root": {"type": ["string", "null"], "minLength": 1},
                    "workspace": {"type": ["string", "null"], "minLength": 1},
                    "timeout_ms": {"type": ["integer", "null"]}
                },
                "required": [],
                "empty": false
            }
        }),
        json!({
            "method": MACHINE_FILE_READ_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "description": "Read a bounded file on the native workstation/enrolled-device policy plane (reusing herdr_fs_read root allowlist, secret-path, and TCC gates) or on an unenrolled local herdr-core hc_machine (with optional cwd). device and hc_machine are mutually exclusive.",
            "params": {
                "properties": {
                    "device": {"type": ["string", "null"], "minLength": 5, "maxLength": 64},
                    "hc_machine": {"type": ["string", "null"], "minLength": 1, "maxLength": 128},
                    "path": {"type": "string", "minLength": 1},
                    "cwd": {"type": ["string", "null"], "minLength": 1},
                    "start_line": {"type": ["integer", "null"]},
                    "end_line": {"type": ["integer", "null"]},
                    "max_bytes": {"type": ["integer", "null"]}
                },
                "required": ["path"],
                "empty": false
            }
        }),
        json!({
            "method": MACHINE_FILE_WRITE_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "write",
            "description": "Write a file on the native workstation/enrolled-device policy plane (reusing herdr_fs_write root allowlist, lease, overwrite/dirty-check, and TCC gates) or on an unenrolled local herdr-core hc_machine (with optional cwd; overwrite=false and confirm_dirty are rejected on hc_machine). device and hc_machine are mutually exclusive.",
            "params": {
                "properties": {
                    "device": {"type": ["string", "null"], "minLength": 5, "maxLength": 64},
                    "hc_machine": {"type": ["string", "null"], "minLength": 1, "maxLength": 128},
                    "path": {"type": "string", "minLength": 1},
                    "cwd": {"type": ["string", "null"], "minLength": 1},
                    "content": {"type": "string"},
                    "overwrite": {"type": ["boolean", "null"]},
                    "confirm_dirty": {"type": ["boolean", "null"]}
                },
                "required": ["path", "content"],
                "empty": false
            }
        }),
        json!({
            "method": MACHINE_FILE_EDIT_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "write",
            "description": "Edit a file on the native workstation/enrolled-device policy plane (reusing herdr_fs_edit root allowlist, lease, dirty-check, and TCC gates) or on an unenrolled local herdr-core hc_machine (with optional cwd; confirm_dirty is rejected on hc_machine). device and hc_machine are mutually exclusive.",
            "params": {
                "properties": {
                    "device": {"type": ["string", "null"], "minLength": 5, "maxLength": 64},
                    "hc_machine": {"type": ["string", "null"], "minLength": 1, "maxLength": 128},
                    "path": {"type": "string", "minLength": 1},
                    "cwd": {"type": ["string", "null"], "minLength": 1},
                    "old_string": {"type": "string", "minLength": 1},
                    "new_string": {"type": "string"},
                    "confirm_dirty": {"type": ["boolean", "null"]}
                },
                "required": ["path", "old_string", "new_string"],
                "empty": false
            }
        }),
        json!({
            "method": REQUEST_STATUS_METHOD,
            "source": "herdr_mcp_local",
            "access": "read_only",
            "description": "1.2/S2: query the bounded request ledger by client_request_id or runtime request_id. State vocabulary: pending | applied | rejected | not_delivered | unknown; a missing or expired key reports state=unknown with found=false.",
            "params": {
                "properties": {
                    "request_id": {"type": "string", "maxLength": 64},
                    "client_request_id": {"type": "string", "maxLength": 256},
                },
                "required": [],
                "empty": false,
            },
        }),
        json!({
            "method": AGENT_TASK_INBOX_METHOD,
            "source": "herdr_mcp_local",
            "access": "read_only",
            "params": {
                "properties": {
                    "workspace_id": {"type": "string", "maxLength": 128},
                    "parent_target": {"type": "string", "maxLength": 256},
                    "parent_session_ref": {"type": "string", "maxLength": 256},
                    "include_acknowledged": {"type": "boolean"},
                    "advisory": {"type": "boolean"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 512},
                    "wait_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 60000,
                        "description": "Optional bounded long-poll budget. Returns as soon as an unacknowledged terminal task is in scope; deterministic task facts only, no advisory or semantic work."
                    },
                    "receipt_id": {
                        "type": "string",
                        "maxLength": 128,
                        "description": "Optional exact receipt id (aliases task_id). Applies to the default list, the bounded wait, the archive and the stats view."
                    },
                    "status": {
                        "type": "string",
                        "maxLength": 64,
                        "description": "Optional lifecycle or terminal status filter (completed, failed, blocked, delivery_uncertain, running, ...)."
                    },
                    "since_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional unix-millisecond lower bound on the receipt's updated_at_ms."
                    },
                    "view": {
                        "type": "string",
                        "enum": ["full", "compact", "archive", "stats"],
                        "description": "Optional task projection; compact keeps ids, target, pane, lifecycle, liveness, terminal/acknowledged flags, timestamps, the awaiting_children hold fact and the bounded final_excerpt when captured. final_excerpt is omitted, not degraded, when the child pane is narrower than 40 columns: a TUI agent hard-wraps its own layout there, so the only readable options are reading the pane or giving the agent a wider pane (a new tab, a reused wide pane, or a down split)."
                    },
                },
                "required": [],
                "empty": true,
            },
        }),
        json!({
            "method": AGENT_TASK_ACK_METHOD,
            "source": "herdr_mcp_local",
            "access": "mutation",
            "params": {
                "properties": {
                    "task_id": {"type": "string", "maxLength": 128},
                    "task_ids": {
                        "type": "array",
                        "items": {"type": "string", "maxLength": 128},
                        "minItems": 1,
                        "maxItems": 32,
                        "uniqueItems": true,
                        "description": "Optional batch alternative to task_id; out-of-scope or unknown ids are reported as not_found. Cannot be combined with workspace_id, target, or before_ms; that mix is rejected as invalid_params."
                    },
                    "workspace_id": {
                        "type": "string",
                        "maxLength": 128,
                        "description": "Scoped bulk ack: acknowledge every still-unacknowledged terminal receipt in this workspace. Requires no task_id/task_ids; may be combined with target and before_ms. Receipts with an open decision gate are never acked and are reported in skipped_gated."
                    },
                    "target": {
                        "type": "string",
                        "maxLength": 256,
                        "description": "Scoped bulk ack: acknowledge still-unacknowledged terminal receipts whose target or pane matches."
                    },
                    "before_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Scoped bulk ack: only receipts whose updated_at_ms is at or before this unix-millisecond cutoff."
                    },
                },
                "required": [],
                "empty": false,
            },
        }),
        json!({
            "method": GITHUB_STATUS_METHOD,
            "source": "herdr_mcp_local",
            "params": {
                "properties": {
                    "project_root": {"type": "string"},
                    "repository": {"type": "string"},
                    "pr_number": {"type": "integer", "minimum": 1},
                    "previous_fingerprint": {"type": "string"},
                    "wait_ms": {"type": "integer", "minimum": 1, "maximum": 20000},
                },
                "required": ["project_root"],
                "empty": false,
            },
        }),
        json!({
            "method": CLEANUP_PREVIEW_METHOD,
            "source": "herdr_mcp_local",
            "params": {
                "properties": {
                    "project_root": {"type": "string"},
                    "target_ref": {"type": "string"},
                },
                "required": ["project_root"],
                "empty": false,
            },
        }),
        json!({
            "method": EXEC_WAIT_METHOD,
            "source": "herdr_mcp_local",
            "params": {
                "properties": {
                    "session_id": {"type": "string"},
                    "stream": {"type": "string", "enum": ["stdout", "stderr", "both"]},
                    "offset": {"type": "integer", "minimum": 0, "maximum": 9007199254740991_i64},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 262144},
                    "timeout_ms": {"type": "integer", "minimum": 1, "maximum": 20000},
                },
                "required": ["session_id"],
                "empty": false,
            },
        }),
        json!({
            "method": TEXT_READ_METHOD,
            "source": "herdr_mcp_local",
            "params": {
                "properties": {
                    "path": {"type": "string"},
                    "max_bytes": {"type": "integer", "minimum": 1, "maximum": 262144},
                },
                "required": ["path"],
                "empty": false,
            },
        }),
        json!({
            "method": TEXT_WRITE_METHOD,
            "source": "herdr_mcp_local",
            "params": {
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"},
                    "sha256": {"type": "string"},
                    "overwrite": {"type": "boolean"},
                    "backup": {"type": "boolean"},
                },
                "required": ["path", "content", "sha256"],
                "empty": false,
            },
        }),
        json!({
            "method": WORK_PICKUP_METHOD,
            "source": "herdr_mcp_local",
            "access": "read_only",
            "params": {
                "properties": {
                    "worktree": {"type": "string", "maxLength": 4096},
                    "project_root": {"type": "string", "maxLength": 4096},
                    "project_ref": {"type": "string", "maxLength": 512},
                    "cwd": {"type": "string", "maxLength": 4096},
                    "pane": {"type": "string", "maxLength": 256},
                    "limit_per_section": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 50,
                        "default": 20,
                    },
                    "sections": {
                        "type": "array",
                        "items": {
                            "type": "string",
                            "enum": ["goals", "preferences", "mistakes", "tasks"],
                        },
                        "minItems": 1,
                    },
                    "query": {"type": "string", "maxLength": 512},
                    "include_archived": {"type": "boolean", "default": false},
                    "include_markdown": {"type": "boolean", "default": false},
                    "max_bytes": {"type": "integer", "minimum": 1, "maximum": 245760},
                },
                "required": [],
                "description": "Pass worktree or project_root (or cwd/pane to resolve the caller's project); with no selector, lists projects that have handoffs. The response is a bounded projection (projection.v=1): sections are capped by limit_per_section (default 20, max 50), optional sections/query filters, total_counts/archived_counts/truncated metadata, and the full workspace git context. handoff_md is empty unless include_markdown=true, and the trailing relay-memory JSON comment is never returned.",
            },
        }),
        json!({
            "method": WORK_MEMORY_BIND_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "params": {
                "properties": {
                    "continuity_id": {"type": "string", "maxLength": 160},
                    "project_ref": {"type": "string", "maxLength": 512},
                    "repo_id": {"type": "string", "maxLength": 512},
                    "work_chain_id": {"type": "string", "maxLength": 128},
                    "provider": {"type": "string", "maxLength": 32},
                    "account_ref": {"type": ["string", "null"], "maxLength": 256},
                    "space_ref": {"type": ["string", "null"], "maxLength": 512},
                    "session_ref": {"type": "string", "maxLength": 512},
                    "bound_at": {"type": "integer", "minimum": 0},
                },
                "required": ["continuity_id", "project_ref", "repo_id", "work_chain_id", "provider", "session_ref", "bound_at"],
                "empty": false,
            },
        }),
        json!({
            "method": WORK_MEMORY_APPEND_TURN_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "params": {
                "properties": {
                    "continuity_id": {"type": "string", "maxLength": 160},
                    "provider": {"type": "string", "maxLength": 32},
                    "account_ref": {"type": ["string", "null"], "maxLength": 256},
                    "space_ref": {"type": ["string", "null"], "maxLength": 512},
                    "session_ref": {"type": "string", "maxLength": 512},
                    "provider_message_ref": {"type": "string", "maxLength": 512},
                    "role": {"type": "string", "maxLength": 32},
                    "text": {"type": "string", "maxLength": 262144},
                    "fingerprint": {"type": ["string", "null"], "maxLength": 256},
                    "observed_at": {"type": "integer", "minimum": 0},
                },
                "required": ["continuity_id", "provider", "session_ref", "provider_message_ref", "role", "text", "observed_at"],
                "empty": false,
            },
        }),
        json!({
            "method": WORK_MEMORY_APPEND_EVIDENCE_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "params": {
                "properties": {
                    "continuity_id": {"type": "string", "maxLength": 160},
                    "kind": {"type": "string", "maxLength": 32},
                    "content": {"type": "string", "maxLength": 262144},
                    "provider": {"type": ["string", "null"], "maxLength": 32},
                    "account_ref": {"type": ["string", "null"], "maxLength": 256},
                    "space_ref": {"type": ["string", "null"], "maxLength": 512},
                    "session_ref": {"type": ["string", "null"], "maxLength": 512},
                    "portable_source": {
                        "type": ["object", "null"],
                        "properties": {
                            "repo_id": {"type": "string", "maxLength": 512},
                            "commit_sha": {"type": "string", "maxLength": 64},
                            "repo_relative_path": {"type": "string", "maxLength": 1024},
                            "line_start": {"type": ["integer", "null"]},
                            "line_end": {"type": ["integer", "null"]},
                        },
                        "required": ["repo_id", "commit_sha", "repo_relative_path"],
                        "additionalProperties": false,
                    },
                    "created_at": {"type": "integer", "minimum": 0},
                },
                "required": ["continuity_id", "kind", "content", "created_at"],
                "empty": false,
            },
        }),
        json!({
            "method": WORK_MEMORY_CHECKPOINT_PUT_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "params": {
                "properties": {
                    "continuity_id": {"type": "string", "maxLength": 160},
                    "expected_checkpoint_revision": {"type": "integer", "minimum": 0},
                    "summary": {"type": "string", "maxLength": 8192},
                    "checkpoint_json": {"type": "string", "maxLength": 65536},
                    "through_message_id": {"type": ["string", "null"], "maxLength": 512},
                    "through_evidence_id": {"type": ["string", "null"], "maxLength": 128},
                    "created_at": {"type": "integer", "minimum": 0},
                },
                "required": ["continuity_id", "expected_checkpoint_revision", "summary", "checkpoint_json", "created_at"],
                "anyOf": [
                    {
                        "properties": {
                            "through_message_id": {"type": "string", "minLength": 1, "maxLength": 512},
                        },
                        "required": ["through_message_id"],
                    },
                    {
                        "properties": {
                            "through_evidence_id": {"type": "string", "minLength": 1, "maxLength": 128},
                        },
                        "required": ["through_evidence_id"],
                    },
                ],
                "empty": false,
            },
        }),
        json!({
            "method": WORK_MEMORY_RESUME_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "params": {
                "properties": {
                    "project_ref": {"type": "string", "maxLength": 512},
                    "repo_id": {"type": "string", "maxLength": 512},
                    "work_chain_id": {"type": "string", "maxLength": 128},
                    "max_turns": {"type": "integer", "minimum": 1, "maximum": 64},
                },
                "required": ["project_ref", "repo_id", "work_chain_id"],
                "empty": false,
            },
        }),
        json!({
            "method": WORK_MEMORY_SEARCH_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 2,
            "params": {
                "properties": {
                    "project_ref": {"type": "string", "maxLength": 512},
                    "repo_id": {"type": "string", "maxLength": 512},
                    "work_chain_id": {"type": "string", "maxLength": 128},
                    "query": {"type": "string", "maxLength": 512},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 20},
                    "cursor": {"type": "string", "maxLength": 4096},
                },
                "required": [],
                "oneOf": [
                    {"required": ["project_ref", "repo_id", "work_chain_id", "query"]},
                    {"required": ["cursor"]},
                ],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_ENDPOINT_LIST_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "params": {
                "properties": {
                    "limit": {"type": "integer", "minimum": 1, "maximum": 64},
                },
                "required": [],
                "empty": true,
            },
        }),
        json!({
            "method": BROWSER_ENDPOINT_INSPECT_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "params": {
                "properties": {
                    "endpoint_ref": {"type": "string", "maxLength": 96},
                },
                "required": ["endpoint_ref"],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_RESOURCE_LIST_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "params": {
                "properties": {
                    "endpoint_ref": {"type": ["string", "null"], "maxLength": 96},
                    "provider": {"type": ["string", "null"], "maxLength": 32},
                    "kind": {"type": ["string", "null"], "enum": ["account", "space", "session", null]},
                    "parent_ref": {"type": ["string", "null"], "maxLength": 96},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 64},
                },
                "required": [],
                "empty": true,
            },
        }),
        json!({
            "method": BROWSER_RESOURCE_INSPECT_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "params": {
                "properties": {
                    "resource_ref": {"type": "string", "maxLength": 96},
                },
                "required": ["resource_ref"],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_RESOURCE_RESOLVE_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "params": {
                "properties": {
                    "endpoint_ref": {"type": "string", "maxLength": 96},
                    "provider": {"type": "string", "maxLength": 32},
                    "kind": {"type": "string", "enum": ["account", "space", "session"]},
                    "parent_ref": {"type": ["string", "null"], "maxLength": 96},
                    "display_label": {"type": ["string", "null"], "maxLength": 256},
                    "expected_observation_generation": {"type": ["integer", "null"], "minimum": 1},
                },
                "required": ["endpoint_ref", "provider", "kind"],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_SPACE_CREATE_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "mutation",
            "params": {
                "properties": {
                    "endpoint_ref": {"type": "string", "maxLength": 96},
                    "provider": {"type": "string", "maxLength": 32},
                    "account_ref": {"type": "string", "maxLength": 96},
                    "display_label": {"type": "string", "maxLength": 256},
                    "expected_generation": {"type": "integer", "minimum": 1},
                    "idempotency_key": {"type": "string", "maxLength": 256},
                },
                "required": ["endpoint_ref", "provider", "account_ref", "display_label", "expected_generation", "idempotency_key"],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_SPACE_OPEN_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "mutation",
            "params": {
                "properties": {
                    "space_ref": {"type": "string", "maxLength": 96},
                    "expected_generation": {"type": "integer", "minimum": 1},
                    "idempotency_key": {"type": "string", "maxLength": 256},
                },
                "required": ["space_ref", "expected_generation", "idempotency_key"],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_SPACE_INSPECT_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "params": {
                "properties": {
                    "space_ref": {"type": ["string", "null"], "maxLength": 96},
                    "endpoint_ref": {"type": ["string", "null"], "maxLength": 96},
                    "provider": {"type": ["string", "null"], "maxLength": 32},
                    "account_ref": {"type": ["string", "null"], "maxLength": 96},
                    "display_label": {"type": ["string", "null"], "maxLength": 256},
                },
                "required": [],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_SESSION_CREATE_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "mutation",
            "params": {
                "properties": {
                    "source_url": {"type": ["string", "null"], "maxLength": 2048},
                    "source_session_ref": {
                        "type": "string",
                        "maxLength": 96,
                        "description": "Optional exact observed source session for source_url ambiguity across accounts; URL and resource generation must match."
                    },
                    "endpoint_ref": {"type": "string", "maxLength": 96},
                    "provider": {"type": "string", "maxLength": 32},
                    "account_ref": {"type": "string", "maxLength": 96},
                    "space_ref": {"type": ["string", "null"], "maxLength": 96},
                    "display_label": {"type": "string", "maxLength": 256},
                    "message": {"type": "string", "maxLength": 262144},
                    "reasoning_effort": {"type": ["string", "null"], "enum": ["economy", "balanced", "thorough", null]},
                    "required_apps": {"type": ["array", "null"], "maxItems": 32, "items": {"type": "string", "maxLength": 64}},
                    "expected_generation": {"type": "integer", "minimum": 1},
                    "idempotency_key": {"type": "string", "maxLength": 256},
                    "work_chain_id": {"type": ["string", "null"], "maxLength": 128},
                    "lane_id": {"type": ["string", "null"], "maxLength": 160},
                },
                "required": ["message", "idempotency_key"],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_SESSION_OPEN_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "mutation",
            "params": {
                "properties": {
                    "session_ref": {"type": "string", "maxLength": 96},
                    "expected_generation": {"type": "integer", "minimum": 1},
                    "idempotency_key": {"type": "string", "maxLength": 256},
                },
                "required": ["session_ref", "expected_generation", "idempotency_key"],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_SESSION_ARCHIVE_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "mutation",
            "params": {
                "properties": {
                    "session_ref": {"type": ["string", "null"], "maxLength": 96},
                    "current_user_message": {"type": ["string", "null"], "maxLength": 262144},
                    "expected_generation": {"type": ["integer", "null"], "minimum": 1},
                    "idempotency_key": {"type": "string", "maxLength": 256},
                },
                "required": ["idempotency_key"],
                "oneOf": [
                    {"required": ["session_ref", "expected_generation"]},
                    {"required": ["current_user_message"]},
                ],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_SESSION_ARCHIVE_STATUS_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "params": {
                "properties": {
                    "session_ref": {"type": "string", "maxLength": 96},
                    "expected_generation": {"type": "integer", "minimum": 1},
                },
                "required": ["session_ref", "expected_generation"],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_SESSION_INSPECT_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "params": {
                "properties": {
                    "session_ref": {"type": "string", "maxLength": 96},
                },
                "required": ["session_ref"],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_MESSAGE_APPEND_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "mutation",
            "params": {
                "properties": {
                    "session_ref": {"type": "string", "maxLength": 96},
                    "message": {"type": "string", "maxLength": 262144},
                    "expected_generation": {"type": "integer", "minimum": 1},
                    "idempotency_key": {"type": "string", "maxLength": 256},
                },
                "required": ["session_ref", "message", "expected_generation", "idempotency_key"],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_COMPOSER_SET_REASONING_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "mutation",
            "params": {
                "properties": {
                    "session_ref": {"type": "string", "maxLength": 96},
                    "reasoning_effort": {"type": "string", "enum": ["economy", "balanced", "thorough"]},
                    "expected_generation": {"type": "integer", "minimum": 1},
                    "idempotency_key": {"type": "string", "maxLength": 256},
                },
                "required": ["session_ref", "reasoning_effort", "expected_generation", "idempotency_key"],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_COMPOSER_SET_APPS_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "mutation",
            "params": {
                "properties": {
                    "session_ref": {"type": "string", "maxLength": 96},
                    "required_apps": {"type": "array", "maxItems": 32, "items": {"type": "string", "maxLength": 64}},
                    "expected_generation": {"type": "integer", "minimum": 1},
                    "idempotency_key": {"type": "string", "maxLength": 256},
                },
                "required": ["session_ref", "required_apps", "expected_generation", "idempotency_key"],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_DISPATCH_SUBMIT_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "mutation",
            "params": {
                "properties": {
                    "session_ref": {"type": "string", "maxLength": 96},
                    "message": {"type": "string", "maxLength": 262144},
                    "reasoning_effort": {"type": ["string", "null"], "enum": ["economy", "balanced", "thorough", null]},
                    "required_apps": {"type": ["array", "null"], "maxItems": 32, "items": {"type": "string", "maxLength": 64}},
                    "expected_generation": {"type": "integer", "minimum": 1},
                    "idempotency_key": {"type": "string", "maxLength": 256},
                    "work_chain_id": {"type": ["string", "null"], "maxLength": 128},
                    "lane_id": {"type": ["string", "null"], "maxLength": 160},
                },
                "required": ["session_ref", "message", "expected_generation", "idempotency_key"],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_DISPATCH_STATUS_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "params": {
                "properties": {
                    "dispatch_id": {"type": "string", "maxLength": 96},
                },
                "required": ["dispatch_id"],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_DISPATCH_STOP_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "mutation",
            "params": {
                "properties": {
                    "dispatch_id": {"type": "string", "maxLength": 96},
                    "expected_generation": {"type": "integer", "minimum": 1},
                    "idempotency_key": {"type": "string", "maxLength": 256},
                },
                "required": ["dispatch_id", "expected_generation", "idempotency_key"],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_PAGE_LIFECYCLE_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "mutation",
            "params": {
                "properties": {
                    "endpoint_ref": {"type": "string", "maxLength": 96},
                    "action": {"type": "string", "enum": ["open", "claim", "release", "finalize"]},
                    "target_origin": {"type": ["string", "null"], "maxLength": 4096},
                    "url": {"type": ["string", "null"], "maxLength": 4096},
                    "page_ref": {"type": ["string", "null"], "maxLength": 67},
                    "idempotency_key": {"type": ["string", "null"], "maxLength": 256},
                },
                "required": ["endpoint_ref", "action"],
                "oneOf": [
                    {
                        "properties": {"action": {"enum": ["open", "claim"]}},
                        "required": ["target_origin", "url", "idempotency_key"],
                    },
                    {
                        "properties": {"action": {"enum": ["release", "finalize"]}},
                        "required": ["page_ref"],
                    },
                ],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_PAGE_ACTION_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "mutation",
            "params": {
                "properties": {
                    "endpoint_ref": {"type": "string", "maxLength": 96},
                    "page_ref": {"type": "string", "maxLength": 67},
                    "action": {"type": "string",  "enum": ["observe", "click", "hover", "fill", "expect", "screenshot", "scroll", "extract", "extract_table", "press", "navigate", "reload", "back", "forward"]},
                    "max_chars": {"type": ["integer", "null"], "minimum": 1, "maximum": 100000},
                    "element_offset": {"type": ["integer", "null"], "minimum": 0, "maximum": 4096, "description": "observe only: skip this many eligible, visible controls before building refs. A response still holds at most 128 refs and reports next_element_offset (null at the end). Each observation mints a new generation, so page, re-observe, then act."},
                    "generation": {"type": ["string", "null"], "maxLength": 256},
                    "ref": {"type": ["string", "null"], "maxLength": 256},
                    "value": {"type": ["string", "null"], "maxLength": 10000},
                    "condition": {"type": ["string", "null"], "enum": ["document_ready", "url_equals", "text_present", "text_absent", "element_present", "element_absent", "input_value_equals", "input_value_contains", "element_checked", "element_selected", "element_class_contains", "element_visible", "element_enabled", null]},
                    "timeout_ms": {"type": ["integer", "null"], "minimum": 0, "maximum": 5000},
                    "idempotency_key": {"type": ["string", "null"], "maxLength": 256},
                    "direction": {"type": ["string", "null"], "enum": ["up", "down", null]},
                    "amount": {"type": ["integer", "null"], "minimum": 1, "maximum": 1500},
                    "max_rows": {"type": ["integer", "null"], "minimum": 1, "maximum": 100},
                    "expected_url": {"type": "string", "maxLength": 4096, "description": "Click/back/forward only: explicit absolute same-origin destination to verify after a navigation, including a history move. Never auto-retry an unverified navigation."},
                    "url": {"type": "string", "maxLength": 4096, "description": "navigate only: explicit absolute same-origin destination URL on an owned BrowserPage. Reuses the mutation ledger and advances the page generation."},
                    "page_generation": {"type": ["integer", "null"], "minimum": 1, "description": "navigate/reload/back/forward only: current page_generation from the page view; the page record advances it after a verified navigation."},
                    "key": {"type": ["string", "null"], "enum": ["Enter", "Escape", "Tab", "Backspace", "Delete", "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight", "Home", "End", "PageUp", "PageDown", "Space", null]},
                    "include_observation": {"type": ["boolean", "null"], "description": "Mutation actions only: when true, run an immediate bounded post-action observe on the same page after an applied mutation and attach post_observation (with a fresh generation and refs) without altering the mutation delivery verdict."},
                },
                "required": ["endpoint_ref", "page_ref", "action"],
                "oneOf": [
                    {
                        "properties": {"action": {"enum": ["observe"]}},
                    },
                    {
                        "properties": {"action": {"enum": ["click"]}},
                        "required": ["generation", "ref", "idempotency_key"],
                    },
                    {
                        "properties": {"action": {"enum": ["hover"]}},
                        "required": ["generation", "ref", "idempotency_key"],
                    },
                    {
                        "properties": {"action": {"enum": ["fill"]}},
                        "required": ["generation", "ref", "value", "idempotency_key"],
                    },
                    {
                        "properties": {"action": {"enum": ["expect"]}},
                        "required": ["condition"],
                        "oneOf": [
                            {"properties": {"condition": {"enum": ["document_ready"]}}},
                            {"properties": {"condition": {"enum": ["url_equals", "text_present", "text_absent", "element_present", "element_absent"]}}, "required": ["value"]},
                            {"properties": {"condition": {"enum": ["input_value_equals", "input_value_contains", "element_class_contains"]}}, "required": ["generation", "ref", "value"]},
                            {"properties": {"condition": {"enum": ["element_checked", "element_selected", "element_visible", "element_enabled"]}}, "required": ["generation", "ref"]}
                        ],
                    },
                    {
                        "properties": {"action": {"enum": ["screenshot"]}},
                    },
                    { "properties": {"action": {"enum": ["scroll"]}}, "required": ["generation", "direction", "idempotency_key"] },
                    { "properties": {"action": {"enum": ["extract", "extract_table"]}}, "required": ["generation", "ref"] },
                    { "properties": {"action": {"enum": ["press"]}}, "required": ["generation", "key", "idempotency_key"]
                    },
                    {"properties": {"action": {"enum": ["navigate"]}}, "required": ["page_generation", "url", "idempotency_key"]},
                    {"properties": {"action": {"enum": ["reload"]}}, "required": ["page_generation", "idempotency_key"]},
                    {"properties": {"action": {"enum": ["back", "forward"]}}, "required": ["page_generation", "expected_url", "idempotency_key"]},
                ],
                "empty": false,
            },
        }),
        json!({
            "method": BROWSER_HANDOFF_PREPARE_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "params": {
                "properties": {
                    "continuity_id": {"type": "string", "maxLength": 160},
                    "source_url": {"type": "string", "maxLength": 2048},
                    "objective": {"type": ["string", "null"], "maxLength": 1024},
                    "work_chain_id": {"type": ["string", "null"], "maxLength": 128},
                    "handoff_id": {"type": ["string", "null"], "maxLength": 96}
                },
                "required": ["continuity_id", "source_url"],
                "empty": false
            }
        }),
        json!({
            "method": crate::codex_history::LIST_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "params": {
                "properties": {
                    "project_root": {"type": "string", "maxLength": 4096},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 100}
                },
                "required": ["project_root"],
                "empty": false
            }
        }),
        json!({
            "method": crate::codex_history::READ_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "params": {
                "properties": {
                    "project_root": {"type": "string", "maxLength": 4096},
                    "session_id": {"type": "string", "maxLength": 128, "description": "Optional. Omit to select the preferred session for the exact project_root."},
                    "max_messages": {"type": "integer", "minimum": 1, "maximum": 200},
                    "max_chars": {"type": "integer", "minimum": 1, "maximum": 20000}
                },
                "required": ["project_root"],
                "empty": false
            }
        }),
        json!({
            "method": crate::codex_history::RESUME_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "mutation",
            "params": {
                "properties": {
                    "project_root": {"type": "string", "maxLength": 4096},
                    "session_id": {"type": "string", "maxLength": 128, "description": "Optional. Omit to select the preferred session for the exact project_root."},
                    "pane_id": {"type": "string", "maxLength": 256},
                    "name": {"type": "string", "maxLength": 64},
                    "timeout_ms": {"type": "integer", "minimum": 5000, "maximum": 55000}
                },
                "required": ["project_root", "pane_id", "name"],
                "empty": false
            }
        }),
        json!({
            "method": DOUBAO_IMAGE_GENERATE_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "mutation",
            "params": {
                "properties": {
                    "endpoint_ref": {"type": "string", "maxLength": 96},
                    "page_ref": {"type": "string", "maxLength": 67},
                    "prompt": {"type": "string", "maxLength": 4000},
                    "idempotency_key": {"type": "string", "maxLength": 256}
                },
                "required": ["endpoint_ref", "page_ref", "prompt", "idempotency_key"],
                "empty": false
            }
        }),
        json!({
            "method": DOUBAO_IMAGE_STATUS_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "params": {
                "properties": {
                    "endpoint_ref": {"type": "string", "maxLength": 96},
                    "op_id": {"type": "string", "maxLength": 96}
                },
                "required": ["endpoint_ref", "op_id"],
                "empty": false
            }
        }),
        json!({
            "method": WORKSTATION_PREFLIGHT_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "params": {
                "properties": {
                    "endpoint_limit": {"type": ["integer", "null"], "minimum": 0, "maximum": 32, "description": "Maximum number of registered browser endpoints to include (default 8; 0 omits endpoint lookup)."}
                },
                "required": [],
                "empty": false
            }
        }),
        json!({
            "method": ORCHESTRATION_LEASE_ACQUIRE_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "mutation",
            "description": "Acquire or idempotently re-acquire a durable mutation lease on a canonicalized project_root (and optional lane_key, default '*'). Write intent is exclusive; read intent permits multiple readers and excludes writers. Intent defaults to write. Device attribution is derived from the enrolled local runtime configuration, never from request parameters. Returns a monotonic lease_epoch fencing token and unpredictable lease_token capability; incompatible active owners cause a single_writer_lease_conflict.",
            "params": {
                "properties": {
                    "project_root": {"type": "string", "maxLength": 4096},
                    "lane_key": {"type": "string", "maxLength": 256, "default": "*"},
                    "intent": {"type": "string", "enum": ["read", "write"], "default": "write"},
                    "holder_id": {"type": "string", "maxLength": 256},
                    "lease_token": {"type": ["string", "null"], "maxLength": 256},
                    "ttl_seconds": {"type": "integer", "minimum": 10, "maximum": 3600, "default": 300},
                    "workspace_id": {"type": ["string", "null"], "maxLength": 256},
                    "pane_id": {"type": ["string", "null"], "maxLength": 256},
                    "branch": {"type": ["string", "null"], "maxLength": 256}
                },
                "required": ["project_root"],
                "empty": false
            }
        }),
        json!({
            "method": ORCHESTRATION_LEASE_RENEW_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "mutation",
            "description": "Extend an active mutation lease fenced on matching holder_id, lease_epoch, and lease_token.",
            "params": {
                "properties": {
                    "project_root": {"type": "string", "maxLength": 4096},
                    "lane_key": {"type": "string", "maxLength": 256, "default": "*"},
                    "holder_id": {"type": "string", "maxLength": 256},
                    "lease_epoch": {"type": "integer", "minimum": 1},
                    "lease_token": {"type": "string", "maxLength": 256},
                    "ttl_seconds": {"type": "integer", "minimum": 10, "maximum": 3600, "default": 300}
                },
                "required": ["project_root", "lease_epoch"],
                "empty": false
            }
        }),
        json!({
            "method": ORCHESTRATION_LEASE_RELEASE_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "mutation",
            "description": "Release an active mutation lease fenced on matching holder_id, lease_epoch, and lease_token.",
            "params": {
                "properties": {
                    "project_root": {"type": "string", "maxLength": 4096},
                    "lane_key": {"type": "string", "maxLength": 256, "default": "*"},
                    "holder_id": {"type": "string", "maxLength": 256},
                    "lease_epoch": {"type": "integer", "minimum": 1},
                    "lease_token": {"type": "string", "maxLength": 256}
                },
                "required": ["project_root", "lease_epoch"],
                "empty": false
            }
        }),
        json!({
            "method": ORCHESTRATION_LEASE_LIST_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "description": "List active non-expired mutation leases, including intent and sanitized active reader metadata; lease tokens and token digests are never returned.",
            "params": {
                "properties": {
                    "project_root": {"type": ["string", "null"], "maxLength": 4096},
                    "lane_key": {"type": ["string", "null"], "maxLength": 256}
                },
                "required": [],
                "empty": true
            }
        }),
        json!({
            "method": CORE_STATUS_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "description": "Explicit read-only status probe of the local herdr-core (Herdr app / hc) runtime. Never falls back to Herdr TUI; works from both TUI and herdr-core instances.",
            "params": {
                "properties": {},
                "required": [],
                "empty": true
            }
        }),
        json!({
            "method": CORE_TERMINALS_LIST_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "description": "Explicit read-only terminal list from the local herdr-core (Herdr app / hc) runtime (bounded to at most 100 entries). Reports runtime='herdr-core' and terminal_ownership='not_asserted'; never falls back to Herdr TUI.",
            "params": {
                "properties": {
                    "all": {"type": ["boolean", "null"]},
                    "labels": {
                        "type": ["object", "null"],
                        "additionalProperties": {"type": "string"}
                    },
                    "limit": {"type": ["integer", "null"], "minimum": 1, "maximum": 100}
                },
                "required": [],
                "empty": true
            }
        }),
        json!({
            "method": CORE_TERMINALS_GET_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "description": "Explicit read-only single terminal lookup from the local herdr-core (Herdr app / hc) runtime. Reports runtime='herdr-core' and terminal_ownership='not_asserted'; never falls back to Herdr TUI.",
            "params": {
                "properties": {
                    "terminal": {"type": "string", "minLength": 1, "maxLength": 128}
                },
                "required": ["terminal"],
                "empty": false
            }
        }),
        json!({
            "method": CORE_TERMINALS_READ_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "description": "Explicit read-only terminal screen/history read from the local herdr-core (Herdr app / hc) runtime with strict line (1..=2000, default 120) and byte (1..=262144, default 32768) bounds and honest truncation markers. Reports runtime='herdr-core' and terminal_ownership='not_asserted'; never falls back to Herdr TUI.",
            "params": {
                "properties": {
                    "terminal": {"type": "string", "minLength": 1, "maxLength": 128},
                    "lines": {"type": ["integer", "null"], "minimum": 1, "maximum": 2000},
                    "max_bytes": {"type": ["integer", "null"], "minimum": 1, "maximum": 262144}
                },
                "required": ["terminal"],
                "empty": false
            }
        }),
        json!({
            "method": CORE_TERMINALS_SEND_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "write",
            "description": "Explicit controlled message send to a herdr-core (Herdr app / hc) terminal (asynchronous, max 64 KiB, NUL-free, force hard-locked false, wait=true rejected). Supports optional if ('idle'|'working') and expected_core_target pre-handshake check, maps blocked to human_boundary_blocked, and integrates with herdr_call client_request_id durable write-intent idempotency. Reports runtime='herdr-core' and terminal_ownership='not_asserted'; never falls back to Herdr TUI.",
            "params": {
                "properties": {
                    "terminal": {"type": "string", "minLength": 1, "maxLength": 128},
                    "text": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 65536,
                        "description": "Message text to paste and submit (non-empty, NUL-free, max 64 KiB UTF-8 bytes)."
                    },
                    "force": {"type": ["boolean", "null"], "enum": [false, null]},
                    "if": {"type": ["string", "null"], "enum": ["idle", "working", null]},
                    "wait": {"type": ["boolean", "null"], "enum": [false, null]},
                    "expected_core_target": {"type": ["string", "null"], "maxLength": 256}
                },
                "required": ["terminal", "text"],
                "empty": false
            }
        }),
        json!({
            "method": TERMINAL_LIST_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "description": "Explicit read-only terminal inventory across user-registered local tmux and Rex Unix sockets (config.terminals.tmux / config.terminals.rex). Aggregates both backends under one shared deadline with bounded partial failures; endpoint entries carry backend_kind plus a unified read-only capability matrix. Uses -N -S for tmux so absent sockets never auto-start a server; Rex endpoints are contacted strictly read-only over their registered control socket. fallback_allowed=false.",
            "params": {
                "properties": {
                    "machine": {"type": ["string", "null"], "description": "Cross-machine routing is unsupported in this read-only slice and fails closed if provided."},
                    "backend_instance": {"type": ["string", "null"], "maxLength": 64, "description": "Optional registered endpoint alias from config.terminals.tmux or config.terminals.rex."},
                    "limit": {"type": ["integer", "null"], "minimum": 1, "maximum": 200}
                },
                "required": [],
                "empty": true
            }
        }),
        json!({
            "method": TERMINAL_GET_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "description": "Explicit read-only single-target metadata for one terminal on the built-in Core ('core'), built-in Herdr TUI ('tui'), a registered local tmux endpoint, or a registered local Rex endpoint. Resolves the same generation-bound identity as terminal.list (endpoint_identity/endpoint_generation/object_generation/terminal_ref) and never reads terminal bodies, history, or previews. Mixed or ambiguous target hints fail closed before any backend I/O; stale refs and mismatched expected_generation are refused. Remote callers are restricted to the same terminals.remote_read_allowlist endpoint/object scope as terminal.read. fallback_allowed=false.",
            "params": {
                "properties": {
                    "machine": {"type": ["string", "null"], "description": "Cross-machine routing is unsupported in this read-only slice and fails closed if provided."},
                    "backend_instance": {"type": ["string", "null"], "maxLength": 64, "description": "Optional endpoint alias: 'core', 'tui', a registered config.terminals.tmux alias, or a registered config.terminals.rex alias."},
                    "target": {"type": ["string", "null"], "maxLength": 256, "description": "Canonical 'core:<terminal>', 'tui:<workspace>:<pane>', 'tmux:%<pane_id>', 'rex:<session-id>/<block-id>', or an exact human selector. Unknown prefixes and cross-backend mismatches fail closed."},
                    "terminal_ref": {"type": ["string", "null"], "maxLength": 512, "description": "Stable generation-bound reference returned by herdr_mcp.terminal.list ('core_ref_v1:*', 'tui_ref_v1:*', 'tmux_ref_v1:*', or 'rex_ref_v1:*')."},
                    "expected_generation": {"type": ["string", "null"], "maxLength": 256}
                },
                "required": [],
                "empty": false
            }
        }),
        json!({
            "method": TERMINAL_READ_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "description": "Explicit read-only bounded snapshot of one terminal object on a registered local tmux or Rex endpoint. tmux reads capture-pane (visible or history) stripped to plain text; Rex reads the bounded block snapshot. Both report complete/truncated honesty markers, a generation-bound terminal_ref, and nesting state (never upgraded beyond unknown). Write/input verbs in this namespace are explicitly refused. fallback_allowed=false.",
            "params": {
                "properties": {
                    "machine": {"type": ["string", "null"]},
                    "backend_instance": {"type": ["string", "null"], "maxLength": 64},
                    "target": {"type": ["string", "null"], "maxLength": 256, "description": "Canonical 'tmux:%<pane_id>', exact human selector 'tmux:<session>:<window>.<pane>', canonical 'rex:<session-id>/<block-id>' or exact selector 'rex:<alias>/<session-label>/<block-label>'. Unknown prefixes and cross-backend mismatches fail closed."},
                    "terminal_ref": {"type": ["string", "null"], "maxLength": 512, "description": "Stable generation-bound reference returned by herdr_mcp.terminal.list ('tmux_ref_v1:*' or 'rex_ref_v1:*')."},
                    "expected_generation": {"type": ["string", "null"], "maxLength": 256},
                    "source": {"type": ["string", "null"], "enum": ["visible", "history", null]},
                    "lines": {"type": ["integer", "null"], "minimum": 1, "maximum": 2000},
                    "max_bytes": {"type": ["integer", "null"], "minimum": 1, "maximum": 262144}
                },
                "required": [],
                "empty": false
            }
        }),
        json!({
            "method": TERMINAL_VIEW_FORMAT_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "description": "Explicit read-only styled view snapshot (HTML or VT) of one Rex terminal block. Reuses rex_ref_v1 and object_generation, marks plain_text=false, and never modifies default plain-text terminal.read. Non-Rex targets fail closed with capability_unavailable and candidates=[rex] before any backend I/O; stale expected_generation fails closed without touching Rex. fallback_allowed=false.",
            "params": {
                "properties": {
                    "machine": {"type": ["string", "null"]},
                    "backend_instance": {"type": ["string", "null"], "maxLength": 64},
                    "target": {"type": ["string", "null"], "maxLength": 256, "description": "Canonical 'rex:session:<uuid>/block:<uuid>' or exact selector 'rex:<alias>/<session-label>/<block-label>'."},
                    "terminal_ref": {"type": ["string", "null"], "maxLength": 512, "description": "Stable generation-bound reference returned by herdr_mcp.terminal.list ('rex_ref_v1|...')."},
                    "expected_generation": {"type": ["string", "null"], "maxLength": 256},
                    "format": {"type": "string", "enum": ["html", "vt"]},
                    "max_bytes": {"type": ["integer", "null"], "minimum": 1, "maximum": 262144},
                    "trim": {"type": ["boolean", "null"]},
                    "unwrap": {"type": ["boolean", "null"]}
                },
                "required": ["format"],
                "empty": false
            }
        }),
        json!({
            "method": TERMINAL_VIEW_BLOB_READ_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "description": "Explicit read-only paginated blob reader for a truncated Rex terminal.view.format response, bound to the same rex_ref_v1 and object_generation. Fails explicitly with unsupported when the Rex server lacks blob_read. Non-Rex targets fail closed with capability_unavailable before any backend I/O. fallback_allowed=false.",
            "params": {
                "properties": {
                    "machine": {"type": ["string", "null"]},
                    "backend_instance": {"type": ["string", "null"], "maxLength": 64},
                    "target": {"type": ["string", "null"], "maxLength": 256, "description": "Canonical 'rex:session:<uuid>/block:<uuid>' or exact selector 'rex:<alias>/<session-label>/<block-label>'."},
                    "terminal_ref": {"type": ["string", "null"], "maxLength": 512, "description": "Stable generation-bound reference returned by herdr_mcp.terminal.list ('rex_ref_v1|...')."},
                    "expected_generation": {"type": ["string", "null"], "maxLength": 256},
                    "blob_id": {"type": "integer", "minimum": 0},
                    "offset": {"type": ["integer", "null"], "minimum": 0},
                    "max_bytes": {"type": ["integer", "null"], "minimum": 1, "maximum": 262144}
                },
                "required": ["blob_id"],
                "empty": false
            }
        }),
        json!({
            "method": TERMINAL_SEARCH_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "description": "Explicit read-only literal substring search over bounded plain-text snapshots of terminal backends. Bare search covers only user-registered tmux/Rex endpoints; built-in Core ('core') and Herdr TUI ('tui') require an explicit backend_instance, target, or terminal_ref. fallback_allowed=false.",
            "params": {
                "properties": {
                    "machine": {"type": ["string", "null"]},
                    "backend_instance": {"type": ["string", "null"], "maxLength": 64},
                    "target": {"type": ["string", "null"], "maxLength": 256, "description": "Optional single-target scope: canonical core/tui/tmux/rex target or exact human selector; session-wide rex canonical targets are accepted."},
                    "terminal_ref": {"type": ["string", "null"], "maxLength": 512},
                    "expected_generation": {"type": ["string", "null"], "maxLength": 256},
                    "query": {"type": "string", "minLength": 1, "maxLength": 512},
                    "case_sensitive": {"type": ["boolean", "null"]},
                    "source": {"type": ["string", "null"], "enum": ["visible", "history", null]},
                    "lines": {"type": ["integer", "null"], "minimum": 1, "maximum": 2000},
                    "max_bytes": {"type": ["integer", "null"], "minimum": 1, "maximum": 262144},
                    "max_matches": {"type": ["integer", "null"], "minimum": 1, "maximum": 200},
                    "max_panes": {"type": ["integer", "null"], "minimum": 1, "maximum": 50}
                },
                "required": ["query"],
                "empty": false
            }
        }),
        json!({
            "method": TERMINAL_WAIT_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "description": "Synchronously re-read one explicit terminal object until bounded output text is observed, state='exited' is known, or timeout_ms checkpoints. Open for core, tui, tmux, rex, and built-in PTY. Truncated/incomplete snapshots never count as a content match. No background polling task is created. fallback_allowed=false.",
            "params": {
                "properties": {
                    "machine": {"type": ["string", "null"]},
                    "backend_instance": {"type": ["string", "null"], "maxLength": 64},
                    "target": {"type": ["string", "null"], "maxLength": 256},
                    "terminal_ref": {"type": ["string", "null"], "maxLength": 512},
                    "expected_generation": {"type": ["string", "null"], "maxLength": 256},
                    "text": {"type": ["string", "null"], "minLength": 1, "maxLength": 512},
                    "state": {"type": ["string", "null"], "enum": ["exited", null]},
                    "timeout_ms": {"type": ["integer", "null"], "minimum": 0, "maximum": 15000},
                    "source": {"type": ["string", "null"], "enum": ["visible", "history", null]},
                    "lines": {"type": ["integer", "null"], "minimum": 1, "maximum": 2000},
                    "max_bytes": {"type": ["integer", "null"], "minimum": 1, "maximum": 262144}
                },
                "required": [],
                "empty": false
            }
        }),
        json!({
            "method": TERMINAL_EVENTS_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "read_only",
            "description": "Read bounded generation-bound observation events for one explicit terminal object. Events cover baseline/state/output/label changes, removal, and explicit observation gaps; they never carry PTY body text. Cursors use the shared toc1 schema and fail closed when bound to another object. Open for core, tui, tmux, rex, and built-in PTY. fallback_allowed=false.",
            "params": {
                "properties": {
                    "machine": {"type": ["string", "null"]},
                    "backend_instance": {"type": ["string", "null"], "maxLength": 64},
                    "target": {"type": ["string", "null"], "maxLength": 256},
                    "terminal_ref": {"type": ["string", "null"], "maxLength": 512},
                    "expected_generation": {"type": ["string", "null"], "maxLength": 256},
                    "cursor": {"type": ["string", "null"], "maxLength": 2048},
                    "limit": {"type": ["integer", "null"], "minimum": 1, "maximum": 100}
                },
                "required": [],
                "empty": false
            }
        }),
        json!({
            "method": TERMINAL_LABEL_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "write",
            "description": "Set or clear runtime-managed metadata label on a receipt-owned terminal object. Open for core, tmux, rex, and built-in PTY; tui reports unsupported. Labels are metadata only and never authorize ownership, writes, or lifecycle operations. Requires top-level client_request_id; result is delivered only after the managed metadata record is durable.",
            "params": {
                "properties": {
                    "machine": {"type": ["string", "null"]},
                    "backend_instance": {"type": ["string", "null"], "maxLength": 64},
                    "target": {"type": ["string", "null"], "maxLength": 256},
                    "terminal_ref": {"type": ["string", "null"], "maxLength": 512},
                    "expected_generation": {"type": ["string", "null"], "maxLength": 256},
                    "label": {"type": ["string", "null"], "minLength": 1, "maxLength": 128}
                },
                "required": ["label"],
                "empty": false
            }
        }),
        json!({
            "method": TERMINAL_RUN_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "write",
            "description": "Start a runtime-owned terminal on the built-in local Herdr Core backend ('core'), Herdr TUI ('tui'), a registered local Rex endpoint (config.terminals.rex alias via com.superlogical.terminal.shell verified against block_creator.list), a registered local tmux endpoint (config.terminals.tmux alias via 'tmux -N -S <socket>' without starting a server), or built-in PTY ('pty') with explicit bounded argv and canonical cwd, persisting a durable creation receipt. When backend_instance is omitted, declarative routing selects a unique eligible external backend (auto_unique), uses config.terminals.default_run_backend when multiple external backends are eligible (policy_default), or falls back to local PTY when no external backend is eligible (fallback); ambiguous or unavailable cases fail closed with candidates[]. Labels never authorize ownership. wait=true and keep=true are refused. Loopback-only, respects HERDR_MCP_READONLY, fallback_allowed=false.",
            "params": {
                "properties": {
                    "machine": {"type": ["string", "null"]},
                    "backend_instance": {"type": ["string", "null"], "minLength": 1, "maxLength": 64, "description": "Optional explicit endpoint selector: 'core', 'tui', 'pty', a registered config.terminals.rex alias, or a registered config.terminals.tmux alias. When omitted, declarative selection chooses a unique eligible external backend, applies config.terminals.default_run_backend, or falls back to 'pty' on local loopback when no external backend is eligible."},
                    "argv": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 64,
                        "items": {"type": "string", "maxLength": 4096},
                        "description": "Executable and arguments (no raw shell line string; on Rex runs directly with shell='none'; on tmux runs via direct execvp argv without shell fallback)."
                    },
                    "cwd": {"type": "string", "minLength": 1, "maxLength": 4096, "description": "Existing non-credential directory path."},
                    "name": {"type": ["string", "null"], "maxLength": 128},
                    "label": {"type": ["string", "null"], "maxLength": 128, "description": "Optional Rex block/window label (Rex only)."},
                    "session_id": {"type": ["string", "null"], "maxLength": 128, "description": "Optional existing canonical session ('session:<uuid>' on Rex, '$<digits>' on tmux) to open a detached window in; omitted creates an isolated detached session."},
                    "session_label": {"type": ["string", "null"], "maxLength": 128, "description": "Optional label for a newly created Rex session when session_id is omitted (Rex only)."},
                    "labels": {"type": ["object", "null"], "additionalProperties": {"type": "string", "maxLength": 128}, "description": "Optional Core terminal labels (Core only; never grants ownership)."},
                    "expected_generation": {"type": ["string", "null"], "maxLength": 256},
                    "managed_shell": {"type": ["boolean", "null"], "description": "Optional: spawn a verified managed POSIX shell bound to a state file so subsequent terminal.exec calls share the same shell (omit argv when true)."},
                    "agent_kind": {"type": ["string", "null"], "maxLength": 64, "description": "Optional: bind a supported agent allowlist kind (e.g., codex, claude) to this creation receipt for subsequent terminal.dispatch_agent calls (mutually exclusive with managed_shell=true)."},
                    "wait": {"type": ["boolean", "null"], "enum": [false, null]},
                    "keep": {"type": ["boolean", "null"], "enum": [false, null]}
                },
                "required": ["cwd"],
                "empty": false
            }
        }),
        json!({
            "method": TERMINAL_SEND_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "write",
            "description": "Send text to a runtime-created terminal verified by durable creation receipt. On Core: conditional send requiring 'if' ('idle'|'working'), rejecting non-OSC-7501 terminals and stale core_ref_v1 generations. On Rex: UNCONDITIONAL text write or paste (Rex has no 'if' equivalent; passing 'if' is refused), requiring an explicit 'backend_instance' selector and canonical target or rex_ref_v1; endpoint generation and block placement are verified on the same attach connection before sending. On tmux: literal text send ('send-keys -l') with no implicit Enter (rejects control chars/newlines and 'if'), verifying durable creation receipt, live endpoint generation, and pane identity atomically via 'if-shell -F' before sending; user panes without a receipt are refused (creation_receipt_missing). Locks force=false and wait=false, respects HERDR_MCP_READONLY, fallback_allowed=false.",
            "params": {
                "properties": {
                    "machine": {"type": ["string", "null"]},
                    "backend_instance": {"type": ["string", "null"], "maxLength": 64, "description": "Required explicit registered alias for Rex unconditional sends; optional for Core/tmux when target/terminal_ref uniquely identifies the endpoint."},
                    "target": {"type": ["string", "null"], "maxLength": 256, "description": "Canonical 'core:<address>', 'rex:session:<uuid>/block:<uuid>', or 'tmux:%<digits>' (human selectors are refused for writes)."},
                    "terminal_ref": {"type": ["string", "null"], "maxLength": 512, "description": "Fresh generation-bound 'core_ref_v1|...', 'rex_ref_v1|...', or 'tmux_ref_v1|...' reference; stale endpoint_generation is refused for write."},
                    "expected_generation": {"type": ["string", "null"], "maxLength": 256},
                    "text": {"type": "string", "minLength": 1, "maxLength": 65536},
                    "mode": {"type": ["string", "null"], "enum": ["write", "paste", null], "description": "Rex send mode: 'write' (default, block.method write) or 'paste' (block.event paste)."},
                    "if": {"type": ["string", "null"], "enum": ["idle", "working", null], "description": "Required on Core ('idle' or 'working'); unsupported and refused on Rex and tmux."},
                    "force": {"type": ["boolean", "null"], "enum": [false, null]},
                    "wait": {"type": ["boolean", "null"], "enum": [false, null]}
                },
                "required": ["text"],
                "empty": false
            }
        }),
        json!({
            "method": TERMINAL_KEYS_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "write",
            "description": "Send approved named keys to a runtime-created Herdr Core terminal, tmux pane, or registered Rex block (via block.event key events with explicit backend_instance and top-level client_request_id; full ACK settles as delivery_state='accepted' with ok=false and code='delivery_accepted') verified by durable creation receipt. Rejects stale endpoint generations and user objects without a receipt (creation_receipt_missing), requires explicit allow_submit=true for submit keys (enter/return/ctrl+m/ctrl+j) and allow_interrupt=true for interrupt keys (ctrl+c/ctrl+d/ctrl+z/ctrl+\\), respects HERDR_MCP_READONLY. Other backends fail closed with write_refused. fallback_allowed=false.",
            "params": {
                "properties": {
                    "machine": {"type": ["string", "null"]},
                    "backend_instance": {"type": ["string", "null"], "maxLength": 64},
                    "target": {"type": ["string", "null"], "maxLength": 256},
                    "terminal_ref": {"type": ["string", "null"], "maxLength": 512},
                    "expected_generation": {"type": ["string", "null"], "maxLength": 256},
                    "keys": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 64,
                        "items": {"type": "string", "minLength": 1, "maxLength": 32}
                    },
                    "allow_submit": {"type": ["boolean", "null"]},
                    "allow_interrupt": {"type": ["boolean", "null"]}
                },
                "required": ["keys"],
                "empty": false
            }
        }),
        json!({
            "method": TERMINAL_KILL_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "write",
            "description": "Kill (clean up) a runtime-created Herdr Core terminal, Rex block, or tmux pane verified by durable creation receipt. Core confirms explicit state=finished for the exact address/created_ms without synthesizing success. Rex sends explicit non-undoable block.close and settles its correlated close ACK as accepted; independent observation never proves child-process exit. tmux verifies endpoint generation and pane identity atomically via 'if-shell -F' before 'kill-pane'. Refuses user objects (creation_receipt_missing), bare calls, other backends (write_refused), and repeated same-key/new-key destructive execution. Loopback-only, respects HERDR_MCP_READONLY, fallback_allowed=false.",
            "params": {
                "properties": {
                    "machine": {"type": ["string", "null"]},
                    "backend_instance": {"type": ["string", "null"], "maxLength": 64},
                    "target": {"type": ["string", "null"], "maxLength": 256, "description": "Canonical 'core:<address>', 'rex:session:<uuid>/block:<uuid>', or 'tmux:%<digits>' (human selectors are refused)."},
                    "terminal_ref": {"type": ["string", "null"], "maxLength": 512, "description": "Fresh generation-bound 'core_ref_v1|...', 'rex_ref_v1|...', or 'tmux_ref_v1|...' reference."},
                    "expected_generation": {"type": ["string", "null"], "maxLength": 256}
                },
                "required": [],
                "empty": false
            }
        }),
        json!({
            "method": TERMINAL_RM_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "write",
            "description": "Remove a runtime-created Herdr Core terminal record or built-in PTY runtime entry only after the exact object is already finished. Requires a stable top-level client_request_id. A native terminal.rm ACK alone settles no higher than accepted; only a bounded terminal.get not_found reread proves deletion and settles delivered. Never implicitly kills live/unknown-state objects; repeated same-key/new-key destructive execution is refused. Loopback-only, fallback_allowed=false.",
            "params": {
                "properties": {
                    "machine": {"type": ["string", "null"]},
                    "backend_instance": {"type": ["string", "null"], "maxLength": 64},
                    "target": {"type": ["string", "null"], "maxLength": 256, "description": "Canonical 'core:<address>' (human selectors are refused)."},
                    "terminal_ref": {"type": ["string", "null"], "maxLength": 512, "description": "Fresh generation-bound 'core_ref_v1|...' reference."},
                    "expected_generation": {"type": ["string", "null"], "maxLength": 256}
                },
                "required": [],
                "empty": false
            }
        }),
        json!({
            "method": TERMINAL_PUT_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "write",
            "description": "Deliver bounded file bytes (up to 64 KiB via content_base64 or authorized source_path) into a private per-receipt inbox directory bound to a runtime-created terminal receipt across Core, TUI, tmux, Rex, or built-in PTY. Requires a stable top-level herdr_call client_request_id (sibling of method/params) when targeting a terminal. Refuses symlink/path substitution (O_NOFOLLOW) and foreign targets without a creation receipt (creation_receipt_missing). Loopback-only, respects HERDR_MCP_READONLY, fallback_allowed=false.",
            "params": {
                "properties": {
                    "machine": {"type": ["string", "null"]},
                    "backend_instance": {"type": ["string", "null"], "maxLength": 64},
                    "target": {"type": ["string", "null"], "maxLength": 256},
                    "terminal_ref": {"type": ["string", "null"], "maxLength": 512},
                    "expected_generation": {"type": ["string", "null"], "maxLength": 256},
                    "source_path": {"type": ["string", "null"], "maxLength": 4096},
                    "content_base64": {"type": ["string", "null"], "maxLength": 131072},
                    "name": {"type": ["string", "null"], "maxLength": 255}
                },
                "required": [],
                "empty": false
            }
        }),
        json!({
            "method": TERMINAL_EXEC_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "write",
            "description": "Execute a bounded non-shell argv array inside the same verified managed_shell=true shell bound to a runtime-created terminal receipt across Core, TUI, tmux, Rex, or built-in PTY. Requires a stable top-level herdr_call client_request_id (sibling of method/params) when targeting a terminal. Busy or unknown shell state refuses before sending any input; the result always settles accepted — the .started proof is written by the same-UID shell the caller controls and is forgeable, so delivery can never be proven. Loopback-only, respects HERDR_MCP_READONLY, fallback_allowed=false.",
            "params": {
                "properties": {
                    "machine": {"type": ["string", "null"]},
                    "backend_instance": {"type": ["string", "null"], "maxLength": 64},
                    "target": {"type": ["string", "null"], "maxLength": 256},
                    "terminal_ref": {"type": ["string", "null"], "maxLength": 512},
                    "expected_generation": {"type": ["string", "null"], "maxLength": 256},
                    "argv": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 64,
                        "items": {"type": "string", "maxLength": 4096}
                    },
                    "cwd": {"type": ["string", "null"], "maxLength": 4096},
                    "confirm_timeout_ms": {"type": ["integer", "null"], "minimum": 1, "maximum": 15000}
                },
                "required": ["argv"],
                "empty": false
            }
        }),
        json!({
            "method": TERMINAL_DISPATCH_AGENT_METHOD,
            "source": "herdr_mcp_local",
            "schema_version": 1,
            "access": "write",
            "description": "Dispatch a bounded task prompt exclusively to a self-created supported-allowlist agent terminal bound to a durable creation receipt. Requires a stable top-level herdr_call client_request_id (sibling of method/params) when targeting a terminal. Open only on TUI, where the backend provides authoritative live verifiable agent identity; on Core, PTY, tmux, and Rex the verb is unsupported (agent_identity_unverifiable) because no authoritative live agent identity is available and a caller-supplied agent_kind label is not evidence of a real supported agent. Refuses human-approval/blocked states (human_boundary_blocked), missing live agent identity (agent_state_unknown), and foreign/unregistered agents. Delivery grade (delivered with prompt receipt; accepted on ACK-only) is kept strictly separate from task_terminal_state (null). Loopback-only, respects HERDR_MCP_READONLY, fallback_allowed=false.",
            "params": {
                "properties": {
                    "machine": {"type": ["string", "null"]},
                    "backend_instance": {"type": ["string", "null"], "maxLength": 64},
                    "target": {"type": ["string", "null"], "maxLength": 256},
                    "terminal_ref": {"type": ["string", "null"], "maxLength": 512},
                    "expected_generation": {"type": ["string", "null"], "maxLength": 256},
                    "prompt": {"type": "string", "minLength": 1, "maxLength": 65536},
                    "agent_kind": {"type": ["string", "null"], "maxLength": 64},
                    "parent_session_ref": {"type": ["string", "null"], "maxLength": 256}
                },
                "required": ["prompt"],
                "empty": false
            }
        }),
    ];
    // PTY-only schema surface: `herdr_mcp.terminal.get` and the PTY-specific
    // descriptions exist only where the built-in PTY provider is supported.
    // `delivery_state_max` is projected once below for every method, so the PTY
    // provider's write limits come from the same `TERMINAL_VERB_DESCRIPTORS`
    // table as the other providers instead of a second PTY-only list.
    if crate::pty_terminal::SUPPORTED {
        for schema in &mut schemas {
            let description = match schema["method"].as_str().unwrap_or_default() {
                TERMINAL_LIST_METHOD => {
                    "List terminal metadata; local calls also include built-in macOS/Linux/Windows PTYs. Use backend_instance=pty to select only PTY."
                }
                TERMINAL_GET_METHOD => {
                    "For built-in PTY, read metadata for an explicit local PTY target or terminal_ref without reading output."
                }
                TERMINAL_READ_METHOD => {
                    "Read a bounded terminal snapshot. Built-in PTY returns normalized output history, with no screen emulation or stdout/stderr separation."
                }
                TERMINAL_SEARCH_METHOD => {
                    "Search bounded snapshots. Built-in PTY requires a target or terminal_ref; bare search does not read PTY output."
                }
                TERMINAL_RUN_METHOD => {
                    "For built-in PTY, pass backend_instance=pty, argv and authorized cwd. Requires a top-level client_request_id. No keep or recovery across restarts."
                }
                TERMINAL_SEND_METHOD => {
                    "For built-in PTY, send literal text without control characters or implicit Enter. Requires a fresh terminal_ref and top-level client_request_id."
                }
                TERMINAL_KEYS_METHOD => {
                    "For built-in PTY, send printable ASCII or named keys; Enter and Ctrl+C need separate authorization. Requires a fresh terminal_ref and top-level client_request_id."
                }
                TERMINAL_KILL_METHOD => {
                    "For built-in PTY, terminate the owned process group and verify the child exit. Requires a fresh terminal_ref and top-level client_request_id."
                }
                TERMINAL_WAIT_METHOD => {
                    "For built-in PTY, synchronously re-read bounded history until text/state is known or timeout (the verb is also open for core, tui, tmux, and rex). Requires an explicit target or terminal_ref; no background polling task."
                }
                TERMINAL_EVENTS_METHOD => {
                    "For built-in PTY, return generation-bound metadata/output/label observation events without terminal body text (the verb is also open for core, tui, tmux, and rex)."
                }
                TERMINAL_LABEL_METHOD => {
                    "For built-in PTY, persist a runtime-managed metadata label on a receipt-owned object (the verb is also open for core, tmux, and rex; tui is unsupported). Labels never authorize."
                }
                TERMINAL_RM_METHOD => {
                    "For built-in PTY, remove only an exited drained receipt-owned runtime entry and bounded in-memory history; never implicitly kills."
                }
                TERMINAL_PUT_METHOD => {
                    "For built-in PTY, deliver bounded file bytes atomically into a private receipt-owned inbox path (creation_receipt_missing on foreign targets). Requires a fresh terminal_ref and top-level client_request_id."
                }
                TERMINAL_EXEC_METHOD => {
                    "For built-in PTY, execute bounded argv inside the same verified managed_shell=true PTY shell. Requires a fresh terminal_ref and top-level client_request_id."
                }
                TERMINAL_DISPATCH_AGENT_METHOD => {
                    "For built-in PTY, dispatch_agent is unsupported (agent_identity_unverifiable): the PTY child is arbitrary caller-controlled code and no OS fact proves it is the declared supported agent."
                }
                _ => continue,
            };
            if schema["access"] == "write"
                && let Some(max) = crate::terminal_router::method_delivery_state_max_json(
                    schema["method"].as_str().unwrap_or_default(),
                )
                .and_then(|max| max.get("pty").cloned())
            {
                schema["pty_delivery_state_max"] = max;
            }
            schema["pty_description"] = json!(description);
        }
    }
    // One `delivery_state_max` projection for every method, derived from
    // `terminal_router::TERMINAL_VERB_DESCRIPTORS`.
    for schema in &mut schemas {
        if let Some(method) = schema
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_owned)
            && let Some(delivery_max) =
                crate::terminal_router::method_delivery_state_max_json(&method)
            && let Some(object) = schema.as_object_mut()
        {
            object.insert("delivery_state_max".to_owned(), delivery_max);
        }
    }
    let query = query.trim().to_ascii_lowercase();
    if query.is_empty() {
        return schemas;
    }
    schemas
        .into_iter()
        .filter(|schema| {
            schema
                .get("method")
                .and_then(Value::as_str)
                .is_some_and(|method| method.to_ascii_lowercase().contains(&query))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn method_schema(method: &str) -> Value {
        local_method_schemas("")
            .into_iter()
            .find(|schema| schema["method"] == json!(method))
            .unwrap_or_else(|| panic!("missing schema for {method}"))
    }

    /// S4 review P2: the public schema is what `herdr_methods` advertises and
    /// what mutation validation enforces, so the new dispatch/inbox parameters
    /// must appear there or the public surface rejects them.
    #[test]
    fn s4_dispatch_and_inbox_parameters_are_advertised() {
        let dispatch = method_schema(AGENT_TASK_DISPATCH_METHOD);
        let properties = &dispatch["params"]["properties"];
        assert_eq!(
            properties["repair_of"]["type"],
            json!("string"),
            "{dispatch}"
        );
        assert_eq!(
            properties["repair_of"]["maxLength"],
            json!(128),
            "{dispatch}"
        );

        let inbox = method_schema(AGENT_TASK_INBOX_METHOD);
        let properties = &inbox["params"]["properties"];
        for filter in ["receipt_id", "status", "since_ms"] {
            assert!(
                properties.get(filter).is_some(),
                "inbox schema is missing {filter}: {inbox}"
            );
        }
        let view = properties["view"]["enum"].as_array().unwrap();
        for expected in ["full", "compact", "archive", "stats"] {
            assert!(
                view.iter().any(|value| value == expected),
                "inbox view enum is missing {expected}: {inbox}"
            );
        }
    }

    #[test]
    fn explicit_core_readonly_methods_are_advertised_with_read_only_access() {
        for method in [
            CORE_STATUS_METHOD,
            CORE_TERMINALS_LIST_METHOD,
            CORE_TERMINALS_GET_METHOD,
            CORE_TERMINALS_READ_METHOD,
        ] {
            let schema = method_schema(method);
            assert_eq!(schema["access"], json!("read_only"), "{schema}");
            assert_eq!(schema["source"], json!("herdr_mcp_local"), "{schema}");
        }
        let send_schema = method_schema(CORE_TERMINALS_SEND_METHOD);
        assert_eq!(send_schema["access"], json!("write"), "{send_schema}");
        assert_eq!(
            send_schema["source"],
            json!("herdr_mcp_local"),
            "{send_schema}"
        );
    }

    #[test]
    fn explicit_terminal_readonly_methods_are_advertised_with_read_only_access() {
        for method in [
            TERMINAL_LIST_METHOD,
            TERMINAL_GET_METHOD,
            TERMINAL_READ_METHOD,
            TERMINAL_VIEW_FORMAT_METHOD,
            TERMINAL_VIEW_BLOB_READ_METHOD,
            TERMINAL_SEARCH_METHOD,
        ] {
            let schema = method_schema(method);
            assert_eq!(schema["access"], json!("read_only"), "{schema}");
            assert_eq!(schema["source"], json!("herdr_mcp_local"), "{schema}");
        }
    }

    #[test]
    fn agent_task_report_schema_advertises_turn_id_and_recovery_contract() {
        let report = method_schema(AGENT_TASK_REPORT_METHOD);
        let properties = &report["params"]["properties"];
        assert_eq!(properties["turn_id"]["type"], json!("string"), "{report}");
        assert_eq!(properties["turn_id"]["minLength"], json!(1), "{report}");
        assert_eq!(properties["turn_id"]["maxLength"], json!(128), "{report}");
        let required = report["params"]["required"].as_array().unwrap();
        assert!(!required.iter().any(|item| item == "turn_id"), "{report}");
        let desc = report["description"].as_str().unwrap();
        assert!(desc.contains("activity_start_timeout"), "{report}");
        assert!(desc.contains("worker_done_turn_required"), "{report}");
    }

    #[test]
    fn s6b_mcp_readonly_view_methods_and_machine_schemas_sync() {
        assert!(
            crate::mcp::is_read_only_client_request_method(TERMINAL_VIEW_FORMAT_METHOD),
            "terminal.view.format must be classified as read-only"
        );
        assert!(
            crate::mcp::is_read_only_client_request_method(TERMINAL_VIEW_BLOB_READ_METHOD),
            "terminal.view.blob_read must be classified as read-only"
        );
        assert!(crate::mcp::is_read_only_client_request_method(
            MACHINE_LIST_METHOD
        ));
        assert!(crate::mcp::is_read_only_client_request_method(
            MACHINE_FILE_READ_METHOD
        ));
        assert!(!crate::mcp::is_read_only_client_request_method(
            MACHINE_EXEC_METHOD
        ));
        assert!(!crate::mcp::is_read_only_client_request_method(
            MACHINE_FILE_WRITE_METHOD
        ));
        assert!(!crate::mcp::is_read_only_client_request_method(
            MACHINE_FILE_EDIT_METHOD
        ));

        let exec_schema = method_schema(MACHINE_EXEC_METHOD);
        let exec_props = &exec_schema["params"]["properties"];
        for field in ["hc_machine", "argv", "cwd"] {
            assert!(
                exec_props.get(field).is_some(),
                "machine.exec schema missing {field}: {exec_schema}"
            );
        }
        assert!(exec_props.get("machine").is_none(), "{exec_schema}");
        let exec_desc = exec_schema["description"].as_str().unwrap_or_default();
        assert!(
            !exec_desc.contains("S4 hc_machine remote execution are refused"),
            "stale S4 refusal wording in machine.exec schema: {exec_desc}"
        );

        for method in [
            MACHINE_FILE_READ_METHOD,
            MACHINE_FILE_WRITE_METHOD,
            MACHINE_FILE_EDIT_METHOD,
        ] {
            let schema = method_schema(method);
            let props = &schema["params"]["properties"];
            for field in ["hc_machine", "cwd"] {
                assert!(
                    props.get(field).is_some(),
                    "{method} schema missing {field}: {schema}"
                );
            }
            assert!(props.get("machine").is_none(), "{schema}");
        }
    }
}
