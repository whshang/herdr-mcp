use crate::cli::{
    AgentCommand, BrowserPageCommand, BrowserPageUnknownCommand, ContinuityCommand, MemoryCommand,
    WebChatCommand,
};
use crate::link::local_mcp::{
    LinkRuntimeTransport, LocalMcpConfig, LocalMcpTransport, RuntimeToolResult,
};
use crate::link::request_core::RuntimeRequest;
use crate::paths::RuntimePaths;
use crate::progressive_skills::{
    BROWSER_DISPATCH_STATUS_METHOD, BROWSER_DISPATCH_STOP_METHOD, BROWSER_DISPATCH_SUBMIT_METHOD,
    BROWSER_ENDPOINT_LIST_METHOD, BROWSER_HANDOFF_PREPARE_METHOD, BROWSER_PAGE_ACTION_METHOD,
    BROWSER_PAGE_LIFECYCLE_METHOD, BROWSER_RESOURCE_INSPECT_METHOD, BROWSER_RESOURCE_LIST_METHOD,
    BROWSER_SESSION_ARCHIVE_METHOD, BROWSER_SESSION_ARCHIVE_STATUS_METHOD,
    BROWSER_SESSION_CREATE_METHOD, BROWSER_SESSION_OPEN_METHOD, BROWSER_SOURCE_RESOLVE_METHOD,
    WORK_MEMORY_RESUME_METHOD, WORK_MEMORY_SEARCH_METHOD,
};
use crate::prompt::{
    AGENT_TASK_ACK_METHOD, AGENT_TASK_DISPATCH_METHOD, AGENT_TASK_INBOX_METHOD,
    AGENT_TASK_REPORT_METHOD, AGENT_TASK_STATUS_METHOD,
};
use crate::state_store::BrowserDeliveryState;
use serde_json::{Map, Value, json};
use std::fs;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

pub(crate) fn run_continuity(command: ContinuityCommand) -> Result<ExitCode, String> {
    match command {
        ContinuityCommand::Search {
            query,
            project_id,
            project_path,
            workspace_id,
            limit,
        } => {
            let mut params = Map::new();
            params.insert("query".to_owned(), json!(query));
            insert_optional(&mut params, "project_id", project_id);
            if let Some(project_path) = project_path {
                params.insert(
                    "repo_id".to_owned(),
                    json!(repo_id_for_project_path(Path::new(&project_path))?),
                );
            }
            insert_optional(&mut params, "workspace_id", workspace_id);
            params.insert("limit".to_owned(), json!(limit));
            print_private_result(call_private(
                "continuity.search",
                Value::Object(params),
                None,
            )?)
        }
        ContinuityCommand::Resume { continuity_id } => print_private_result(call_private(
            "continuity.resume",
            json!({"continuity_id": continuity_id}),
            None,
        )?),
    }
}

pub(crate) fn run_memory(command: MemoryCommand) -> Result<ExitCode, String> {
    let (method, params) = match command {
        MemoryCommand::Resume {
            project_ref,
            repo_id,
            work_chain_id,
            max_turns,
        } => (
            WORK_MEMORY_RESUME_METHOD,
            json!({
                "project_ref": project_ref,
                "repo_id": repo_id,
                "work_chain_id": work_chain_id,
                "max_turns": max_turns,
            }),
        ),
        MemoryCommand::Search {
            project_ref,
            repo_id,
            work_chain_id,
            query,
            limit,
        } => (
            WORK_MEMORY_SEARCH_METHOD,
            json!({
                "project_ref": project_ref,
                "repo_id": repo_id,
                "work_chain_id": work_chain_id,
                "query": query,
                "limit": limit,
            }),
        ),
    };
    print_private_result(call_private(method, params, None)?)
}

pub(crate) fn run_agent(command: AgentCommand) -> Result<ExitCode, String> {
    match command {
        AgentCommand::Gate(command) => crate::agent_gate_cli::run(command),
        AgentCommand::Dispatch {
            target,
            text,
            spawn,
            parent_target,
            idempotency_key,
            inject_task_identity,
            stall_after_ms,
            max_runtime_ms,
            on_budget,
            max_concurrent,
            workspace_id,
            machine,
            parent_session_ref,
            wait,
            timeout_ms,
        } => {
            let mut params = Map::new();
            insert_optional(&mut params, "target", target);
            params.insert("text".to_owned(), json!(text));
            insert_optional(&mut params, "parent_target", parent_target);
            params.insert("idempotency_key".to_owned(), json!(idempotency_key));
            if let Some(spawn) = spawn {
                // The runtime schema owns the field names; the CLI only passes
                // the `spawn` object through unchanged.
                let mut spawn_params = Map::new();
                spawn_params.insert("kind".to_owned(), json!(spawn.kind));
                insert_optional(&mut spawn_params, "workspace_id", spawn.workspace);
                insert_optional(&mut spawn_params, "cwd", spawn.cwd);
                insert_optional(&mut spawn_params, "name", spawn.name);
                insert_optional(&mut spawn_params, "tab_label", spawn.tab_label);
                insert_optional(&mut spawn_params, "split_from", spawn.split_from);
                insert_optional(&mut spawn_params, "direction", spawn.direction);
                if let Some(value) = spawn.startup_timeout_ms {
                    spawn_params.insert("startup_timeout_ms".to_owned(), json!(value));
                }
                insert_optional(&mut spawn_params, "model", spawn.model);
                if let Some(keep) = spawn.keep {
                    spawn_params.insert("keep".to_owned(), json!(keep));
                }
                params.insert("spawn".to_owned(), Value::Object(spawn_params));
            }
            if let Some(value) = max_concurrent {
                params.insert("max_concurrent".to_owned(), json!(value));
            }
            if let Some(value) = workspace_id {
                params.insert("workspace_id".to_owned(), json!(value));
            }
            if let Some(value) = machine {
                params.insert("machine".to_owned(), json!(value));
            }
            if let Some(value) = stall_after_ms {
                params.insert("stall_after_ms".to_owned(), json!(value));
            }
            if let Some(value) = max_runtime_ms {
                params.insert("max_runtime_ms".to_owned(), json!(value));
            }
            if let Some(value) = on_budget {
                params.insert("on_budget".to_owned(), json!(value));
            }
            if inject_task_identity {
                params.insert("inject_task_identity".to_owned(), json!(true));
            }
            if let Some(session_ref) = parent_session_ref {
                params.insert("parent_session_ref".to_owned(), json!(session_ref));
            }
            if wait {
                params.insert(
                    "wait".to_owned(),
                    json!({
                        "until": ["idle", "done", "blocked"],
                        "timeout_ms": timeout_ms,
                    }),
                );
            }
            print_private_result(call_private(
                AGENT_TASK_DISPATCH_METHOD,
                Value::Object(params),
                None,
            )?)
        }
        AgentCommand::Report {
            task_id,
            dispatch_id,
            kind,
            summary,
            turn_id,
        } => {
            let mut params = json!({"task_id": task_id, "dispatch_id": dispatch_id, "kind": kind});
            if let Some(summary) = summary {
                params["summary"] = json!(summary);
            }
            if let Some(turn_id) = turn_id {
                params["turn_id"] = json!(turn_id);
            }
            print_private_result(call_private(AGENT_TASK_REPORT_METHOD, params, None)?)
        }
        AgentCommand::Status { task_id } => print_private_result(call_private(
            AGENT_TASK_STATUS_METHOD,
            json!({"task_id": task_id}),
            None,
        )?),
        AgentCommand::Inbox {
            workspace_id,
            parent_target,
            include_acknowledged,
            limit,
        } => {
            let mut params = Map::new();
            insert_optional(&mut params, "workspace_id", workspace_id);
            insert_optional(&mut params, "parent_target", parent_target);
            params.insert(
                "include_acknowledged".to_owned(),
                json!(include_acknowledged),
            );
            params.insert("limit".to_owned(), json!(limit));
            print_private_result(call_private(
                AGENT_TASK_INBOX_METHOD,
                Value::Object(params),
                None,
            )?)
        }
        AgentCommand::Ack { task_id } => print_private_result(call_private(
            AGENT_TASK_ACK_METHOD,
            json!({"task_id": task_id}),
            None,
        )?),
        AgentCommand::Reclaim { task_id } => print_private_result(call_private(
            crate::prompt::AGENT_TASK_RECLAIM_METHOD,
            json!({"task_id": task_id}),
            None,
        )?),
    }
}

