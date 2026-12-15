//! Thin wrapper over [`lakehouse_store::audit`] for the copilot's own audit
//! trail (T0.3/T0.4 of the copilot-operations-handover plan): exactly one
//! `audit_event` row per gate decision or executed tool call, written from
//! both the chat loop ([`super::chat`]) and `POST /api/ai/tool`
//! ([`super::tool_call`]).
//!
//! # Redaction is mandatory, and lives here
//!
//! [`lakehouse_store::audit::insert`] writes `args` verbatim — by design,
//! it has no idea which tool it's auditing or what a given argument means.
//! [`redact`] is this module's answer to plan invariant 5 ("never store
//! `secretRef` values, never store SQL result rows"): every call to
//! [`record`] redacts `args` before they ever reach [`NewAuditEvent`]. See
//! [`redact`]'s own doc comment for the exact rules.
//!
//! # Never breaks the caller
//!
//! [`record`] returns `()`, not a `Result` — a failed audit write (no
//! Postgres configured, a transient database error, ...) is logged and
//! swallowed, never propagated. An audit sink that could break the chat
//! loop or `/api/ai/tool` on its own failure would make governance the
//! copilot's single point of failure, which is worse than an occasional
//! missing audit row.

use lakehouse_auth::Principal;
use lakehouse_store::PgPool;
use lakehouse_store::audit::{self, NewAuditEvent};
use serde_json::{Map, Value};

/// Object keys that look like they hold a credential, matched
/// case-insensitively as a substring of the key name — so `secretRef`,
/// `apiKey`, `accessToken`, and a bare `password` are all caught by one of
/// these four needles.
const SECRET_KEY_NEEDLES: [&str; 4] = ["secret", "password", "token", "key"];

/// Longest string value kept verbatim in an audited `args` payload; any
/// longer string is truncated to this many characters with a
/// `"…[truncated]"` marker appended. This is what keeps something
/// SQL-result-shaped (or just a very long free-text argument) from
/// bloating `audit_event.args` — it has no idea what a "SQL result row"
/// looks like, so it treats every over-long string the same way.
pub(crate) const MAX_STRING_LEN: usize = 500;

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SECRET_KEY_NEEDLES
        .iter()
        .any(|needle| lower.contains(needle))
}

pub(crate) fn truncate_string(s: &str) -> Value {
    if s.chars().count() > MAX_STRING_LEN {
        let truncated: String = s.chars().take(MAX_STRING_LEN).collect();
        Value::String(format!("{truncated}…[truncated]"))
    } else {
        Value::String(s.to_owned())
    }
}

/// Redacts a tool call's `args` before they are stored in `audit_event`,
/// recursively:
///
/// 1. Any object key that [`is_secret_key`] matches has its value replaced
///    with the literal string `"[redacted]"` — regardless of that value's
///    own shape (a string, a nested object, ...), since the point is "this
///    key's VALUE must never be legible in the audit log", not "this key's
///    value happens to be a plain string today".
/// 2. Any other string value longer than [`MAX_STRING_LEN`] characters is
///    truncated (see [`truncate_string`]).
/// 3. Arrays and non-secret object values are redacted element-by-element/
///    field-by-field. Numbers, bools, and `null` pass through unchanged.
///
/// This function only ever sees a tool call's INPUT `args` — callers of
/// [`record`] must never pass a tool's RESULT through this path (plan
/// invariant 5's "never store SQL result rows" half is enforced simply by
/// never handing a result to this function at all, not by trying to
/// recognise a "result-shaped" value here).
#[must_use]
pub fn redact(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (key, val) in map {
                if is_secret_key(key) {
                    out.insert(key.clone(), Value::String("[redacted]".to_owned()));
                } else {
                    out.insert(key.clone(), redact(val));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact).collect()),
        Value::String(s) => truncate_string(s),
        other => other.clone(),
    }
}

