//! #626 grant migration CLI parsing and Edge request/response helpers.
//!
//! Nothing here touches or relaxes the caller grant check.

/// Annotate a grant row JSON value with derived `*` WebChat control metadata
/// when `kind == "page_assist"` (#882).
fn annotate_page_assist_derived_wildcard(row: &mut serde_json::Value) {
    if row.get("kind").and_then(serde_json::Value::as_str) != Some("page_assist") {
        return;
    }
    let endpoint_ref = row
        .get("endpoint_ref")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if endpoint_ref.is_empty() || endpoint_ref == "*" {
        return;
    }
    if let Some(obj) = row.as_object_mut() {
        obj.entry("derived_webchat_control".to_owned())
            .or_insert_with(|| {
                serde_json::json!({
                    "provider": "*",
                    "account_ref": "*",
                    "scope": "endpoint"
                })
            });
    }
}

/// Reconcile `/connectors/page-assist/orphans` list output with the fleet's
/// currently active connector IDs (#882):
/// - Rows whose `connector_id` is still active on `/connectors` (for example a
///   sibling ChatGPT connector whose OAuth client pointer rotated to a newer
///   approval) are moved to `active_connector_rows` with
///   `connector_status: "active_rotated_pointer"` and `effective_at_forward: true`.
/// - `orphans` retains only rows bound to revoked or non-active connectors.
/// - `page_assist` rows disclose `derived_webchat_control` (`provider: "*"`,
///   `account_ref: "*"`, `scope: "endpoint"`).
pub fn reconcile_orphan_list_response(
    mut payload: serde_json::Value,
    active_connector_ids: &std::collections::BTreeSet<String>,
) -> serde_json::Value {
    let Some(raw_orphans) = payload
        .get_mut("orphans")
        .and_then(serde_json::Value::as_array_mut)
        .map(std::mem::take)
    else {
        return payload;
    };

    let mut stranded = Vec::new();
    let mut active_rotated = payload
        .get_mut("active_connector_rows")
        .and_then(serde_json::Value::as_array_mut)
        .map(std::mem::take)
        .unwrap_or_default();

    for row in &mut active_rotated {
        annotate_page_assist_derived_wildcard(row);
        if let Some(obj) = row.as_object_mut() {
            obj.insert(
                "connector_status".to_owned(),
                serde_json::Value::String("active_rotated_pointer".to_owned()),
            );
            obj.insert(
                "effective_at_forward".to_owned(),
                serde_json::Value::Bool(true),
            );
        }
    }

    let mut existing_active_keys = std::collections::BTreeSet::new();
    for row in &active_rotated {
        let key = (
            row.get("kind")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
            row.get("connector_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
            row.get("device_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
            row.get("endpoint_ref")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
            row.get("provider")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
            row.get("account_ref")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
        );
        existing_active_keys.insert(key);
    }

    for mut row in raw_orphans {
        annotate_page_assist_derived_wildcard(&mut row);
        let conn_id = row
            .get("connector_id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if !conn_id.is_empty() && active_connector_ids.contains(conn_id) {
            if let Some(obj) = row.as_object_mut() {
                obj.insert(
                    "connector_status".to_owned(),
                    serde_json::Value::String("active_rotated_pointer".to_owned()),
                );
                obj.insert(
                    "effective_at_forward".to_owned(),
                    serde_json::Value::Bool(true),
                );
            }
            let key = (
                row.get("kind")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                row.get("connector_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                row.get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                row.get("endpoint_ref")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                row.get("provider")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                row.get("account_ref")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            );
            if existing_active_keys.insert(key) {
                active_rotated.push(row);
            }
        } else {
            if let Some(obj) = row.as_object_mut() {
                obj.entry("connector_status".to_owned()).or_insert_with(|| {
                    serde_json::Value::String("stranded_inactive_connector".to_owned())
                });
                obj.entry("effective_at_forward".to_owned())
                    .or_insert_with(|| serde_json::Value::Bool(false));
            }
            stranded.push(row);
        }
    }

    let stranded_count = stranded.len();
    let active_rotated_count = active_rotated.len();
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("orphans".to_owned(), serde_json::Value::Array(stranded));
        obj.insert(
            "active_connector_rows".to_owned(),
            serde_json::Value::Array(active_rotated),
        );
        obj.insert(
            "orphan_accounting".to_owned(),
            serde_json::json!({
                "stranded_orphan_count": stranded_count,
                "active_rotated_pointer_count": active_rotated_count,
                "total_non_pointer_rows": stranded_count + active_rotated_count,
                "note": "orphans lists only rows bound to revoked or inactive connectors; active_connector_rows lists rows bound to still-active sibling connectors whose client grant pointer rotated to a newer approval"
            }),
        );
    }
    payload
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MigrateCli {
    Orphans,
    /// `orphans [list] --device-id <dev_…>`: assert the authenticated device. Edge scopes
    /// results to the authenticated owner device server-side regardless.
    OrphansForDevice {
        device_id: String,
    },
    Migrate {
        from: String,
        to: String,
        confirm: bool,
        idempotency_key: Option<String>,
        /// A previously printed plan digest. When present, `--confirm` applies
        /// that digest instead of re-planning, which is what makes an
        /// interrupted run replayable: the same key plus the same digest hits
        /// the Edge idempotency branch and returns the stored result.
        plan_digest: Option<String>,
    },
}

fn valid_connector_id(id: &str) -> bool {
    id.starts_with("conn_")
        && id.len() >= 13
        && id.len() <= 133
        && id
            .chars()
            .skip(5)
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
}

/// Parse args after `connector page-assist` for `orphans` / `migrate`.
/// Returns None if the action is neither.
pub fn parse_cli(args: &[String]) -> Option<Result<MigrateCli, String>> {
    match args.first().map(String::as_str) {
        Some("orphans") => Some(match &args[1..] {
            [] => Ok(MigrateCli::Orphans),
            [list] if list == "list" => Ok(MigrateCli::Orphans),
            [flag, id] | [_, flag, id]
                if flag == "--device-id" && (args.len() == 3 || args[1] == "list") =>
            {
                if valid_device_id(id) {
                    Ok(MigrateCli::OrphansForDevice {
                        device_id: id.clone(),
                    })
                } else {
                    Err("connector page-assist orphans: --device-id requires a valid device id (orphans_invalid_device_id)".to_owned())
                }
            }
            _ => Err("connector page-assist orphans takes no arguments (only `list`)".to_owned()),
        }),
        Some("migrate") => Some(parse_migrate(&args[1..])),
        _ => None,
    }
}

fn parse_migrate(args: &[String]) -> Result<MigrateCli, String> {
    let mut from = None;
    let mut to = None;
    let mut confirm = false;
    let mut idempotency_key: Option<String> = None;
    let mut plan_digest: Option<String> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--from" | "--to" => {
                let slot = if arg == "--from" { &mut from } else { &mut to };
                if slot.is_some() {
                    return Err(format!(
                        "connector page-assist migrate: {arg} given more than once"
                    ));
                }
                let value = iter.next().filter(|v| !v.starts_with('-')).ok_or_else(|| {
                    format!("connector page-assist migrate: {arg} requires a connector id")
                })?;
                if !valid_connector_id(value) {
                    return Err(format!(
                        "connector page-assist migrate: {arg} requires a valid connector id"
                    ));
                }
                *slot = Some(value.clone());
            }
            "--idempotency-key" if idempotency_key.is_none() => {
                let value = iter.next().filter(|v| !v.starts_with('-')).ok_or_else(|| {
                    "connector page-assist migrate: --idempotency-key requires a value".to_owned()
                })?;
                if !valid_idempotency_key(value) {
                    return Err(
                        "connector page-assist migrate: --idempotency-key requires 16-64 chars of A-Za-z0-9_-"
                            .to_owned(),
                    );
                }
                idempotency_key = Some(value.clone());
            }
            "--plan-digest" if plan_digest.is_none() => {
                let value = iter.next().filter(|v| !v.starts_with('-')).ok_or_else(|| {
                    "connector page-assist migrate: --plan-digest requires a value".to_owned()
                })?;
                if !valid_plan_digest(value) {
                    return Err(
                        "connector page-assist migrate: --plan-digest requires 64 lowercase hex chars"
                            .to_owned(),
                    );
                }
                plan_digest = Some(value.clone());
            }
            "--confirm" if !confirm => confirm = true,
            other => {
                return Err(format!(
                    "connector page-assist migrate: unexpected argument '{other}'"
                ));
            }
        }
    }
    let from = from
        .ok_or_else(|| "connector page-assist migrate requires --from <connector-id>".to_owned())?;
    let to =
        to.ok_or_else(|| "connector page-assist migrate requires --to <connector-id>".to_owned())?;
    if from == to {
        return Err("connector page-assist migrate: --from and --to must differ".to_owned());
    }
    if plan_digest.is_some() && !confirm {
        // A digest only matters for the write path; accepting it in a dry run
        // would silently ignore it.
        return Err("connector page-assist migrate: --plan-digest requires --confirm".to_owned());
    }
    Ok(MigrateCli::Migrate {
        from,
        to,
        confirm,
        idempotency_key,
        plan_digest,
    })
}

/// #630 §7.3: client idempotency key charset/length, same rule as the Edge DO.
pub fn valid_idempotency_key(key: &str) -> bool {
    (16..=64).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Plan digest charset: 64 lowercase hex chars (same rule as the Edge DO).
pub fn valid_plan_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b.is_ascii_lowercase() && b.is_ascii_hexdigit()))
}