pub(crate) fn run_browser_page(command: BrowserPageCommand) -> Result<ExitCode, String> {
    let (method, params_json) = match command {
        BrowserPageCommand::Lifecycle { params_json } => {
            (BROWSER_PAGE_LIFECYCLE_METHOD, params_json)
        }
        BrowserPageCommand::Action { params_json } => (BROWSER_PAGE_ACTION_METHOD, params_json),
        BrowserPageCommand::Unknown(unknown) => {
            let paths = RuntimePaths::discover()?;
            let state_dir = paths.effective_candidate_state_dir();
            let mut store = crate::state_store::StateStore::open_in_dir(&state_dir, "state")?;
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
                .unwrap_or(0);
            let output = run_browser_page_unknown_in_store(&mut store, unknown, now_ms)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&output).map_err(|error| format!(
                    "cannot encode browser-page unknown output: {error}"
                ))?
            );
            return Ok(ExitCode::SUCCESS);
        }
    };
    let params: Value = serde_json::from_str(&params_json)
        .map_err(|error| format!("browser-page --params-json is invalid JSON: {error}"))?;
    let object = params
        .as_object()
        .ok_or_else(|| "browser-page --params-json must encode an object".to_owned())?;
    let endpoint_ref = object
        .get("endpoint_ref")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| {
            !value.is_empty() && value.len() <= 96 && !value.chars().any(char::is_control)
        })
        .ok_or_else(|| "browser-page params require a valid endpoint_ref".to_owned())?;
    let grant = PageAssistGrant {
        endpoint_ref: endpoint_ref.to_owned(),
    };
    print_private_result(call_private_page_assist(method, params, &grant)?)
}

pub(crate) fn run_browser_page_unknown_in_store(
    store: &mut crate::state_store::StateStore,
    command: BrowserPageUnknownCommand,
    now_ms: i64,
) -> Result<Value, String> {
    match command {
        BrowserPageUnknownCommand::List { limit, json: _ } => {
            let summary = store.list_browser_page_unknown_operations(now_ms, limit)?;
            let items = summary
                .items
                .into_iter()
                .map(|item| {
                    let parsed_result = item
                        .result_json
                        .as_deref()
                        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                        .unwrap_or(Value::Null);
                    json!({
                        "op_id": item.op_id,
                        "idempotency_key": item.idempotency_key,
                        "state": item.state,
                        "phase": item.phase,
                        "created_at": item.created_at,
                        "updated_at": item.updated_at,
                        "expires_at": item.expires_at,
                        "result": parsed_result,
                    })
                })
                .collect::<Vec<_>>();
            Ok(json!({
                "ok": true,
                "action": "browser_page.unknown.list",
                "unresolved_cap": summary.unresolved_cap,
                "unresolved_count": summary.unresolved_count,
                "pending_count": summary.pending_count,
                "expired_pending_count": summary.expired_pending_count,
                "unknown_count": summary.unknown_count,
                "reconciled_count": summary.reconciled_count,
                "items": items,
            }))
        }
        BrowserPageUnknownCommand::Reconcile {
            op_id,
            verdict,
            evidence,
            operator,
            json: _,
        } => {
            let resolved_operator = operator
                .or_else(|| {
                    std::env::var("USER")
                        .ok()
                        .or_else(|| std::env::var("LOGNAME").ok())
                        .or_else(|| std::env::var("USERNAME").ok())
                        .map(|value| value.trim().to_owned())
                        .filter(|value| {
                            !value.is_empty()
                                && value.len() <= 128
                                && !value.chars().any(char::is_control)
                        })
                })
                .unwrap_or_else(|| "local-operator".to_owned());
            let outcome = store.reconcile_browser_page_unknown_operation(
                crate::state_store::BrowserPageReconcileInput {
                    op_id: &op_id,
                    verdict,
                    operator: &resolved_operator,
                    evidence: &evidence,
                    now_ms,
                },
            )?;
            Ok(json!({
                "ok": true,
                "action": "browser_page.unknown.reconcile",
                "op_id": outcome.op_id,
                "idempotency_key": outcome.idempotency_key,
                "verdict": outcome.verdict.as_str(),
                "operator": outcome.operator,
                "evidence": outcome.evidence,
                "reconciled_at_ms": outcome.reconciled_at_ms,
                "audit_op_id": outcome.audit_op_id,
                "idempotent_replay": outcome.idempotent_replay,
                "unresolved_cap": outcome.unresolved_cap,
                "unresolved_before": outcome.unresolved_before,
                "unresolved_after": outcome.unresolved_after,
            }))
        }
    }
}

pub(crate) fn run_webchat(command: WebChatCommand) -> Result<ExitCode, String> {
    match command {
        WebChatCommand::Endpoints { limit } => print_private_result(call_private(
            BROWSER_ENDPOINT_LIST_METHOD,
            json!({"limit": limit}),
            None,
        )?),
        WebChatCommand::Resources {
            endpoint_ref,
            provider,
            kind,
            parent_ref,
            limit,
        } => {
            let mut params = Map::new();
            insert_optional(&mut params, "endpoint_ref", endpoint_ref);
            insert_optional(&mut params, "provider", provider);
            insert_optional(&mut params, "kind", kind);
            insert_optional(&mut params, "parent_ref", parent_ref);
            params.insert("limit".to_owned(), json!(limit));
            print_private_result(call_private(
                BROWSER_RESOURCE_LIST_METHOD,
                Value::Object(params),
                None,
            )?)
        }
        WebChatCommand::Inspect { resource_ref } => {
            let grant = grant_for_resource(&resource_ref)?;
            print_private_result(call_private(
                BROWSER_RESOURCE_INSPECT_METHOD,
                json!({"resource_ref": resource_ref}),
                Some(&grant),
            )?)
        }
        WebChatCommand::Create {
            endpoint_ref,
            provider,
            account_ref,
            space_ref,
            source_url,
            display_label,
            required_app,
            message,
            expected_generation,
            idempotency_key,
            work_chain_id,
        } => {
            let mut params = Map::new();
            let grant = if let Some(source_url) = source_url {
                let grant = grant_for_source_url(&source_url)?;
                params.insert("source_url".to_owned(), json!(source_url));
                grant
            } else {
                let endpoint_ref = endpoint_ref.expect("direct create requires endpoint_ref");
                let provider = provider.expect("direct create requires provider");
                let account_ref = account_ref.expect("direct create requires account_ref");
                params.insert("endpoint_ref".to_owned(), json!(endpoint_ref));
                params.insert("provider".to_owned(), json!(provider));
                params.insert("account_ref".to_owned(), json!(account_ref));
                insert_optional(&mut params, "space_ref", space_ref);
                params.insert(
                    "display_label".to_owned(),
                    json!(display_label.expect("direct create requires display_label")),
                );
                params.insert(
                    "expected_generation".to_owned(),
                    json!(expected_generation.expect("direct create requires expected_generation")),
                );
                BrowserGrant {
                    endpoint_ref,
                    provider,
                    account_ref,
                }
            };
            params.insert("message".to_owned(), json!(message));
            if let Some(app) = required_app {
                params.insert("required_apps".to_owned(), json!([app]));
            }
            params.insert("idempotency_key".to_owned(), json!(idempotency_key));
            insert_optional(&mut params, "work_chain_id", work_chain_id);
            print_private_result(call_private(
                BROWSER_SESSION_CREATE_METHOD,
                Value::Object(params),
                Some(&grant),
            )?)
        }
        WebChatCommand::Send {
            session_ref,
            required_app,
            message,
            expected_generation,
            idempotency_key,
            work_chain_id,
        } => {
            let grant = grant_for_resource(&session_ref)?;
            let mut params = Map::new();
            params.insert("session_ref".to_owned(), json!(session_ref));
            params.insert("message".to_owned(), json!(message));
            if let Some(app) = required_app {
                params.insert("required_apps".to_owned(), json!([app]));
            }
            params.insert("expected_generation".to_owned(), json!(expected_generation));
            params.insert("idempotency_key".to_owned(), json!(idempotency_key));
            insert_optional(&mut params, "work_chain_id", work_chain_id);
            print_private_result(call_private(
                BROWSER_DISPATCH_SUBMIT_METHOD,
                Value::Object(params),
                Some(&grant),
            )?)
        }
        WebChatCommand::DispatchStatus { dispatch_id } => {
            print_private_result(webchat_dispatch_status(&dispatch_id, call_private)?)
        }
        WebChatCommand::Stop {
            dispatch_id,
            expected_generation,
            idempotency_key,
        } => print_private_result(webchat_stop(
            &dispatch_id,
            expected_generation,
            idempotency_key,
            call_private,
        )?),
        WebChatCommand::FanoutStatus { work_chain_id } => print_private_result(call_private(
            BROWSER_DISPATCH_STATUS_METHOD,
            json!({"work_chain_id": work_chain_id}),
            None,
        )?),
        WebChatCommand::Open {
            session_ref,
            expected_generation,
            idempotency_key,
        } => {
            let grant = grant_for_resource(&session_ref)?;
            print_private_result(call_private(
                BROWSER_SESSION_OPEN_METHOD,
                json!({
                    "session_ref": session_ref,
                    "expected_generation": expected_generation,
                    "idempotency_key": idempotency_key,
                }),
                Some(&grant),
            )?)
        }
        WebChatCommand::Archive {
            session_ref,
            expected_generation,
            idempotency_key,
        } => {
            let grant = grant_for_resource(&session_ref)?;
            print_private_result(call_private(
                BROWSER_SESSION_ARCHIVE_METHOD,
                json!({
                    "session_ref": session_ref,
                    "expected_generation": expected_generation,
                    "idempotency_key": idempotency_key,
                }),
                Some(&grant),
            )?)
        }
        WebChatCommand::ArchiveStatus {
            session_ref,
            expected_generation,
        } => {
            let grant = grant_for_resource(&session_ref)?;
            print_private_result(call_private(
                BROWSER_SESSION_ARCHIVE_STATUS_METHOD,
                json!({
                    "session_ref": session_ref,
                    "expected_generation": expected_generation,
                }),
                Some(&grant),
            )?)
        }
        WebChatCommand::Handoff {
            continuity_id,
            source_url,
            objective,
            work_chain_id,
            handoff_id,
            idempotency_key,
            prepare_only,
        } => print_private_result(webchat_handoff(
            WebChatHandoffRequest {
                continuity_id,
                source_url,
                objective,
                work_chain_id,
                handoff_id,
                idempotency_key,
                prepare_only,
            },
            call_private,
        )?),
    }
}