/// Best-effort `(resource_kind, resource_id)` for a tool call, so
/// `audit_event` can be queried by "what did this touch" — derived from
/// the call's args and, when the tool just created something server-side
/// (e.g. `create_chart`'s generated id), its result. `(None, None)` for a
/// tool with no single targeted resource (`run_sql`, every `list_*`, ...).
///
/// Only ever reads `result["id"]`/`result["runId"]` — small, known-shape
/// identifiers a tool always includes on success, never the bulk of the
/// result (e.g. `run_sql`'s `rows`) — so this stays compatible with
/// invariant 5 even though it is handed the result, unlike [`redact`].
#[must_use]
pub fn resource_for(
    tool_name: &str,
    args: &Map<String, Value>,
    result: &Value,
) -> (Option<&'static str>, Option<String>) {
    let str_field = |key: &str| -> Option<String> {
        result
            .get(key)
            .and_then(Value::as_str)
            .or_else(|| args.get(key).and_then(Value::as_str))
            .map(str::to_owned)
    };
    match tool_name {
        "create_chart" | "update_chart" | "delete_chart" | "move_chart" => {
            (Some("chart"), str_field("id"))
        }
        // AI-1 / AI-2 / AI-20 (plan 20): the rest target a board,
        // recorded under the board the tool actually changed. The arg
        // key is split per tool rather than "prefer `id`, fall back to
        // `board`" because the tool reads exactly one of them: a model
        // that sent both keys would otherwise have the tool change
        // `board` while this row recorded `id`, putting a false board
        // in the trail for a real write. `str_field` looks at the
        // result first, so an id the handler returned still wins.
        "create_board" | "rename_board" | "delete_board" => (Some("board"), str_field("id")),
        // The tab tools change a board: the audit names the board, not the tab.
        "create_tab"
        | "rename_tab"
        | "move_charts_to_tab"
        | "move_tab"
        | "delete_tab"
        | "arrange_board"
        | "save_board_filters"
        | "set_board_view_filters"
        | "set_dashboard_theme"
        // AI-11: the sharing tools act on a dashboard, recorded under the
        // board the call named (the link's own token is never a resource).
        | "create_public_link"
        | "revoke_public_link"
        | "list_dashboard_access"
        // AI-21: the undo takes back a board's content, recorded under the board it named.
        | "undo_last_change" => (Some("board"), str_field("board")),
        // The look tools (`BI-17` part A) read `chart` and `board`, not `id`
        // (merge of main into phase 3: the table was main's, written before
        // they existed).
        "format_chart" => (Some("chart"), str_field("chart")),
        // `set_cache_rule` (`BI-4` part B) names a chart or a board, one of the two.
        "set_cache_rule" => match str_field("chart") {
            Some(chart) => (Some("chart"), Some(chart)),
            None => (Some("board"), str_field("board")),
        },
        "create_calculated_field" | "update_calculated_field" | "delete_calculated_field" => {
            (Some("calculated_field"), str_field("id"))
        }
        "create_metric" | "update_metric" | "delete_metric" => (Some("metric"), str_field("id")),
        "trigger_lakehouse_build" | "run_bronze_maintenance" => {
            (Some("pipeline"), str_field("runId"))
        }
        "kill_query" => (Some("workload"), str_field("id")),
        "export_gold_mart" | "get_gold_export" => (Some("gold_mart"), str_field("mart")),
        "draft_policy" => (Some("policy"), str_field("id")),
        // AI-16: a deleted connector is named by its id in the approval's resource.
        "set_ingest_spec"
        | "run_ingest"
        | "discover_source"
        | "rotate_connector_credential"
        | "delete_connector" => (
            Some("connector"),
            args.get("id").and_then(Value::as_str).map(str::to_owned),
        ),
        "create_pipeline" | "mark_pipeline_ready" => (Some("pipeline"), str_field("id")),
        "set_pipeline_target_lag" => (
            Some("pipeline"),
            result
                .get("id")
                .and_then(Value::as_str)
                .or_else(|| args.get("pipeline").and_then(Value::as_str))
                .map(str::to_owned),
        ),
        "set_table_maintenance" => (
            Some("iceberg_table"),
            match (
                args.get("namespace").and_then(Value::as_str),
                args.get("table").and_then(Value::as_str),
            ) {
                (Some(ns), Some(t)) => Some(format!("{ns}.{t}")),
                _ => None,
            },
        ),
        _ => (None, None),
    }
}

