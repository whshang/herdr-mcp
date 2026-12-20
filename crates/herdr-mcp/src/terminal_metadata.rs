//! Shared managed metadata projection for unified terminal objects.
//!
//! `terminal.label` is runtime-owned metadata, not a provider-native window or
//! pane rename. One canonical object key is used by every provider so list,
//! get, events, and label responses project the same value.

#![cfg_attr(not(unix), allow(dead_code))]

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::state_store::{OperationLedgerInput, StateStore};

pub(crate) const TERMINAL_MANAGED_METADATA_KIND: &str = "terminal_managed_metadata";

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct TerminalObjectKey {
    pub(crate) backend_kind: String,
    pub(crate) backend_instance: String,
    pub(crate) endpoint_identity: String,
    pub(crate) object_id: String,
    pub(crate) object_generation: String,
}

impl TerminalObjectKey {
    pub(crate) fn from_terminal_json(value: &Value) -> Option<Self> {
        let identity = value.get("identity");
        let string = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .or_else(|| identity?.get(key).and_then(Value::as_str))
                .map(str::to_owned)
        };
        Some(Self {
            backend_kind: string("backend_kind")?,
            backend_instance: string("backend_instance")?,
            endpoint_identity: string("endpoint_identity")?,
            object_id: string("object_id")
                .or_else(|| string("pane_id"))
                .or_else(|| string("address"))?,
            object_generation: string("object_generation")?,
        })
    }

    fn canonical(&self) -> String {
        format!(
            "{}\n{}\n{}\n{}\n{}",
            self.backend_kind,
            self.backend_instance,
            self.endpoint_identity,
            self.object_id,
            self.object_generation
        )
    }

    pub(crate) fn row_id(&self) -> String {
        let digest = Sha256::digest(self.canonical().as_bytes());
        let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
        format!("terminal_managed_metadata:{hex}")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub(crate) struct TerminalManagedMetadata {
    pub(crate) schema_version: u32,
    pub(crate) backend_kind: String,
    pub(crate) backend_instance: String,
    pub(crate) endpoint_identity: String,
    pub(crate) object_id: String,
    pub(crate) object_generation: String,
    pub(crate) label: Option<String>,
    pub(crate) creation_receipt_op_id: String,
    pub(crate) updated_at_ms: i64,
}

impl TerminalManagedMetadata {
    fn new(
        key: &TerminalObjectKey,
        label: Option<String>,
        creation_receipt_op_id: &str,
        updated_at_ms: i64,
    ) -> Self {
        Self {
            schema_version: 1,
            backend_kind: key.backend_kind.clone(),
            backend_instance: key.backend_instance.clone(),
            endpoint_identity: key.endpoint_identity.clone(),
            object_id: key.object_id.clone(),
            object_generation: key.object_generation.clone(),
            label,
            creation_receipt_op_id: creation_receipt_op_id.to_owned(),
            updated_at_ms,
        }
    }
}

pub(crate) fn read_label(
    store: &StateStore,
    key: &TerminalObjectKey,
) -> Result<Option<String>, String> {
    let Some(row) = store.operation_ledger(&key.row_id())? else {
        return Ok(None);
    };
    if row.kind != TERMINAL_MANAGED_METADATA_KIND {
        return Err("terminal managed metadata row kind mismatch".to_owned());
    }
    let Some(raw) = row.result_json.as_deref() else {
        return Ok(None);
    };
    let metadata: TerminalManagedMetadata = serde_json::from_str(raw)
        .map_err(|error| format!("cannot decode terminal managed metadata: {error}"))?;
    if metadata.backend_kind != key.backend_kind
        || metadata.backend_instance != key.backend_instance
        || metadata.endpoint_identity != key.endpoint_identity
        || metadata.object_id != key.object_id
        || metadata.object_generation != key.object_generation
    {
        return Err("terminal managed metadata identity mismatch".to_owned());
    }
    Ok(metadata.label)
}

pub(crate) fn write_label(
    store: &mut StateStore,
    key: &TerminalObjectKey,
    label: Option<String>,
    creation_receipt_op_id: &str,
    now_ms: i64,
) -> Result<(), String> {
    let metadata = TerminalManagedMetadata::new(key, label, creation_receipt_op_id, now_ms);
    let encoded = serde_json::to_string(&metadata)
        .map_err(|error| format!("cannot encode terminal managed metadata: {error}"))?;
    store.put_operation_ledger(OperationLedgerInput {
        op_id: &key.row_id(),
        kind: TERMINAL_MANAGED_METADATA_KIND,
        idempotency_key: None,
        request_hash: None,
        phase: "active",
        state: if metadata.label.is_some() {
            "labeled"
        } else {
            "cleared"
        },
        result_json: &encoded,
        now_ms,
        expires_at: None,
    })
}

/// Shared `terminal.label` argument validation for every provider: `null`
/// clears the managed label, a 1..=128 byte string without control characters
/// sets it. Everything else is rejected before any state-store write.
pub(crate) fn validate_label_arg(
    object: &serde_json::Map<String, Value>,
) -> Result<Option<String>, &'static str> {
    match object.get("label") {
        Some(Value::Null) => Ok(None),
        Some(Value::String(label))
            if !label.is_empty() && label.len() <= 128 && !label.chars().any(char::is_control) =>
        {
            Ok(Some(label.clone()))
        }
        _ => Err("label must be null or a 1..=128 byte string without control characters"),
    }
}