struct WebChatHandoffRequest {
    continuity_id: String,
    source_url: String,
    objective: Option<String>,
    work_chain_id: Option<String>,
    handoff_id: Option<String>,
    idempotency_key: Option<String>,
    prepare_only: bool,
}

/// Canonical handoff for a local agent.
///
/// This never builds a handoff message itself: it asks the runtime for the canonical
/// packet (`herdr_mcp.browser_handoff.prepare`), hands that packet's own
/// `automatic_delivery.params` to the existing source-anchored browser session create,
/// and reports the delivery evidence. A prepared packet is not a completed handoff, and
/// a delivery whose outcome is uncertain is never retried here.
fn webchat_handoff<F>(request: WebChatHandoffRequest, mut call: F) -> Result<Value, String>
where
    F: FnMut(&str, Value, Option<&BrowserGrant>) -> Result<Value, String>,
{
    let mut prepare_params = Map::new();
    prepare_params.insert("continuity_id".to_owned(), json!(request.continuity_id));
    prepare_params.insert("source_url".to_owned(), json!(request.source_url));
    insert_optional(&mut prepare_params, "objective", request.objective);
    insert_optional(&mut prepare_params, "work_chain_id", request.work_chain_id);
    insert_optional(&mut prepare_params, "handoff_id", request.handoff_id);
    let prepared = call(
        BROWSER_HANDOFF_PREPARE_METHOD,
        Value::Object(prepare_params),
        None,
    )?;
    if prepared.get("ok").and_then(Value::as_bool) != Some(true) {
        return Ok(prepared);
    }

    let canonical_params = prepared
        .pointer("/automatic_delivery/params")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| "canonical handoff packet has no automatic_delivery params".to_owned())?;
    let canonical_message = canonical_params
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| "canonical handoff packet has no delivery message".to_owned())?
        .to_owned();
    let canonical_source_url = canonical_params
        .get("source_url")
        .and_then(Value::as_str)
        .ok_or_else(|| "canonical handoff packet has no source_url".to_owned())?
        .to_owned();
    let copy_prompt = prepared
        .pointer("/manual_delivery/copy_prompt")
        .and_then(Value::as_str)
        .ok_or_else(|| "canonical handoff packet has no manual delivery prompt".to_owned())?;
    if copy_prompt != canonical_message {
        return Err(
            "canonical handoff packet returned divergent automatic and manual messages".to_owned(),
        );
    }

    let route = prepared
        .get("source_route")
        .filter(|value| !value.is_null());
    let delivery = if request.prepare_only {
        json!({
            "attempted": false,
            "completed": false,
            "reason": "prepare_only",
            "delivery_state": Value::Null,
            "replayed": false,
            "session_ref": Value::Null,
            "dispatch_id": Value::Null,
            "result": Value::Null,
        })
    } else if let Some(route) = route {
        let grant = BrowserGrant {
            endpoint_ref: handoff_route_string(route, "endpoint_ref")?,
            provider: handoff_route_string(route, "provider")?,
            account_ref: handoff_route_string(route, "account_ref")?,
        };
        let idempotency_key = match request.idempotency_key.clone() {
            Some(value) => value,
            None => prepared
                .pointer("/handoff/handoff_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "canonical handoff packet has no handoff_id".to_owned())?
                .to_owned(),
        };
        let mut create_params = Map::new();
        create_params.insert("source_url".to_owned(), json!(canonical_source_url));
        create_params.insert("message".to_owned(), json!(canonical_message));
        if let Some(work_chain_id) = canonical_params.get("work_chain_id").cloned()
            && !work_chain_id.is_null()
        {
            create_params.insert("work_chain_id".to_owned(), work_chain_id);
        }
        create_params.insert("idempotency_key".to_owned(), json!(idempotency_key));
        let result = call(
            BROWSER_SESSION_CREATE_METHOD,
            Value::Object(create_params),
            Some(&grant),
        )?;
        handoff_delivery_result(&result)
    } else {
        let reason = prepared
            .get("source_route_error")
            .and_then(Value::as_str)
            .unwrap_or("browser_source_route_unavailable");
        json!({
            "attempted": false,
            "completed": false,
            "reason": reason,
            "delivery_state": Value::Null,
            "replayed": false,
            "session_ref": Value::Null,
            "dispatch_id": Value::Null,
            "result": Value::Null,
        })
    };

    let completed = delivery.get("completed").and_then(Value::as_bool) == Some(true);
    let attempted = delivery.get("attempted").and_then(Value::as_bool) == Some(true);

    let mut output = prepared;
    if let Some(object) = output.as_object_mut() {
        object.insert("action".to_owned(), json!("webchat_handoff"));
        if let Some(automatic) = object
            .get_mut("automatic_delivery")
            .and_then(Value::as_object_mut)
        {
            for (key, value) in delivery.as_object().into_iter().flatten() {
                automatic.insert(key.clone(), value.clone());
            }
        }
        object.insert(
            "instruction".to_owned(),
            json!(handoff_instruction(
                attempted,
                completed,
                request.prepare_only
            )),
        );
    }
    Ok(output)
}

fn handoff_delivery_result(result: &Value) -> Value {
    let code = result.get("code").and_then(Value::as_str);
    let delivery_state = result
        .get("delivery_state")
        .and_then(Value::as_str)
        .or_else(|| code.filter(|code| BrowserDeliveryState::parse(code).is_ok()));
    let reason = code.filter(|code| BrowserDeliveryState::parse(code).is_err());
    json!({
        "attempted": true,
        "completed": delivery_state == Some("applied"),
        "reason": reason,
        "delivery_state": delivery_state,
        "replayed": result.get("replayed").cloned().unwrap_or(json!(false)),
        "session_ref": result.get("session_ref").cloned().unwrap_or(Value::Null),
        "dispatch_id": result.pointer("/dispatch/dispatch_id").cloned().unwrap_or(Value::Null),
        "result": result,
    })
}

fn handoff_route_string(route: &Value, field: &str) -> Result<String, String> {
    route
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("canonical handoff packet has no source route {field}"))
}

fn handoff_instruction(attempted: bool, completed: bool, prepare_only: bool) -> &'static str {
    if completed {
        "Canonical handoff prepared and automatically delivered: the target conversation was created and its first step is continuity.resume for the same continuity_id. Re-check live workspace / Git / runtime state on the target side, and do not create a second conversation for the same logical handoff."
    } else if attempted {
        "Canonical handoff prepared, but automatic browser delivery did not complete. Do not blindly re-create it: read the returned delivery_state, session_ref, dispatch_id and result first, and use webchat dispatch-status for an existing dispatch. The same canonical message is available as manual_delivery.copy_prompt. A retry of the same logical handoff must reuse the same idempotency key."
    } else if prepare_only {
        "Canonical handoff prepared only; automatic delivery was not attempted. Nothing was created: hand manual_delivery.copy_prompt to the user for a WebChat conversation, and do not report this as a completed handoff."
    } else {
        "Canonical handoff prepared, but automatic delivery was not attempted because the source conversation route is unavailable. Nothing was created: re-observe the browser resources, or hand manual_delivery.copy_prompt to the user for a WebChat conversation. This is a prepared packet, not a completed handoff."
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BrowserGrant {
    endpoint_ref: String,
    provider: String,
    account_ref: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PageAssistGrant {
    endpoint_ref: String,
}

fn grant_for_source_url(source_url: &str) -> Result<BrowserGrant, String> {
    let result = call_private_trusted_read(
        BROWSER_SOURCE_RESOLVE_METHOD,
        json!({"source_url": source_url}),
    )?;
    if result.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(format!(
            "cannot resolve WebChat source route: {}",
            compact_json(&result)
        ));
    }
    browser_grant_from_source_result(&result)
}

fn browser_grant_from_source_result(result: &Value) -> Result<BrowserGrant, String> {
    let route = result
        .get("route")
        .and_then(Value::as_object)
        .ok_or_else(|| "browser source resolution returned no route".to_owned())?;
    Ok(BrowserGrant {
        endpoint_ref: required_json_string(route, "endpoint_ref")?.to_owned(),
        provider: required_json_string(route, "provider")?.to_owned(),
        account_ref: required_json_string(route, "account_ref")?.to_owned(),
    })
}

fn resolve_dispatch_session_grant<F>(dispatch: &Value, call: &mut F) -> Result<BrowserGrant, String>
where
    F: FnMut(&str, Value, Option<&BrowserGrant>) -> Result<Value, String>,
{
    let target_session_ref = dispatch
        .get("target_session_ref")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "browser dispatch is missing target_session_ref".to_owned())?;
    grant_for_resource_with_call(target_session_ref, call)
}