/// Canonical device id: `dev_` + 26-char Crockford ULID (same rule as the Edge DO).
pub fn valid_device_id(id: &str) -> bool {
    id.strip_prefix("dev_").is_some_and(|ulid| {
        ulid.len() == 26
            && ulid.bytes().all(|b| {
                b.is_ascii_digit()
                    || (b.is_ascii_alphabetic()
                        && !matches!(b.to_ascii_uppercase(), b'I' | b'L' | b'O' | b'U'))
            })
    })
}

/// Orphans list body, optionally filtered by device id. Fails closed on an invalid id.
pub fn orphans_list_body(device_id: Option<&str>) -> Result<serde_json::Value, String> {
    match device_id {
        None => Ok(serde_json::json!({ "action": "list" })),
        Some(id) if valid_device_id(id) => {
            Ok(serde_json::json!({ "action": "list", "device_id": id }))
        }
        Some(_) => Err(
            "connector page-assist orphans: invalid device id (orphans_invalid_device_id)"
                .to_owned(),
        ),
    }
}

/// Request body for the read-only Edge route `/connectors/page-assist/orphans`.
/// Fails closed unless both selectors are absent (list) or both present (plan).
pub fn orphans_request_body(
    from: Option<&str>,
    to: Option<&str>,
) -> Result<serde_json::Value, String> {
    match (from, to) {
        (None, None) => Ok(serde_json::json!({ "action": "list" })),
        (Some(from), Some(to))
            if valid_connector_id(from) && valid_connector_id(to) && from != to =>
        {
            Ok(serde_json::json!({ "action": "plan", "from": from, "to": to }))
        }
        (None, Some(_)) => {
            Err("connector page-assist migrate requires --from <connector-id>".to_owned())
        }
        (Some(_), None) => {
            Err("connector page-assist migrate requires --to <connector-id>".to_owned())
        }
        _ => {
            Err("connector page-assist migrate requires distinct valid --from and --to".to_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "conn_old000000001";
    const OLD2: &str = "conn_old000000002";
    const NEW: &str = "conn_new000000001";

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn orphans_request_body_is_read_only_and_fails_closed() {
        assert_eq!(
            orphans_request_body(None, None).unwrap(),
            serde_json::json!({"action": "list"})
        );
        // #630 review: the dry-run body never carries a client device_id — the
        // Edge injects the authenticated registry device server-side.
        let plan_body = orphans_request_body(Some(OLD), Some(NEW)).unwrap();
        assert_eq!(
            plan_body,
            serde_json::json!({"action": "plan", "from": OLD, "to": NEW})
        );
        assert!(plan_body.get("device_id").is_none());
        assert!(orphans_request_body(Some(OLD), None).is_err());
        assert!(orphans_request_body(None, Some(NEW)).is_err());
        assert!(orphans_request_body(Some(NEW), Some(NEW)).is_err());
        assert!(orphans_request_body(Some("bogus"), Some(NEW)).is_err());
    }

    #[test]
    fn orphans_device_filter_parses_and_fails_closed() {
        const DEV: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        assert_eq!(
            parse_cli(&s(&["orphans", "--device-id", DEV])),
            Some(Ok(MigrateCli::OrphansForDevice {
                device_id: DEV.into()
            }))
        );
        assert_eq!(
            parse_cli(&s(&["orphans", "list", "--device-id", DEV])),
            Some(Ok(MigrateCli::OrphansForDevice {
                device_id: DEV.into()
            }))
        );
        for bad in [
            vec!["orphans", "--device-id"],
            vec!["orphans", "--device-id", "dev_short"],
            vec!["orphans", "--device-id", "dev_01ARZ3NDEKTSV4RRFFQ69G5FAI"],
            vec!["orphans", "--device-id", "-x"],
            vec!["orphans", "x", "--device-id", DEV],
            vec!["orphans", "--device-id", DEV, "extra"],
        ] {
            assert!(matches!(parse_cli(&s(&bad)), Some(Err(_))), "{bad:?}");
        }
        assert_eq!(
            orphans_list_body(Some(DEV)).unwrap(),
            serde_json::json!({"action": "list", "device_id": DEV})
        );
        assert_eq!(
            orphans_list_body(None).unwrap(),
            serde_json::json!({"action": "list"})
        );
        assert!(orphans_list_body(Some("bogus")).is_err());
    }

    #[test]
    fn cli_parse_orphans_and_migrate() {
        assert_eq!(parse_cli(&s(&["orphans"])), Some(Ok(MigrateCli::Orphans)));
        assert_eq!(
            parse_cli(&s(&["orphans", "list"])),
            Some(Ok(MigrateCli::Orphans))
        );
        assert!(matches!(parse_cli(&s(&["orphans", "x"])), Some(Err(_))));
        assert_eq!(parse_cli(&s(&["allow"])), None);
        assert_eq!(
            parse_cli(&s(&["migrate", "--from", OLD, "--to", NEW])),
            Some(Ok(MigrateCli::Migrate {
                from: OLD.into(),
                to: NEW.into(),
                confirm: false,
                idempotency_key: None,
                plan_digest: None,
            }))
        );
        assert_eq!(
            parse_cli(&s(&[
                "migrate",
                "--from",
                OLD,
                "--to",
                NEW,
                "--idempotency-key",
                "rust-key-00000001",
                "--confirm"
            ])),
            Some(Ok(MigrateCli::Migrate {
                from: OLD.into(),
                to: NEW.into(),
                confirm: true,
                idempotency_key: Some("rust-key-00000001".into()),
                plan_digest: None,
            }))
        );
    }

    #[test]
    fn cli_migrate_accepts_a_plan_digest_for_replay() {
        let digest = "a".repeat(64);
        assert_eq!(
            parse_cli(&s(&[
                "migrate",
                "--from",
                OLD,
                "--to",
                NEW,
                "--idempotency-key",
                "rust-key-00000001",
                "--plan-digest",
                &digest,
                "--confirm"
            ])),
            Some(Ok(MigrateCli::Migrate {
                from: OLD.into(),
                to: NEW.into(),
                confirm: true,
                idempotency_key: Some("rust-key-00000001".into()),
                plan_digest: Some(digest.clone()),
            }))
        );
        // A digest without --confirm, a malformed digest, and a repeated flag
        // all fail closed.
        for bad in [
            vec![
                "migrate",
                "--from",
                OLD,
                "--to",
                NEW,
                "--plan-digest",
                &digest,
            ],
            vec![
                "migrate",
                "--from",
                OLD,
                "--to",
                NEW,
                "--plan-digest",
                "abc",
                "--confirm",
            ],
            vec![
                "migrate",
                "--from",
                OLD,
                "--to",
                NEW,
                "--plan-digest",
                &digest,
                "--plan-digest",
                &digest,
                "--confirm",
            ],
        ] {
            assert!(matches!(parse_cli(&s(&bad)), Some(Err(_))), "{bad:?}");
        }
    }

    #[test]
    fn cli_migrate_missing_or_ambiguous_selectors_fail() {
        for args in [
            vec!["migrate"],
            vec!["migrate", "--from", OLD],
            vec!["migrate", "--to", NEW],
            vec!["migrate", "--from", "--to", NEW],
            vec!["migrate", "--from", OLD, "--from", OLD2, "--to", NEW],
            vec!["migrate", "--from", OLD, "--to", OLD],
            vec!["migrate", "--from", "bogus", "--to", NEW],
            vec![
                "migrate",
                "--from",
                OLD,
                "--to",
                NEW,
                "--confirm",
                "--confirm",
            ],
            vec!["migrate", "--from", OLD, "--to", NEW, "extra"],
        ] {
            assert!(matches!(parse_cli(&s(&args)), Some(Err(_))), "{args:?}");
        }
    }

    /// Snapshot (design §1 (g)): provider-facing `caller_grant_missing` body
    /// in mcp.rs must stay byte-identical.
    #[test]
    fn caller_grant_missing_body_snapshot() {
        let src = include_str!("mcp.rs");
        assert!(src.contains(
            r#"return json!({"ok": false, "code": "caller_grant_missing", "retryable": false});"#
        ));
        let body =
            serde_json::json!({"ok": false, "code": "caller_grant_missing", "retryable": false});
        assert_eq!(
            serde_json::to_string(&body).unwrap(),
            r#"{"code":"caller_grant_missing","ok":false,"retryable":false}"#
        );
    }

    #[test]
    fn reconcile_orphan_list_response_separates_active_sibling_rows_and_discloses_derived_wildcard()
    {
        let raw = serde_json::json!({
            "ok": true,
            "orphans": [
                {
                    "kind": "page_assist",
                    "client_id": "https://chatgpt.com/oauth/client.json",
                    "current_connector_id": NEW,
                    "connector_id": OLD,
                    "grant_generation": 1,
                    "device_id": "dev_01M1BDHFE8TJ2PZGQAAG4T1A3V",
                    "endpoint_ref": "ep_1"
                },
                {
                    "kind": "page_assist",
                    "client_id": "https://chatgpt.com/oauth/client.json",
                    "current_connector_id": NEW,
                    "connector_id": OLD2,
                    "grant_generation": 2,
                    "device_id": "dev_01M1BDHFE8TJ2PZGQAAG4T1A3V",
                    "endpoint_ref": "ep_2"
                }
            ],
            "invalid_records": 0
        });
        let active = std::collections::BTreeSet::from([NEW.to_owned(), OLD2.to_owned()]);
        let reconciled = reconcile_orphan_list_response(raw, &active);
        let orphans = reconciled["orphans"].as_array().unwrap();
        let active_rows = reconciled["active_connector_rows"].as_array().unwrap();
        assert_eq!(orphans.len(), 1);
        assert_eq!(orphans[0]["connector_id"], OLD);
        assert_eq!(
            orphans[0]["connector_status"],
            "stranded_inactive_connector"
        );
        assert_eq!(orphans[0]["derived_webchat_control"]["provider"], "*");
        assert_eq!(active_rows.len(), 1);
        assert_eq!(active_rows[0]["connector_id"], OLD2);
        assert_eq!(active_rows[0]["connector_status"], "active_rotated_pointer");
        assert_eq!(active_rows[0]["effective_at_forward"], true);
        assert_eq!(active_rows[0]["derived_webchat_control"]["provider"], "*");
        assert_eq!(reconciled["orphan_accounting"]["stranded_orphan_count"], 1);
        assert_eq!(
            reconciled["orphan_accounting"]["active_rotated_pointer_count"],
            1
        );
        assert_eq!(reconciled["orphan_accounting"]["total_non_pointer_rows"], 2);
    }
}
