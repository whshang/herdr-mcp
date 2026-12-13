//! Durable gate facts. No RPC caller can attest human approval.
use super::StateStore;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Count unacknowledged receipts still held by an open decision gate,
/// inside the caller's scope. The scan starts from the partial
/// `idx_task_decision_gates_open` index and joins the task ledger rows,
/// so cost is bounded by the number of open gates rather than a full
/// scan of both ledgers with one gate lookup per row (#1023 follow-up).
/// Scope, unacknowledged and worker-done/terminal predicates mirror
/// `prompt::task_ack_scoped` exactly.
const SCOPED_GATED_RECEIPT_SQL: &str = "
SELECT count(*) FROM task_decision_gates AS gate
JOIN operations AS task ON task.op_id = gate.task_id
WHERE gate.status = 'open'
  AND task.kind = 'herdr_prompt_task'
  AND task.phase IN ('active', 'terminal')
  AND (task.expires_at IS NULL OR task.expires_at > ?1)
  AND json_extract(task.result_json, '$.acknowledged_at_ms') IS NULL
  AND (?2 IS NULL OR json_extract(task.result_json, '$.workspace_id') = ?2)
  AND (?3 IS NULL OR json_extract(task.result_json, '$.target') = ?3
                   OR json_extract(task.result_json, '$.pane_id') = ?3)
  AND (?4 IS NULL OR json_extract(task.result_json, '$.updated_at_ms') <= ?4)
  AND (?5 IS NULL OR json_extract(task.result_json, '$.parent_session_ref') = ?5)
  AND (json_extract(task.result_json, '$.worker_done_at_ms') IS NOT NULL
       OR json_extract(task.result_json, '$.lifecycle') IN
          ('completed', 'blocked', 'failed', 'delivery_uncertain'))";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct DecisionGate {
    pub gate_id: String,
    pub task_id: String,
    pub question: String,
    pub options: Vec<String>,
    pub status: String,
    pub resolution: Option<String>,
    pub resolved_by: Option<Value>,
    pub created_at_ms: u64,
    pub resolved_at_ms: Option<u64>,
    #[serde(skip)]
    pub creator_parent_session_ref: Option<String>,
}