fn webchat_dispatch_status<F>(dispatch_id: &str, mut call: F) -> Result<Value, String>
where
    F: FnMut(&str, Value, Option<&BrowserGrant>) -> Result<Value, String>,
{
    let mut status = call(
        BROWSER_DISPATCH_STATUS_METHOD,
        json!({"dispatch_id": dispatch_id}),
        None,
    )?;
    if status.get("ok").and_then(Value::as_bool) == Some(true)
        && status
            .pointer("/dispatch/result/answer_unavailable/reason")
            .and_then(Value::as_str)
            == Some("caller_grant_missing")
        && let Some(dispatch) = status.get("dispatch")
        && let Ok(grant) = resolve_dispatch_session_grant(dispatch, &mut call)
        && let Ok(upgraded) = call(
            BROWSER_DISPATCH_STATUS_METHOD,
            json!({"dispatch_id": dispatch_id}),
            Some(&grant),
        )
        && upgraded.get("ok").and_then(Value::as_bool) == Some(true)
        && let Some(upgraded_dispatch) = upgraded.get("dispatch").cloned()
        && let Some(object) = status.as_object_mut()
    {
        object.insert("dispatch".to_owned(), upgraded_dispatch);
    }
    Ok(status)
}

fn webchat_stop<F>(
    dispatch_id: &str,
    expected_generation: Option<i64>,
    idempotency_key: Option<String>,
    mut call: F,
) -> Result<Value, String>
where
    F: FnMut(&str, Value, Option<&BrowserGrant>) -> Result<Value, String>,
{
    let status = call(
        BROWSER_DISPATCH_STATUS_METHOD,
        json!({"dispatch_id": dispatch_id}),
        None,
    )?;
    if status.get("ok").and_then(Value::as_bool) != Some(true) {
        return Ok(status);
    }
    let dispatch = status
        .get("dispatch")
        .ok_or_else(|| "browser dispatch status returned no dispatch".to_owned())?;
    let dispatch_generation = dispatch
        .get("expected_generation")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .ok_or_else(|| "browser dispatch is missing expected_generation".to_owned())?;
    let grant = resolve_dispatch_session_grant(dispatch, &mut call)?;
    let key = idempotency_key.unwrap_or_else(|| format!("stop:{dispatch_id}"));
    call(
        BROWSER_DISPATCH_STOP_METHOD,
        json!({
            "dispatch_id": dispatch_id,
            "expected_generation": expected_generation.unwrap_or(dispatch_generation),
            "idempotency_key": key,
        }),
        Some(&grant),
    )
}

fn grant_for_resource(resource_ref: &str) -> Result<BrowserGrant, String> {
    grant_for_resource_with_call(resource_ref, &mut call_private)
}

fn grant_for_resource_with_call<F>(resource_ref: &str, call: &mut F) -> Result<BrowserGrant, String>
where
    F: FnMut(&str, Value, Option<&BrowserGrant>) -> Result<Value, String>,
{
    let mut current_ref = resource_ref.to_owned();
    let mut expected_endpoint: Option<String> = None;
    let mut expected_provider: Option<String> = None;
    for _ in 0..4 {
        let result = call(
            BROWSER_RESOURCE_INSPECT_METHOD,
            json!({"resource_ref": current_ref}),
            None,
        )?;
        if result.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(format!(
                "cannot resolve WebChat grant scope: {}",
                compact_json(&result)
            ));
        }
        let resource = result
            .get("resource")
            .and_then(Value::as_object)
            .ok_or_else(|| "browser resource inspection returned no resource".to_owned())?;
        let endpoint_ref = required_json_string(resource, "endpoint_ref")?;
        let provider = required_json_string(resource, "provider")?;
        if expected_endpoint
            .as_deref()
            .is_some_and(|value| value != endpoint_ref)
            || expected_provider
                .as_deref()
                .is_some_and(|value| value != provider)
        {
            return Err("browser resource parent scope changed during grant resolution".to_owned());
        }
        expected_endpoint.get_or_insert_with(|| endpoint_ref.to_owned());
        expected_provider.get_or_insert_with(|| provider.to_owned());
        let kind = required_json_string(resource, "kind")?;
        if kind == "account" {
            return Ok(BrowserGrant {
                endpoint_ref: endpoint_ref.to_owned(),
                provider: provider.to_owned(),
                account_ref: required_json_string(resource, "resource_ref")?.to_owned(),
            });
        }
        current_ref = resource
            .get("parent_ref")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "browser resource has no account parent".to_owned())?
            .to_owned();
    }
    Err("browser resource parent chain exceeds supported depth".to_owned())
}

fn private_call_trace(
    webchat_grant: Option<&BrowserGrant>,
    page_assist_grant: Option<&PageAssistGrant>,
) -> Option<Map<String, Value>> {
    let mut trace = Map::new();
    if let Some(grant) = webchat_grant {
        trace.insert(
            "webchat_control_grants".to_owned(),
            json!([{
                "endpoint_ref": grant.endpoint_ref,
                "provider": grant.provider,
                "account_ref": grant.account_ref,
            }]),
        );
    }
    if let Some(grant) = page_assist_grant {
        trace.insert(
            "page_assist_grants".to_owned(),
            json!([{"endpoint_ref": grant.endpoint_ref}]),
        );
    }
    (!trace.is_empty()).then_some(trace)
}

pub(crate) fn call_agent_gate(method: &str, params: Value) -> Result<Value, String> {
    call_private(method, params, None)
}

fn call_private(
    method: &str,
    params: Value,
    webchat_grant: Option<&BrowserGrant>,
) -> Result<Value, String> {
    call_private_with_context(method, params, webchat_grant, None, false)
}

fn call_private_page_assist(
    method: &str,
    params: Value,
    page_assist_grant: &PageAssistGrant,
) -> Result<Value, String> {
    call_private_with_context(method, params, None, Some(page_assist_grant), false)
}

fn call_private_trusted_read(method: &str, params: Value) -> Result<Value, String> {
    call_private_with_context(method, params, None, None, true)
}

fn dispatch_local_private_raw(
    method: &str,
    params: &Value,
    workstation_id: &str,
    trace: Option<Map<String, Value>>,
    trusted_local_read: bool,
    endpoint_override: Option<(&str, &str)>,
) -> Result<RuntimeToolResult, (&'static str, String)> {
    if !params.is_object() {
        return Err((
            "invalid_params",
            "local private call params must be an object".to_owned(),
        ));
    }
    let contract = crate::contract::identity().map_err(|e| ("runtime_unavailable", e))?;
    let (endpoint, token, runtime_generation) = match endpoint_override {
        Some((ep, tok)) => (ep.to_owned(), tok.to_owned(), None),
        None => {
            let paths = RuntimePaths::discover().map_err(|e| ("config_unavailable", e))?;
            let token = crate::service_manager::doctor_runtime_token()
                .map_err(|e| ("runtime_unavailable", e))?
                .ok_or_else(|| {
                    (
                        "runtime_unavailable",
                        "local Herdr-MCP runtime credential is unavailable".to_owned(),
                    )
                })?;
            let cfg_file =
                crate::config::Config::load_for_instance(&paths.config_file, &paths.instance)
                    .map_err(|e| ("config_unavailable", e))?;
            let gen_id = active_runtime_generation(&paths.config_dir)
                .map_err(|e| ("active_runtime_unavailable", e))?;
            (
                format!("http://127.0.0.1:{}/mcp", cfg_file.runtime_port),
                token,
                gen_id,
            )
        }
    };
    let mut config = LocalMcpConfig::new(token, contract.hash.clone());
    config.endpoint = endpoint;
    config.contract_epoch = u64::from(contract.epoch);
    config.runtime_generation = runtime_generation;
    let transport = LocalMcpTransport::new(config).map_err(|e| {
        (
            "runtime_unavailable",
            format!("cannot initialize local MCP transport: {e:?}"),
        )
    })?;
    let encoded_params = serde_json::to_string(params).map_err(|e| {
        (
            "invalid_params",
            format!("cannot encode local private call params: {e}"),
        )
    })?;
    let arguments = Map::from_iter([
        ("method".to_owned(), json!(method)),
        ("params".to_owned(), json!(encoded_params)),
    ]);
    let request = RuntimeRequest {
        workstation_id: workstation_id.to_owned(),
        request_id: local_request_id(),
        operation: "herdr_call".to_owned(),
        arguments: Some(arguments),
        timeout_ms: Some(local_private_timeout_ms(method, params).into()),
        contract_epoch: Some(u64::from(contract.epoch).into()),
        contract_hash: Some(contract.hash),
        idempotency_key: params
            .get("idempotency_key")
            .and_then(Value::as_str)
            .map(str::to_owned),
        trace,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| {
            (
                "runtime_unavailable",
                format!("cannot create local CLI runtime: {e}"),
            )
        })?;
    Ok(if method == AGENT_TASK_REPORT_METHOD {
        runtime.block_on(transport.dispatch_worker_report_request(request))
    } else if trusted_local_read {
        runtime.block_on(transport.dispatch_trusted_local_read_request(request))
    } else {
        runtime.block_on(transport.dispatch_request(request))
    })
}