/// Builds the [`NewAuditEvent`] [`record`] writes — extracted as a pure,
/// `PgPool`-free function so `principal_kind` is unit-tested directly
/// instead of only indirectly through an async insert (WS5 item D2; mirrors
/// `routes::query::query_run_audit_event`'s "extract pure logic, unit-test
/// without a connection" pattern). `args` is [`redact`]-ed here, same as
/// before the extraction.
///
/// `principal_kind` is a genuine parameter, not hardcoded, because not
/// every caller of an `audit_event` write is the copilot: [`record`] passes
/// the literal `"copilot"` (it is only ever called from the copilot's own
/// dispatch paths, [`super::chat`]/[`super::tool_call`]), while
/// `routes::agents::decide_approval` — a console route a human calls, not
/// the copilot — passes [`Principal::kind_for_audit`] instead (WS5 item
/// D2; see that method's doc comment for the `0024_audit_event.sql` CHECK
/// it satisfies). Binding `"copilot"` unconditionally here, as this
/// function's predecessor did, recorded every human approval decision as
/// the copilot's — this extraction, plus that one non-copilot call site,
/// is the fix.
///
/// `pub(crate)` (not private) so `routes::agents::decide_approval` (a
/// sibling module, WS5 item D2) can call it directly, the same visibility
/// treatment `MAX_STRING_LEN`/`truncate_string` already got for
/// `routes::query` (WS5 item D1, AGENTS.md rule 4 — promoting beats
/// duplicating the `NewAuditEvent` literal).
#[allow(
    clippy::too_many_arguments,
    reason = "the pure half of record's flat argument list, extracted \
    unchanged (WS5 item D2) — a builder would only hide that every field \
    here is genuinely independent input, same justification as record's \
    own allow below"
)]
pub(crate) fn build_event(
    principal_kind: &str,
    principal: Option<&Principal>,
    session_id: Option<&str>,
    action: &str,
    resource_kind: Option<&str>,
    resource_id: Option<&str>,
    args: &Value,
    outcome: &str,
    detail: Option<&str>,
    run_id: Option<&str>,
    approval_id: Option<&str>,
) -> NewAuditEvent {
    NewAuditEvent {
        principal_id: principal.map(|p| p.id.uuid().to_string()),
        principal_kind: Some(principal_kind.to_owned()),
        actor_label: principal.map(|p| p.display_name.clone()),
        action: action.to_owned(),
        resource_kind: resource_kind.map(str::to_owned),
        resource_id: resource_id.map(str::to_owned),
        args: Some(redact(args)),
        outcome: outcome.to_owned(),
        detail: detail.map(str::to_owned),
        run_id: run_id.map(str::to_owned),
        approval_id: approval_id.map(str::to_owned),
        session_id: session_id.map(str::to_owned),
    }
}