/// Adds the uniform `label` field to one terminal metadata projection. Rows
/// without a managed label receive `null`, making absence explicit rather than
/// confusing it with provider-native titles/labels.
pub(crate) fn apply_label_projection(store: &StateStore, value: &mut Value) -> Result<(), String> {
    let Some(key) = TerminalObjectKey::from_terminal_json(value) else {
        return Ok(());
    };
    let label = read_label(store, &key)?;
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "label".to_owned(),
            label.map_or(Value::Null, |text| json!(text)),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_metadata_key_validation_and_state_store_roundtrip() {
        // 1. Key extraction (top-level vs nested identity, object_id > pane_id > address)
        let top = json!({
            "backend_kind": "core",
            "backend_instance": "core",
            "endpoint_identity": "core_1",
            "pane_id": "t7",
            "address": "t_addr",
            "object_generation": "gen_1"
        });
        let key_top = TerminalObjectKey::from_terminal_json(&top).unwrap();
        assert_eq!(key_top.object_id, "t7");
        assert_eq!(key_top.object_generation, "gen_1");

        let nested = json!({
            "identity": {
                "backend_kind": "rex",
                "backend_instance": "work",
                "endpoint_identity": "rex_ep_1",
                "object_id": "block:1",
                "object_generation": "rexgen_1"
            }
        });
        let key_nested = TerminalObjectKey::from_terminal_json(&nested).unwrap();
        assert_eq!(key_nested.backend_kind, "rex");
        assert_eq!(key_nested.object_id, "block:1");
        assert_ne!(key_top.row_id(), key_nested.row_id());
        assert!(key_top.row_id().starts_with("terminal_managed_metadata:"));

        let addr_only = json!({
            "backend_kind": "core",
            "backend_instance": "core",
            "endpoint_identity": "core_1",
            "address": "t9",
            "object_generation": "gen_9"
        });
        assert_eq!(
            TerminalObjectKey::from_terminal_json(&addr_only)
                .unwrap()
                .object_id,
            "t9"
        );
        assert!(TerminalObjectKey::from_terminal_json(&json!({"backend_kind": "core"})).is_none());

        // 2. validate_label_arg
        assert_eq!(
            validate_label_arg(json!({"label": null}).as_object().unwrap()).unwrap(),
            None
        );
        assert_eq!(
            validate_label_arg(json!({"label": "build-runner"}).as_object().unwrap()).unwrap(),
            Some("build-runner".to_owned())
        );
        assert!(validate_label_arg(json!({}).as_object().unwrap()).is_err());
        assert!(validate_label_arg(json!({"label": ""}).as_object().unwrap()).is_err());
        assert!(
            validate_label_arg(json!({"label": "x".repeat(129)}).as_object().unwrap()).is_err()
        );
        assert!(validate_label_arg(json!({"label": "bad\nline"}).as_object().unwrap()).is_err());
        assert!(validate_label_arg(json!({"label": "bad\x1b"}).as_object().unwrap()).is_err());
        assert!(validate_label_arg(json!({"label": 42}).as_object().unwrap()).is_err());

        // 3. StateStore roundtrip + error branches
        let mut store = StateStore::open(":memory:").unwrap();
        assert_eq!(read_label(&store, &key_top).unwrap(), None);

        let mut projected = top.clone();
        apply_label_projection(&store, &mut projected).unwrap();
        assert_eq!(projected["label"], Value::Null);

        write_label(&mut store, &key_top, Some("alpha".to_owned()), "op_1", 1000).unwrap();
        assert_eq!(
            read_label(&store, &key_top).unwrap().as_deref(),
            Some("alpha")
        );
        apply_label_projection(&store, &mut projected).unwrap();
        assert_eq!(projected["label"], json!("alpha"));

        // Overwrite & clear
        write_label(&mut store, &key_top, None, "op_2", 2000).unwrap();
        assert_eq!(read_label(&store, &key_top).unwrap(), None);
        apply_label_projection(&store, &mut projected).unwrap();
        assert_eq!(projected["label"], Value::Null);

        // Corrupt JSON
        store
            .put_operation_ledger(OperationLedgerInput {
                op_id: &key_top.row_id(),
                kind: TERMINAL_MANAGED_METADATA_KIND,
                idempotency_key: None,
                request_hash: None,
                phase: "active",
                state: "labeled",
                result_json: "{not-json",
                now_ms: 3000,
                expires_at: None,
            })
            .unwrap();
        assert!(
            read_label(&store, &key_top)
                .unwrap_err()
                .contains("cannot decode")
        );

        // Identity mismatch
        let mismatched = TerminalManagedMetadata::new(&key_nested, Some("x".into()), "op_3", 4000);
        store
            .put_operation_ledger(OperationLedgerInput {
                op_id: &key_top.row_id(),
                kind: TERMINAL_MANAGED_METADATA_KIND,
                idempotency_key: None,
                request_hash: None,
                phase: "active",
                state: "labeled",
                result_json: &serde_json::to_string(&mismatched).unwrap(),
                now_ms: 4000,
                expires_at: None,
            })
            .unwrap();
        assert!(
            read_label(&store, &key_top)
                .unwrap_err()
                .contains("identity mismatch")
        );

        // Row kind mismatch (fresh key whose row_id has not been inserted yet)
        let kind_mismatch_key = TerminalObjectKey {
            backend_kind: "core".to_owned(),
            backend_instance: "core".to_owned(),
            endpoint_identity: "core_kind_mismatch".to_owned(),
            object_id: "t_km".to_owned(),
            object_generation: "gen_km".to_owned(),
        };
        store
            .put_operation_ledger(OperationLedgerInput {
                op_id: &kind_mismatch_key.row_id(),
                kind: "other_kind",
                idempotency_key: None,
                request_hash: None,
                phase: "active",
                state: "labeled",
                result_json: "{}",
                now_ms: 5000,
                expires_at: None,
            })
            .unwrap();
        assert!(
            read_label(&store, &kind_mismatch_key)
                .unwrap_err()
                .contains("row kind mismatch")
        );
    }
}