fn call_private_with_context(
    method: &str,
    params: Value,
    webchat_grant: Option<&BrowserGrant>,
    page_assist_grant: Option<&PageAssistGrant>,
    trusted_local_read: bool,
) -> Result<Value, String> {
    let trace = private_call_trace(webchat_grant, page_assist_grant);
    let result = dispatch_local_private_raw(
        method,
        &params,
        "local-agent-cli",
        trace,
        trusted_local_read,
        None,
    )
    .map_err(|(_, message)| {
        format!("{message} (run 'herdr-mcp status' or 'herdr-mcp service start' to verify the local runtime)")
    })?;
    match result {
        RuntimeToolResult::Success { result } => decode_tool_result(result),
        RuntimeToolResult::Failure {
            code,
            retryable,
            message,
            details,
        } => Err(format!(
            "local MCP call failed: code={code} retryable={retryable} message={message}{} (run 'herdr-mcp status' or 'herdr-mcp service start' to verify the local runtime)",
            details
                .as_ref()
                .map(|value| format!(" details={}", compact_json(value)))
                .unwrap_or_default()
        )),
    }
}

// browser_session.create waits out the runtime broker's 80s create actuation
// plus a 22s late-acceptance readback actuation (BROWSER_ACTUATION_TIMEOUT,
// mcp.rs browser_session_create_late_acceptance_readback) and the ~5.25s
// post-wait reconciliation sweep; 115s keeps the local caller alive to receive
// the settled reservation instead of a client-side timeout that would force a
// same-key replay. It stays under LOCAL_MCP_MAX_TIMEOUT_MS (120s) in
// link/local_mcp.rs. Other private calls keep the 30s default.
/// Slack above one spawn chain for transport and runtime bookkeeping.
const AGENT_DISPATCH_SPAWN_SLACK_MS: u64 = 10_000;
/// The local MCP transport clamps at this cap; never ask for more.
const AGENT_DISPATCH_SPAWN_MAX_WAIT_MS: u64 = 120_000;
/// Floor so a tiny requested chain still leaves a usable transport window.
const AGENT_DISPATCH_SPAWN_MIN_WAIT_MS: u64 = 30_000;

/// The CLI must outlive the WHOLE spawn chain the runtime runs (pane create,
/// agent.start, readiness and prompt) and never exceed the transport cap.
fn spawn_dispatch_wait_ms(startup_timeout_ms: Option<u64>) -> u64 {
    let chain = startup_timeout_ms
        .unwrap_or(crate::prompt::SPAWN_CHAIN_DEFAULT_MS)
        .min(crate::prompt::SPAWN_CHAIN_MAX_MS);
    chain.saturating_add(AGENT_DISPATCH_SPAWN_SLACK_MS).clamp(
        AGENT_DISPATCH_SPAWN_MIN_WAIT_MS,
        AGENT_DISPATCH_SPAWN_MAX_WAIT_MS,
    )
}

fn local_private_timeout_ms(method: &str, params: &Value) -> u64 {
    // Keep the create budget as this block's value: the cross-language budget
    // test parses it straight from this source text.
    if method == "herdr_mcp.browser_session.create" {
        115_000
    } else if method == AGENT_TASK_DISPATCH_METHOD && params.get("spawn").is_some() {
        spawn_dispatch_wait_ms(
            params
                .get("spawn")
                .and_then(|spawn| spawn.get("startup_timeout_ms"))
                .and_then(Value::as_u64),
        )
    } else {
        30_000
    }
}

fn decode_tool_result(result: Option<Value>) -> Result<Value, String> {
    let value = result.ok_or_else(|| "local MCP call returned no result".to_owned())?;
    let text = value
        .pointer("/content/0/text")
        .and_then(Value::as_str)
        .ok_or_else(|| "local MCP call returned an unexpected tool result".to_owned())?;
    serde_json::from_str(text)
        .map_err(|error| format!("local MCP tool result is invalid JSON: {error}"))
}

fn active_runtime_generation(config_dir: &std::path::Path) -> Result<Option<String>, String> {
    if let Ok(value) = std::env::var("HERDR_MCP_RUNTIME_GENERATION")
        && !value.trim().is_empty()
    {
        return Ok(Some(value));
    }
    let current = config_dir.join("runtime/current");
    #[cfg(target_os = "windows")]
    {
        if current.is_dir() {
            return Ok(fs::read_to_string(current.join("generation"))
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty()));
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(target) = fs::read_link(&current) {
            return Ok(target
                .file_name()
                .and_then(|value| value.to_str())
                .filter(|value| !value.is_empty())
                .map(str::to_owned));
        }
    }
    Ok(None)
}

fn insert_optional(map: &mut Map<String, Value>, key: &str, value: Option<String>) {
    if let Some(value) = value {
        map.insert(key.to_owned(), json!(value));
    }
}

fn repo_id_for_project_path(path: &Path) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["remote", "get-url", "origin"])
        .output()
        .map_err(|error| {
            format!(
                "cannot inspect Git origin for project path {}: {error}",
                path.display()
            )
        })?;
    if !output.status.success() {
        return Err(format!(
            "project path {} has no readable Git origin",
            path.display()
        ));
    }
    let remote = String::from_utf8(output.stdout)
        .map_err(|_| "project Git origin is not valid UTF-8".to_owned())?;
    canonical_repo_id_from_remote(remote.trim()).ok_or_else(|| {
        format!(
            "project Git origin for {} cannot be mapped to a canonical Work Memory repo_id",
            path.display()
        )
    })
}

fn canonical_repo_id_from_remote(remote: &str) -> Option<String> {
    let remote = remote.trim().trim_end_matches('/');
    if remote.is_empty() {
        return None;
    }
    let (host, raw_path) = if remote.contains("://") {
        let url = Url::parse(remote).ok()?;
        let host = url.host_str()?.to_ascii_lowercase();
        (host, url.path().trim_matches('/').to_owned())
    } else {
        let (authority, path) = remote.split_once(':')?;
        let host = authority.rsplit('@').next()?.to_ascii_lowercase();
        (host, path.trim_matches('/').to_owned())
    };
    let raw_path = raw_path.strip_suffix(".git").unwrap_or(&raw_path);
    let mut parts = raw_path
        .split('/')
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if parts.len() < 2 {
        return None;
    }
    if host == "github.com" {
        parts
            .iter_mut()
            .for_each(|part| part.make_ascii_lowercase());
    }
    let repo_id = format!("{host}/{}", parts.join("/"));
    crate::state_store::valid_canonical_work_memory_repo_id(&repo_id).then_some(repo_id)
}

pub(crate) fn print_private_result(value: Value) -> Result<ExitCode, String> {
    println!(
        "{}",
        serde_json::to_string_pretty(&value)
            .map_err(|error| format!("cannot encode local CLI result: {error}"))?
    );
    Ok(if value.get("ok").and_then(Value::as_bool) == Some(true) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

fn required_json_string<'a>(object: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("browser resource is missing {key}"))
}

fn local_request_id() -> String {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_micros())
        .unwrap_or(0);
    format!("local-agent-cli-{}-{micros}", std::process::id())
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned())
}

/// Structured local MCP dispatch helper for `hm agent dispatch` (H1-4),
/// reusing `dispatch_local_private_raw` without flattening tool errors.
pub(crate) fn dispatch_agent_task_for_hm(
    params: Value,
    endpoint_override: Option<(&str, &str)>,
) -> Value {
    call_agent_method_for_hm(
        AGENT_TASK_DISPATCH_METHOD,
        "hm-agent-dispatch",
        params,
        false,
        endpoint_override,
    )
}

/// Structured local MCP helper for `hm agent <dispatch|inbox|status|ack|reclaim>`.
pub(crate) fn call_agent_method_for_hm(
    method: &str,
    workstation_id: &str,
    params: Value,
    read_only: bool,
    endpoint_override: Option<(&str, &str)>,
) -> Value {
    let err_json = |code: &str, delivery_state: &str, message: String, details: Option<Value>| {
        let mut payload = json!({
            "ok": false,
            "code": code,
            "runtime": "tui",
            "delivery_state": delivery_state,
            "retryable": false,
            "fallback_allowed": false,
            "message": message,
        });
        if let (Some(obj), Some(det)) = (payload.as_object_mut(), details) {
            obj.insert("details".to_owned(), det);
        }
        payload
    };
    match dispatch_local_private_raw(
        method,
        &params,
        workstation_id,
        None,
        read_only,
        endpoint_override,
    ) {
        Err((code, message)) => err_json(code, "not_delivered", message, None),
        Ok(RuntimeToolResult::Success { result }) => match decode_tool_result(result) {
            Ok(mut value) => {
                if let Some(obj) = value.as_object_mut() {
                    obj.entry("runtime".to_owned())
                        .or_insert_with(|| json!("tui"));
                    obj.entry("fallback_allowed".to_owned())
                        .or_insert_with(|| json!(false));
                }
                value
            }
            Err(error) => err_json(
                "invalid_runtime_response",
                if read_only {
                    "not_delivered"
                } else {
                    "unknown"
                },
                error,
                None,
            ),
        },
        Ok(RuntimeToolResult::Failure {
            code,
            retryable: _,
            message,
            details,
        }) => {
            let delivery_state = if read_only
                || matches!(
                    code.as_str(),
                    "bad_request"
                        | "unauthorized"
                        | "runtime_generation_mismatch"
                        | "contract_mismatch"
                        | "jsonrpc_error"
                ) {
                "not_delivered"
            } else {
                "unknown"
            };
            err_json(&code, delivery_state, message, details)
        }
    }
}