/// Writes one `audit_event` row for a copilot gate decision or tool
/// execution. Every argument here maps directly onto
/// [`NewAuditEvent`]'s fields except `args`, which is [`redact`]-ed first
/// (inside [`build_event`]).
///
/// `principal_kind` is always `"copilot"` — this module is only ever
/// called from the copilot's own dispatch paths ([`super::chat`],
/// [`super::tool_call`]); a headless "digital employee" run (T3.2, not
/// this task) or a human's own action elsewhere in the console uses
/// [`build_event`] directly with a real [`Principal::kind_for_audit`]
/// instead of going through this copilot-flavored wrapper (WS5 item D2 —
/// `routes::agents::decide_approval` is the first such caller).
///
/// # Never fails visibly
///
/// See the module doc comment: on any error (including `pg: None`, i.e.
/// no Postgres configured for this deployment), this logs a `tracing::warn!`
/// and returns — never a panic, never a propagated error. Every caller in
/// the chat loop / `/api/ai/tool` must keep responding to the user even
/// when this degrades.
#[allow(
    clippy::too_many_arguments,
    reason = "one flat record of what happened; \
    a builder would only hide that every field here is genuinely independent \
    input, not add real clarity"
)]
pub async fn record(
    pg: Option<&PgPool>,
    principal: Option<&Principal>,
    session_id: Option<&str>,
    action: &str,
    resource_kind: Option<&str>,
    resource_id: Option<&str>,
    args: &Value,
    outcome: &str,
    detail: Option<&str>,
    run_id: Option<&str>,
    approval_id: Option<&str>,
) {
    let Some(pool) = pg else {
        tracing::warn!(
            action,
            outcome,
            "copilot audit: no Postgres pool configured, skipping audit_event write"
        );
        return;
    };
    let event = build_event(
        "copilot",
        principal,
        session_id,
        action,
        resource_kind,
        resource_id,
        args,
        outcome,
        detail,
        run_id,
        approval_id,
    );
    if let Err(err) = audit::insert(pool, event).await {
        tracing::warn!(
            %err,
            action,
            outcome,
            "copilot audit: failed to write audit_event; continuing without audit"
        );
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use serde_json::json;

    use super::*;

    #[test]
    fn redact_replaces_secret_shaped_keys_regardless_of_casing() {
        let input = json!({
            "secretRef": "env:DATABASE_URL",
            "password": "hunter2",
            "apiKey": "sk-abc123",
            "accessToken": "tok-xyz",
            "title": "ok to keep",
        });
        let redacted = redact(&input);
        assert_eq!(redacted["secretRef"], json!("[redacted]"));
        assert_eq!(redacted["password"], json!("[redacted]"));
        assert_eq!(redacted["apiKey"], json!("[redacted]"));
        assert_eq!(redacted["accessToken"], json!("[redacted]"));
        assert_eq!(redacted["title"], json!("ok to keep"));
    }

    #[test]
    fn redact_truncates_long_strings() {
        let long = "x".repeat(MAX_STRING_LEN + 50);
        let input = json!({ "sql": long });
        let redacted = redact(&input);
        let out = redacted["sql"].as_str().unwrap();
        assert!(out.ends_with("…[truncated]"));
        assert!(out.len() < long.len());
    }

    #[test]
    fn redact_leaves_short_strings_and_non_strings_untouched() {
        let input = json!({ "limit": 10, "flag": true, "title": "short" });
        let redacted = redact(&input);
        assert_eq!(redacted, input);
    }

    #[test]
    fn redact_recurses_into_nested_objects_and_arrays() {
        let input = json!({
            "outer": { "secretRef": "env:X", "keep": "y" },
            "list": [{ "token": "abc" }, { "keep": "z" }],
        });
        let redacted = redact(&input);
        assert_eq!(redacted["outer"]["secretRef"], json!("[redacted]"));
        assert_eq!(redacted["outer"]["keep"], json!("y"));
        assert_eq!(redacted["list"][0]["token"], json!("[redacted]"));
        assert_eq!(redacted["list"][1]["keep"], json!("z"));
    }

    #[test]
    fn resource_for_chart_tools_prefers_result_id_then_args_id() {
        let mut args = Map::new();
        args.insert("id".to_owned(), json!("from-args"));
        let result = json!({ "id": "from-result" });
        assert_eq!(
            resource_for("update_chart", &args, &result),
            (Some("chart"), Some("from-result".to_owned()))
        );
        assert_eq!(
            resource_for("update_chart", &args, &json!({})),
            (Some("chart"), Some("from-args".to_owned()))
        );
    }

    /// AI-1 / AI-2 / AI-20 (plan 20): board tools record under the board
    /// they actually changed, under the arg key each tool really reads:
    /// `id` for rename / delete, `board` for arrange / save-filters /
    /// set-view-filters. `move_chart` records the chart it moves,
    /// exactly like `update_chart`.
    #[test]
    fn resource_for_records_the_board_the_tool_actually_changed() {
        let mut id_args = Map::new();
        id_args.insert("id".to_owned(), json!("b-1"));
        assert_eq!(
            resource_for("create_board", &id_args, &json!({})),
            (Some("board"), Some("b-1".to_owned()))
        );
        assert_eq!(
            resource_for("rename_board", &id_args, &json!({})),
            (Some("board"), Some("b-1".to_owned()))
        );
        assert_eq!(
            resource_for("delete_board", &id_args, &json!({})),
            (Some("board"), Some("b-1".to_owned()))
        );

        let mut board_args = Map::new();
        board_args.insert("board".to_owned(), json!("b-2"));
        for tool in [
            "arrange_board",
            "save_board_filters",
            "set_board_view_filters",
        ] {
            assert_eq!(
                resource_for(tool, &board_args, &json!({})),
                (Some("board"), Some("b-2".to_owned())),
                "{tool} records the board it changed"
            );
        }

        let mut move_args = Map::new();
        move_args.insert("id".to_owned(), json!("c-1"));
        move_args.insert("board".to_owned(), json!("b-2"));
        assert_eq!(
            resource_for("move_chart", &move_args, &json!({})),
            (Some("chart"), Some("c-1".to_owned()))
        );
    }

    /// The board-keyed tools read `board` and nothing else, so a model that
    /// sent both keys must still leave the board it really changed in the
    /// trail. Recording `id` here would file a real write under a board
    /// nobody wrote to.
    #[test]
    fn resource_for_board_keyed_tools_ignore_a_stray_id_arg() {
        let mut both = Map::new();
        both.insert("id".to_owned(), json!("b-not-touched"));
        both.insert("board".to_owned(), json!("b-2"));
        for tool in [
            "arrange_board",
            "save_board_filters",
            "set_board_view_filters",
        ] {
            assert_eq!(
                resource_for(tool, &both, &json!({})),
                (Some("board"), Some("b-2".to_owned())),
                "{tool} must not file the write under the stray id"
            );
        }
    }

    /// The look tools name the chart or board under the arg they read
    /// (`chart`, `board`), not `id`, so a stray `id` is not recorded.
    #[test]
    fn resource_for_names_the_chart_or_board_a_look_tool_changed() {
        let mut args = Map::new();
        args.insert("chart".to_owned(), json!("c-9"));
        args.insert("board".to_owned(), json!("b-9"));
        args.insert("id".to_owned(), json!("stray"));
        assert_eq!(
            resource_for("format_chart", &args, &json!({})),
            (Some("chart"), Some("c-9".to_owned()))
        );
        assert_eq!(
            resource_for("set_dashboard_theme", &args, &json!({})),
            (Some("board"), Some("b-9".to_owned()))
        );
    }

    #[test]
    fn resource_for_unrelated_tool_is_none() {
        assert_eq!(
            resource_for("run_sql", &Map::new(), &json!({})),
            (None, None)
        );
    }

    /// The degradation invariant (T0.3/T0.4): with no Postgres pool at
    /// all, `record` must not panic — it logs and returns.
    #[tokio::test]
    async fn record_degrades_gracefully_with_no_postgres_pool() {
        record(
            None,
            None,
            None,
            "create_board",
            Some("board"),
            Some("b-1"),
            &json!({ "name": "Test" }),
            "executed",
            None,
            None,
            None,
        )
        .await;
        // Reaching this line without panicking is the assertion.
    }

    #[test]
    fn resource_for_set_pipeline_target_lag_maps_pipeline_and_id_or_arg() {
        let mut args = Map::new();
        args.insert("pipeline".to_owned(), json!("from-args"));
        let result = json!({ "id": "from-result" });
        assert_eq!(
            resource_for("set_pipeline_target_lag", &args, &result),
            (Some("pipeline"), Some("from-result".to_owned()))
        );
        assert_eq!(
            resource_for("set_pipeline_target_lag", &args, &json!({})),
            (Some("pipeline"), Some("from-args".to_owned()))
        );
    }
}