impl StateStore {
    pub(crate) fn decision_gate(&self, gate_id: &str) -> Result<Option<DecisionGate>, String> {
        let row: Option<(String, Option<String>)> = self.conn.query_row(
            "SELECT record_json, creator_parent_session_ref FROM task_decision_gates WHERE gate_id = ?1",
            [gate_id], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional().map_err(|error| format!("cannot read decision gate: {error}"))?;
        row.map(decode_gate).transpose()
    }

    pub(crate) fn open_decision_gate(&self, task_id: &str) -> Result<Option<DecisionGate>, String> {
        // Read the open predicate and payload in one SQLite snapshot. A CLI
        // resolution between two SELECTs must not project a resolved gate as open.
        let row: Option<(String, Option<String>)> = self.conn.query_row(
            "SELECT record_json, creator_parent_session_ref FROM task_decision_gates WHERE task_id = ?1 AND status = 'open'",
            [task_id], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional().map_err(|error| format!("cannot read task decision gate: {error}"))?;
        row.map(decode_gate).transpose()
    }

    pub(crate) fn gated_receipt_count_in_scope(
        &self,
        workspace_id: Option<&str>,
        target: Option<&str>,
        before_ms: Option<u64>,
        parent_session_ref: Option<&str>,
        now_ms: u64,
    ) -> Result<usize, String> {
        let before = before_ms.map(|value| i64::try_from(value).unwrap_or(i64::MAX));
        let count: i64 = self
            .conn
            .query_row(
                SCOPED_GATED_RECEIPT_SQL,
                params![
                    i64::try_from(now_ms).unwrap_or(i64::MAX),
                    workspace_id,
                    target,
                    before,
                    parent_session_ref,
                ],
                |row| row.get(0),
            )
            .map_err(|error| format!("cannot count scoped gated receipts: {error}"))?;
        Ok(count as usize)
    }

    pub(crate) fn insert_decision_gate(&self, gate: &DecisionGate) -> Result<(), String> {
        let encoded = serde_json::to_string(gate).map_err(|error| error.to_string())?;
        self.conn.execute(
            "INSERT INTO task_decision_gates (gate_id, task_id, creator_parent_session_ref, status, record_json) VALUES (?1, ?2, ?3, 'open', ?4)",
            params![gate.gate_id, gate.task_id, gate.creator_parent_session_ref, encoded],
        ).map_err(|error| format!("cannot create decision gate: {error}"))?;
        Ok(())
    }

    /// Compare-and-set is shared by cancellation and the interactive CLI.
    /// Resolution is never reachable through an MCP/agent method.
    pub(crate) fn close_decision_gate(
        &self,
        gate_id: &str,
        resolution: Option<&str>,
        now: u64,
    ) -> Result<DecisionGate, String> {
        let mut gate = self.decision_gate(gate_id)?.ok_or("gate_not_found")?;
        if gate.status != "open" {
            return Err("gate_not_open".to_owned());
        }
        if let Some(resolution) = resolution {
            if !gate.options.iter().any(|option| option == resolution) {
                return Err("gate_invalid_resolution".to_owned());
            }
            gate.status = "resolved".to_owned();
            gate.resolution = Some(resolution.to_owned());
            gate.resolved_by = Some(json!({"class": "local_cli_interactive"}));
            gate.resolved_at_ms = Some(now);
        } else {
            gate.status = "cancelled".to_owned();
        }
        let encoded = serde_json::to_string(&gate).map_err(|error| error.to_string())?;
        let changed = self.conn.execute(
            "UPDATE task_decision_gates SET status = ?2, record_json = ?3 WHERE gate_id = ?1 AND status = 'open'",
            params![gate_id, gate.status, encoded],
        ).map_err(|error| format!("cannot close decision gate: {error}"))?;
        if changed != 1 {
            return Err("gate_not_open".to_owned());
        }
        Ok(gate)
    }
}

fn decode_gate((encoded, scope): (String, Option<String>)) -> Result<DecisionGate, String> {
    let mut gate: DecisionGate = serde_json::from_str(&encoded)
        .map_err(|error| format!("invalid decision gate: {error}"))?;
    gate.creator_parent_session_ref = scope;
    Ok(gate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_store::OperationLedgerInput;

    fn gated_task(
        store: &mut StateStore,
        task_id: &str,
        workspace: &str,
        acked: bool,
        worker_done: bool,
        lifecycle: &str,
    ) {
        let payload = json!({
            "target": "child",
            "pane_id": "w:p",
            "workspace_id": workspace,
            "parent_session_ref": null,
            "updated_at_ms": 100,
            "acknowledged_at_ms": if acked { Some(110u64) } else { None::<u64> },
            "worker_done_at_ms": if worker_done { Some(90u64) } else { None::<u64> },
            "lifecycle": lifecycle,
        })
        .to_string();
        store
            .put_operation_ledger(OperationLedgerInput {
                op_id: task_id,
                kind: "herdr_prompt_task",
                idempotency_key: None,
                request_hash: None,
                phase: "active",
                state: "running",
                result_json: &payload,
                now_ms: 10,
                expires_at: Some(1000),
            })
            .unwrap();
        store
            .insert_decision_gate(&DecisionGate {
                gate_id: format!("gate:{task_id}"),
                task_id: task_id.to_owned(),
                question: "continue?".to_owned(),
                options: vec!["yes".to_owned()],
                status: "open".to_owned(),
                resolution: None,
                resolved_by: None,
                created_at_ms: 10,
                resolved_at_ms: None,
                creator_parent_session_ref: None,
            })
            .unwrap();
    }

    /// user store owner | Given two open-gated receipts in different workspaces
    /// and targets | When scoped counts run | Then all four scope filters apply
    /// and SQLite plans the count through the open-gate index.
    #[test]
    fn scoped_gated_count_filters_and_uses_open_gate_index() {
        let mut store = StateStore::open(":memory:").unwrap();
        gated_task(&mut store, "t1", "w1", false, true, "running");
        gated_task(&mut store, "t2", "w2", false, true, "running");
        let count = |workspace, target, before, parent| {
            store
                .gated_receipt_count_in_scope(workspace, target, before, parent, 20)
                .unwrap()
        };

        assert_eq!(count(Some("w1"), None, None, None), 1);
        assert_eq!(count(Some("w2"), None, None, None), 1);
        assert_eq!(count(None, None, None, None), 2);
        assert_eq!(count(None, Some("child"), None, None), 2);
        assert_eq!(count(None, Some("other"), None, None), 0);
        assert_eq!(count(None, None, Some(99), None), 0);
        assert_eq!(count(None, None, Some(100), None), 2);
        assert_eq!(count(None, None, None, Some("parent")), 0);

        let mut statement = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {SCOPED_GATED_RECEIPT_SQL}"))
            .unwrap();
        let plan: Vec<String> = statement
            .query_map(
                params![20i64, None::<&str>, None::<&str>, None::<i64>, None::<&str>],
                |row| row.get(3),
            )
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|line| line.contains("idx_task_decision_gates_open")),
            "expected open-gate index in query plan: {plan:#?}"
        );
    }

    /// user store owner | Given open-gated rows that were acknowledged, never
    /// reached worker-done, or already reached a terminal lifecycle | When a
    /// scoped count runs | Then only the genuine gated receipt counts.
    #[test]
    fn scoped_gated_count_excludes_acked_and_non_receipts() {
        let mut store = StateStore::open(":memory:").unwrap();
        gated_task(&mut store, "acked", "w1", true, true, "running");
        gated_task(&mut store, "not-done", "w1", false, false, "running");
        gated_task(&mut store, "terminal", "w1", false, false, "completed");
        assert_eq!(
            store
                .gated_receipt_count_in_scope(Some("w1"), None, None, None, 20)
                .unwrap(),
            1
        );
    }
}