/// Structured local MCP public-tool dispatch helper for `hm` read-only verbs
/// such as `hm events` -> `herdr_since` (H1-7), reusing `LocalMcpTransport`.
pub(crate) fn dispatch_local_public_tool_for_hm(
    operation: &str,
    arguments: Map<String, Value>,
    endpoint_override: Option<(&str, &str)>,
) -> Value {
    let err_json = |code: &str, delivery_state: &str, message: String, details: Option<Value>| {
        let mut payload = json!({
            "ok": false,
            "code": code,
            "runtime": "tui",
            "delivery_state": delivery_state,
            "retryable": false,
            "fallback_allowed": false,
            "message": message,
        });
        if let (Some(obj), Some(det)) = (payload.as_object_mut(), details) {
            obj.insert("details".to_owned(), det);
        }
        payload
    };
    let contract = match crate::contract::identity() {
        Ok(contract) => contract,
        Err(error) => return err_json("runtime_unavailable", "not_delivered", error, None),
    };
    let (endpoint, token, runtime_generation) = match endpoint_override {
        Some((ep, tok)) => (ep.to_owned(), tok.to_owned(), None),
        None => {
            let paths = match RuntimePaths::discover() {
                Ok(paths) => paths,
                Err(error) => return err_json("config_unavailable", "not_delivered", error, None),
            };
            let token = match crate::service_manager::doctor_runtime_token() {
                Ok(Some(token)) => token,
                Ok(None) => {
                    return err_json(
                        "runtime_unavailable",
                        "not_delivered",
                        "local Herdr-MCP runtime credential is unavailable".to_owned(),
                        None,
                    );
                }
                Err(error) => return err_json("runtime_unavailable", "not_delivered", error, None),
            };
            let cfg_file =
                match crate::config::Config::load_for_instance(&paths.config_file, &paths.instance)
                {
                    Ok(cfg) => cfg,
                    Err(error) => {
                        return err_json("config_unavailable", "not_delivered", error, None);
                    }
                };
            let gen_id = match active_runtime_generation(&paths.config_dir) {
                Ok(gen_id) => gen_id,
                Err(error) => {
                    return err_json("active_runtime_unavailable", "not_delivered", error, None);
                }
            };
            (
                format!("http://127.0.0.1:{}/mcp", cfg_file.runtime_port),
                token,
                gen_id,
            )
        }
    };
    let mut config = LocalMcpConfig::new(token, contract.hash.clone());
    config.endpoint = endpoint;
    config.contract_epoch = u64::from(contract.epoch);
    config.runtime_generation = runtime_generation;
    let transport = match LocalMcpTransport::new(config) {
        Ok(transport) => transport,
        Err(error) => {
            return err_json(
                "runtime_unavailable",
                "not_delivered",
                format!("cannot initialize local MCP transport: {error:?}"),
                None,
            );
        }
    };
    let request = RuntimeRequest {
        workstation_id: "hm-local".to_owned(),
        request_id: local_request_id(),
        operation: operation.to_owned(),
        arguments: Some(arguments),
        timeout_ms: Some(20_000u64.into()),
        contract_epoch: Some(u64::from(contract.epoch).into()),
        contract_hash: Some(contract.hash),
        idempotency_key: None,
        trace: None,
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            return err_json(
                "runtime_unavailable",
                "not_delivered",
                format!("cannot create local CLI runtime: {error}"),
                None,
            );
        }
    };
    match runtime.block_on(transport.dispatch_request(request)) {
        RuntimeToolResult::Success { result } => match decode_tool_result(result) {
            Ok(mut value) => {
                if let Some(obj) = value.as_object_mut() {
                    obj.entry("runtime".to_owned())
                        .or_insert_with(|| json!("tui"));
                    obj.entry("fallback_allowed".to_owned())
                        .or_insert_with(|| json!(false));
                }
                value
            }
            Err(error) => err_json("invalid_runtime_response", "unknown", error, None),
        },
        RuntimeToolResult::Failure {
            code,
            retryable: _,
            message,
            details,
        } => err_json(&code, "not_delivered", message, details),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_session_create_gets_the_extended_local_call_budget_only() {
        assert_eq!(
            local_private_timeout_ms("herdr_mcp.browser_session.create", &json!({})),
            115_000
        );
        assert_eq!(
            local_private_timeout_ms("herdr_mcp.browser_session.open", &json!({})),
            30_000
        );
    }

    /// user operator | Given a spawn dispatch | When the local CLI calls the
    /// runtime | Then the request budget covers the whole spawn chain and stays
    /// inside the local transport cap.
    #[test]
    fn spawn_dispatch_local_call_budget_covers_the_whole_chain() {
        let default_wait = spawn_dispatch_wait_ms(None);
        assert_eq!(default_wait, 35_000);
        assert!(
            default_wait >= crate::prompt::SPAWN_CHAIN_DEFAULT_MS,
            "the CLI must outlive the runtime chain"
        );
        let requested = crate::prompt::SPAWN_CHAIN_MAX_MS;
        let max_wait = spawn_dispatch_wait_ms(Some(requested));
        assert_eq!(max_wait, 110_000);
        assert!(
            max_wait <= AGENT_DISPATCH_SPAWN_MAX_WAIT_MS,
            "never ask for more than the transport cap"
        );
        assert!(
            max_wait >= requested,
            "the CLI must cover the chain it asked for"
        );
        assert_eq!(spawn_dispatch_wait_ms(Some(1)), 30_000);
        assert_eq!(
            local_private_timeout_ms(
                AGENT_TASK_DISPATCH_METHOD,
                &json!({"spawn": {"kind": "pi"}})
            ),
            35_000
        );
        assert_eq!(
            local_private_timeout_ms(
                AGENT_TASK_DISPATCH_METHOD,
                &json!({"target": "w1:p1", "text": "work"})
            ),
            30_000
        );
    }

    #[test]
    fn grant_trace_contains_only_the_requested_browser_scope() {
        let webchat = BrowserGrant {
            endpoint_ref: "ep_test".to_owned(),
            provider: "chatgpt".to_owned(),
            account_ref: "br_test".to_owned(),
        };
        let webchat_trace = private_call_trace(Some(&webchat), None).unwrap();
        assert_eq!(
            webchat_trace["webchat_control_grants"][0]["provider"],
            "chatgpt"
        );
        assert!(webchat_trace.get("page_assist_grants").is_none());
        assert!(webchat_trace.get("bearer_token").is_none());

        let page_assist = PageAssistGrant {
            endpoint_ref: "bep_test".to_owned(),
        };
        let page_trace = private_call_trace(None, Some(&page_assist)).unwrap();
        assert_eq!(
            page_trace["page_assist_grants"][0]["endpoint_ref"],
            "bep_test"
        );
        assert!(page_trace.get("webchat_control_grants").is_none());
        assert!(page_trace.get("webchat_authorization").is_none());
        assert!(page_trace.get("bearer_token").is_none());
    }

    #[test]
    fn user_source_route_result_builds_the_exact_grant() {
        let result = json!({
            "ok": true,
            "route": {
                "session_ref": "br_session_b",
                "endpoint_ref": "bep_b",
                "provider": "chatgpt",
                "account_ref": "br_account_b",
                "space_ref": "br_space_b",
                "expected_generation": 22,
            }
        });
        assert_eq!(
            browser_grant_from_source_result(&result).unwrap(),
            BrowserGrant {
                endpoint_ref: "bep_b".to_owned(),
                provider: "chatgpt".to_owned(),
                account_ref: "br_account_b".to_owned(),
            }
        );
    }

    const HANDOFF_SOURCE_URL: &str =
        "https://chatgpt.com/g/g-p-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/c/source-conv";
    const HANDOFF_ID: &str = "hh_0123456789abcdef0123456789abcdef";

    fn canonical_handoff_message() -> String {
        format!(
            "继续 continuity_id hc:canonical。第一步调用 continuity.resume 恢复权威 journal。恢复后重新检查\
             目标设备上的实时 workspace / Git / runtime 状态。原会话：{HANDOFF_SOURCE_URL} \
             [HERDR_CONTINUITY_REF id={HANDOFF_ID} continuity_id=hc:canonical] \
             continuity_id: hc:canonical [END_HERDR_CONTINUITY_REF]"
        )
    }

    fn canonical_prepare_response(source_route: Value, source_route_error: Value) -> Value {
        let message = canonical_handoff_message();
        json!({
            "ok": true,
            "source_route": source_route,
            "source_route_error": source_route_error,
            "handoff": {
                "handoff_id": HANDOFF_ID,
                "continuity_id": "hc:canonical",
                "source_url": HANDOFF_SOURCE_URL,
                "message": message,
                "work_chain_id": Value::Null,
                "target_context": {"provider": "chatgpt", "project_id": "g-p-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},
            },
            "automatic_delivery": {
                "method": BROWSER_SESSION_CREATE_METHOD,
                "params": {
                    "source_url": HANDOFF_SOURCE_URL,
                    "message": message,
                    "work_chain_id": Value::Null,
                },
            },
            "manual_delivery": {"copy_prompt": message},
        })
    }

    fn canonical_source_route() -> Value {
        json!({
            "session_ref": "br_source",
            "provider": "chatgpt",
            "endpoint_ref": "bep_endpoint",
            "account_ref": "br_account",
            "space_ref": "br_space",
            "display_label": "herdr-mcp",
            "expected_generation": 7,
        })
    }

    fn applied_create_response(replayed: bool) -> Value {
        json!({
            "ok": true,
            "code": Value::Null,
            "operation": BROWSER_SESSION_CREATE_METHOD,
            "reservation_ref": "bsr_target",
            "reservation_state": "materialized",
            "session_ref": "br_target",
            "delivery_state": "applied",
            "dispatch": {
                "dispatch_id": "bd_target",
                "target_session_ref": "br_target",
                "delivery_state": "applied",
            },
            "replayed": replayed,
            "reconciled": false,
        })
    }

    struct FakeRuntime {
        prepare: Value,
        create: Value,
        calls: Vec<(String, Value, Option<BrowserGrant>)>,
    }

    impl FakeRuntime {
        fn new(prepare: Value, create: Value) -> Self {
            Self {
                prepare,
                create,
                calls: Vec::new(),
            }
        }

        fn call(
            &mut self,
            method: &str,
            params: Value,
            grant: Option<&BrowserGrant>,
        ) -> Result<Value, String> {
            self.calls.push((method.to_owned(), params, grant.cloned()));
            match method {
                BROWSER_HANDOFF_PREPARE_METHOD => Ok(self.prepare.clone()),
                BROWSER_SESSION_CREATE_METHOD => Ok(self.create.clone()),
                other => Err(format!("unexpected private method {other}")),
            }
        }

        fn create_calls(&self) -> Vec<&Value> {
            self.calls
                .iter()
                .filter(|(method, _, _)| method == BROWSER_SESSION_CREATE_METHOD)
                .map(|(_, params, _)| params)
                .collect()
        }
    }

    fn handoff_request(idempotency_key: Option<&str>, prepare_only: bool) -> WebChatHandoffRequest {
        WebChatHandoffRequest {
            continuity_id: "hc:canonical".to_owned(),
            source_url: HANDOFF_SOURCE_URL.to_owned(),
            objective: None,
            work_chain_id: None,
            handoff_id: None,
            idempotency_key: idempotency_key.map(str::to_owned),
            prepare_only,
        }
    }

    #[test]
    fn webchat_handoff_reuses_the_canonical_message_and_is_idempotent() {
        let mut runtime = FakeRuntime::new(
            canonical_prepare_response(canonical_source_route(), Value::Null),
            applied_create_response(false),
        );
        let first = webchat_handoff(handoff_request(None, false), |method, params, grant| {
            runtime.call(method, params, grant)
        })
        .unwrap();
        let message = canonical_handoff_message();
        assert_eq!(runtime.calls.len(), 2);
        assert_eq!(runtime.calls[0].0, BROWSER_HANDOFF_PREPARE_METHOD);
        assert!(runtime.calls[0].2.is_none());
        let create = runtime.create_calls()[0].clone();
        assert_eq!(create["source_url"], HANDOFF_SOURCE_URL);
        // The CLI must hand the canonical string through unchanged.
        assert_eq!(create["message"], message);
        assert_eq!(
            first["automatic_delivery"]["params"]["message"],
            first["manual_delivery"]["copy_prompt"]
        );
        assert_eq!(first["manual_delivery"]["copy_prompt"], message);
        // One logical handoff keeps one idempotency key, so a re-run cannot fork a conversation.
        assert_eq!(create["idempotency_key"], HANDOFF_ID);
        assert_eq!(create.get("work_chain_id"), None);
        let grant = runtime.calls[1].2.clone().unwrap();
        assert_eq!(grant.endpoint_ref, "bep_endpoint");
        assert_eq!(grant.account_ref, "br_account");
        assert_eq!(grant.provider, "chatgpt");
        assert_eq!(first["automatic_delivery"]["attempted"], true);
        assert_eq!(first["automatic_delivery"]["completed"], true);
        assert_eq!(first["automatic_delivery"]["delivery_state"], "applied");
        assert_eq!(first["automatic_delivery"]["session_ref"], "br_target");
        assert_eq!(first["automatic_delivery"]["dispatch_id"], "bd_target");
        assert_eq!(first["handoff"]["continuity_id"], "hc:canonical");
        assert!(
            first["instruction"]
                .as_str()
                .unwrap()
                .contains("automatically delivered")
        );

        runtime.create = applied_create_response(true);
        let replay = webchat_handoff(handoff_request(None, false), |method, params, grant| {
            runtime.call(method, params, grant)
        })
        .unwrap();
        let calls = runtime.create_calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], calls[1]);
        assert_eq!(replay["automatic_delivery"]["replayed"], true);
        assert_eq!(replay["automatic_delivery"]["completed"], true);
    }

    #[test]
    fn webchat_handoff_keeps_the_copy_prompt_when_the_route_is_unavailable() {
        let mut runtime = FakeRuntime::new(
            canonical_prepare_response(Value::Null, json!("browser_source_session_not_found")),
            applied_create_response(false),
        );
        let output = webchat_handoff(handoff_request(None, false), |method, params, grant| {
            runtime.call(method, params, grant)
        })
        .unwrap();
        assert_eq!(runtime.create_calls().len(), 0);
        assert_eq!(output["ok"], true);
        assert_eq!(output["automatic_delivery"]["attempted"], false);
        assert_eq!(output["automatic_delivery"]["completed"], false);
        assert_eq!(
            output["automatic_delivery"]["reason"],
            "browser_source_session_not_found"
        );
        assert_eq!(
            output["manual_delivery"]["copy_prompt"],
            canonical_handoff_message()
        );
        assert!(
            output["instruction"]
                .as_str()
                .unwrap()
                .contains("not a completed handoff")
        );
    }

    #[test]
    fn user_handoff_given_ambiguous_source_when_cli_prepares_then_automatic_delivery_refused() {
        let mut runtime = FakeRuntime::new(
            canonical_prepare_response(Value::Null, json!("browser_canonical_url_ambiguous")),
            applied_create_response(false),
        );
        let output = webchat_handoff(handoff_request(None, false), |method, params, grant| {
            runtime.call(method, params, grant)
        })
        .unwrap();
        // An ambiguous source never reaches automatic delivery; the reported reason is the
        // runtime's fail-closed code so the caller can resolve the profile/account first.
        assert_eq!(runtime.create_calls().len(), 0);
        assert_eq!(output["ok"], true);
        assert_eq!(output["source_route"], Value::Null);
        assert_eq!(
            output["source_route_error"],
            "browser_canonical_url_ambiguous"
        );
        assert_eq!(output["automatic_delivery"]["attempted"], false);
        assert_eq!(output["automatic_delivery"]["completed"], false);
        assert_eq!(
            output["automatic_delivery"]["reason"],
            "browser_canonical_url_ambiguous"
        );
        assert_eq!(
            output["manual_delivery"]["copy_prompt"],
            canonical_handoff_message()
        );
        assert!(
            output["instruction"]
                .as_str()
                .unwrap()
                .contains("not a completed handoff")
        );
    }

    #[test]
    fn webchat_handoff_does_not_retry_an_uncertain_delivery() {
        let mut runtime = FakeRuntime::new(
            canonical_prepare_response(canonical_source_route(), Value::Null),
            json!({
                "ok": false,
                "code": "uncertain",
                "reservation_ref": "bsr_target",
                "reservation_state": "reserved",
                "delivery_state": "uncertain",
                "replayed": false,
                "reconciled": false,
            }),
        );
        let output = webchat_handoff(handoff_request(None, false), |method, params, grant| {
            runtime.call(method, params, grant)
        })
        .unwrap();
        assert_eq!(runtime.create_calls().len(), 1);
        assert_eq!(output["automatic_delivery"]["attempted"], true);
        assert_eq!(output["automatic_delivery"]["completed"], false);
        assert_eq!(output["automatic_delivery"]["delivery_state"], "uncertain");
        assert_eq!(output["automatic_delivery"]["session_ref"], Value::Null);
        assert_eq!(
            output["automatic_delivery"]["result"]["reservation_ref"],
            "bsr_target"
        );
        assert!(output["manual_delivery"]["copy_prompt"].is_string());
        assert!(
            output["instruction"]
                .as_str()
                .unwrap()
                .contains("did not complete")
        );
    }

    #[test]
    fn webchat_handoff_prepare_only_and_explicit_keys_change_nothing_canonical() {
        let mut runtime = FakeRuntime::new(
            canonical_prepare_response(canonical_source_route(), Value::Null),
            applied_create_response(false),
        );
        let prepared = webchat_handoff(handoff_request(Some("ignored"), true), |m, p, g| {
            runtime.call(m, p, g)
        })
        .unwrap();
        assert_eq!(runtime.create_calls().len(), 0);
        assert_eq!(prepared["automatic_delivery"]["attempted"], false);
        assert_eq!(prepared["automatic_delivery"]["reason"], "prepare_only");
        assert_eq!(
            prepared["manual_delivery"]["copy_prompt"],
            canonical_handoff_message()
        );
        // A resolvable source route must not turn --prepare-only into the
        // "route unavailable" instruction.
        let instruction = prepared["instruction"].as_str().unwrap();
        assert!(
            instruction
                .contains("Canonical handoff prepared only; automatic delivery was not attempted.")
        );
        assert!(!instruction.contains("source conversation route is unavailable"));

        let mut runtime = FakeRuntime::new(
            canonical_prepare_response(canonical_source_route(), Value::Null),
            applied_create_response(false),
        );
        webchat_handoff(handoff_request(Some("explicit-key"), false), |m, p, g| {
            runtime.call(m, p, g)
        })
        .unwrap();
        assert_eq!(runtime.create_calls()[0]["idempotency_key"], "explicit-key");
        assert_eq!(
            runtime.create_calls()[0]["message"],
            canonical_handoff_message()
        );
    }

    #[test]
    fn webchat_handoff_refuses_a_divergent_or_unprepared_packet() {
        let mut divergent = canonical_prepare_response(canonical_source_route(), Value::Null);
        divergent["manual_delivery"]["copy_prompt"] = json!("a different handoff message");
        let mut runtime = FakeRuntime::new(divergent, applied_create_response(false));
        let error = webchat_handoff(handoff_request(None, false), |m, p, g| {
            runtime.call(m, p, g)
        })
        .unwrap_err();
        assert!(error.contains("divergent"), "unexpected error: {error}");
        assert_eq!(runtime.create_calls().len(), 0);

        let mut runtime = FakeRuntime::new(
            json!({"ok": false, "code": "continuity_not_found"}),
            applied_create_response(false),
        );
        let output = webchat_handoff(handoff_request(None, false), |m, p, g| {
            runtime.call(m, p, g)
        })
        .unwrap();
        assert_eq!(output["code"], "continuity_not_found");
        assert_eq!(runtime.create_calls().len(), 0);
    }

    #[test]
    fn canonical_repo_id_accepts_common_git_remote_forms() {
        for remote in [
            "git@github.com:WhShang/Herdr-MCP.git",
            "ssh://git@github.com/WhShang/Herdr-MCP.git",
            "https://github.com/WhShang/Herdr-MCP.git",
        ] {
            assert_eq!(
                canonical_repo_id_from_remote(remote).as_deref(),
                Some("github.com/whshang/herdr-mcp")
            );
        }
        assert_eq!(
            canonical_repo_id_from_remote("https://git.example.com/Team/Repo.git").as_deref(),
            Some("git.example.com/Team/Repo")
        );
        assert!(canonical_repo_id_from_remote("/tmp/repo").is_none());
    }

    #[test]
    fn webchat_dispatch_status_upgrades_only_on_caller_grant_missing_and_preserves_reconcile_fields()
     {
        let mut calls: Vec<(String, Value, Option<BrowserGrant>)> = Vec::new();
        let output = webchat_dispatch_status("bd_settled_1", |method, params, grant| {
            calls.push((method.to_owned(), params.clone(), grant.cloned()));
            match method {
                BROWSER_DISPATCH_STATUS_METHOD if grant.is_none() => Ok(json!({
                    "ok": true,
                    "reconciled": true,
                    "reconciliation_code": null,
                    "target_dispatch": {"dispatch_id": "bd_parent_1"},
                    "work_memory_writeback": {"attempted": true},
                    "dispatch": {
                        "dispatch_id": "bd_settled_1",
                        "target_session_ref": "br_session_1",
                        "expected_generation": 7,
                        "result": {
                            "settled": true,
                            "answer_unavailable": {"reason": "caller_grant_missing"},
                        }
                    }
                })),
                BROWSER_RESOURCE_INSPECT_METHOD => Ok(json!({
                    "ok": true,
                    "resource": {
                        "resource_ref": "br_session_1",
                        "endpoint_ref": "bep_1",
                        "provider": "chatgpt",
                        "kind": "account"
                    }
                })),
                BROWSER_DISPATCH_STATUS_METHOD if grant.is_some() => Ok(json!({
                    "ok": true,
                    "reconciled": false,
                    "reconciliation_code": null,
                    "dispatch": {
                        "dispatch_id": "bd_settled_1",
                        "target_session_ref": "br_session_1",
                        "expected_generation": 7,
                        "result": {
                            "settled": true,
                            "answer": {
                                "text": "hello world",
                                "truncated": false,
                                "bytes": 11,
                                "assistant_message_ref": "assistant-1",
                                "evidence_id": "ev_1",
                            }
                        }
                    }
                })),
                other => panic!("unexpected method {other}"),
            }
        })
        .unwrap();
        assert_eq!(calls.len(), 3);
        assert_eq!(output["reconciled"], true);
        assert_eq!(output["reconciliation_code"], Value::Null);
        assert_eq!(output["target_dispatch"]["dispatch_id"], "bd_parent_1");
        assert_eq!(output["work_memory_writeback"]["attempted"], true);
        assert_eq!(
            output["dispatch"]["result"]["answer"]["text"],
            "hello world"
        );

        let mut non_grant_calls = 0usize;
        let scope_unavailable = webchat_dispatch_status("bd_noscope_1", |method, _, _| {
            non_grant_calls += 1;
            assert_eq!(method, BROWSER_DISPATCH_STATUS_METHOD);
            Ok(json!({
                "ok": true,
                "dispatch": {
                    "dispatch_id": "bd_noscope_1",
                    "target_session_ref": "br_session_1",
                    "result": {
                        "settled": true,
                        "answer_unavailable": {"reason": "scope_unavailable"},
                    }
                }
            }))
        })
        .unwrap();
        assert_eq!(non_grant_calls, 1);
        assert_eq!(
            scope_unavailable["dispatch"]["result"]["answer_unavailable"]["reason"],
            "scope_unavailable"
        );
    }

    #[test]
    fn webchat_stop_resolves_grant_and_propagates_honest_outcomes() {
        let mut seen_stop_grant: Option<BrowserGrant> = None;
        let mut seen_stop_params: Option<Value> = None;
        let stopped = webchat_stop(
            "bd_running_1",
            None,
            None,
            |method, params, grant| match method {
                BROWSER_DISPATCH_STATUS_METHOD => Ok(json!({
                    "ok": true,
                    "dispatch": {
                        "dispatch_id": "bd_running_1",
                        "target_session_ref": "br_session_1",
                        "expected_generation": 7,
                    }
                })),
                BROWSER_RESOURCE_INSPECT_METHOD => Ok(json!({
                    "ok": true,
                    "resource": {
                        "resource_ref": "br_session_1",
                        "endpoint_ref": "bep_1",
                        "provider": "chatgpt",
                        "kind": "account"
                    }
                })),
                BROWSER_DISPATCH_STOP_METHOD => {
                    seen_stop_grant = grant.cloned();
                    seen_stop_params = Some(params);
                    Ok(json!({
                        "ok": false,
                        "code": "uncertain",
                        "stop_outcome": "stop_requested",
                        "delivery_state": "uncertain",
                    }))
                }
                other => panic!("unexpected method {other}"),
            },
        )
        .unwrap();
        assert_eq!(stopped["stop_outcome"], "stop_requested");
        assert_eq!(
            seen_stop_grant,
            Some(BrowserGrant {
                endpoint_ref: "bep_1".to_owned(),
                provider: "chatgpt".to_owned(),
                account_ref: "br_session_1".to_owned(),
            })
        );
        assert_eq!(seen_stop_params.as_ref().unwrap()["expected_generation"], 7);
        assert_eq!(
            seen_stop_params.as_ref().unwrap()["idempotency_key"],
            "stop:bd_running_1"
        );

        let missing = webchat_stop("bd_missing", None, None, |method, _, _| {
            assert_eq!(method, BROWSER_DISPATCH_STATUS_METHOD);
            Ok(json!({"ok": false, "code": "browser_dispatch_not_found"}))
        })
        .unwrap();
        assert_eq!(missing["ok"], false);
        assert_eq!(missing["code"], "browser_dispatch_not_found");
    }
}
