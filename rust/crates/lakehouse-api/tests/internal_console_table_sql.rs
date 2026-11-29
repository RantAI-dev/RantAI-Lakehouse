//! SEC-20 follow-up (console internal tables, finding 2026-11-28): user SQL
//! can never read the console's internal objects, through ANY user-facing SQL
//! route, and the refusal surfaces the fixed sentence with no engine call.
//!
//! The tests drive the REAL router over a per-test Postgres, with a `wiremock`
//! `ClickHouse` stand-in wired through `CH_URL` — the arrangement of
//! `tests/query_settings_rule.rs` and `tests/query_history.rs`. The server's
//! own reads of these tables (`console.chat_session`, `console.bi_board`,
//! `console.alert_rule`) go straight to `ClickHouse` in their own fixtures
//! (`ai_sessions.rs`, `dashboard_tenant_scope.rs`, `alert_targets_hidden.rs`):
//! they never call the classifier, so they keep working with this deny in
//! place, which those fixtures' own tests assert.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use lakehouse_store::queries::{RecordHistoryInput, record_history};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::{body_string_contains, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

use common::{TestApp, session_cookie_for_seeded_user, spin_up_with_env};

/// The fixed refusal, byte for byte (`policy_engine::refusal_message` for
/// `RewriteError::ConsoleInternalTable`). Kept as a literal so a change to the
/// route-facing sentence is a visible failure, not a silent drift.
const INTERNAL_REFUSAL: &str = "this table is internal to the console and cannot be queried";

/// The catalog tenant the seeded reader belongs to; `run`, `estimate` and
/// `download` scope the statement to the caller's tenant, so without this the
/// statement would be refused by the tenant gate before the classifier.
const CATALOG_TENANT: &str = "11111111-1111-4111-8111-000000000001";

/// The statement from the finding: a count of another user's conversations.
const INTERNAL_SQL: &str = "SELECT count() FROM console.chat_session";
/// An ordinary governed statement that must still reach the engine.
const ORDINARY_SQL: &str = "SELECT n FROM serving.t";

async fn spin_up_with_clickhouse(ch_uri: &str) -> TestApp {
    let mut overrides = HashMap::new();
    overrides.insert("CH_URL".to_owned(), ch_uri.to_owned());
    overrides.insert("CATALOG_TENANT_ID".to_owned(), CATALOG_TENANT.to_owned());
    spin_up_with_env(&overrides).await
}

/// Answers the rewrite's own `system.*` prefetch with an empty table and every
/// other statement with a small answer, so a governed query can complete.
async fn mount_engine(ch: &MockServer) {
    Mock::given(method("POST"))
        .and(body_string_contains("system."))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "meta": [
                {"name": "name", "type": "String"},
                {"name": "type", "type": "String"},
            ],
            "data": [],
            "rows": 0,
        })))
        .mount(ch)
        .await;
    // The download asks for the compact format; answer it the way
    // `tests/query_settings_rule.rs::mount_engine` does, so a governed re-run
    // can complete. The run uses the same format; the estimate uses the JSON
    // answer below.
    Mock::given(method("POST"))
        .and(body_string_contains(
            "FORMAT JSONCompactEachRowWithNamesAndTypes",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_string("[\"n\"]\n[\"Int64\"]\n[1]\n"))
        .mount(ch)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "meta": [{"name": "n", "type": "UInt64"}],
            "data": [{"n": 1}],
            "rows": 1,
        })))
        .mount(ch)
        .await;
}

/// The statements the engine received that were NOT the rewrite's own `system.`
/// lookups — i.e. the caller's statement. This is the counting helper of
/// `tests/query_history.rs::statements_reaching_the_engine` and
/// `tests/query_settings_rule.rs::sent_statements`: a `wiremock` server records
/// every request actually sent to `ClickHouse`, so an empty list after a
/// refusal proves the refused statement never reached the engine — the
/// rewrite's own prefetch is filtered out, not the caller's query.
async fn statements_reaching_the_engine(ch: &MockServer) -> Vec<String> {
    ch.received_requests()
        .await
        .expect("mock records requests")
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .filter(|b| !b.contains("system."))
        .collect()
}

async fn post_sql(
    router: &axum::Router,
    cookie: &str,
    uri: &str,
    sql: &str,
) -> (StatusCode, Value) {
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("cookie", cookie)
                .header("content-type", "application/json")
                .body(Body::from(json!({ "sql": sql }).to_string()))
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

/// A completed history row whose stored statement is `sql`, so the download
/// route has something to re-run through the classifier.
async fn insert_history_row(pool: &sqlx::PgPool, id: &str, sql: &str) {
    let owner: Uuid = sqlx::query_scalar("SELECT id FROM app_user WHERE email = $1")
        .bind("rina@meridian.example")
        .fetch_one(pool)
        .await
        .expect("seeded user rina@meridian.example (0002_seed_identity.sql)");
    let input = RecordHistoryInput {
        id,
        sql,
        user: &owner.to_string(),
        owner_id: Some(owner),
        status: "completed",
        duration_ms: 12,
        scanned_bytes: 34,
        cost_units: 1.0,
        workload_class: "hot-analytics",
        engine: "clickhouse",
        cache_assisted: false,
        tables_read: &[],
        message: None,
        tenant_id: None,
    };
    record_history(pool, &input)
        .await
        .expect("insert a query_history fixture row");
}

async fn download_csv(router: &axum::Router, cookie: &str, id: &str) -> (StatusCode, Value) {
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/query/run/{id}/download?format=csv"))
                .header("cookie", cookie)
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

#[tokio::test]
async fn a_run_of_an_internal_console_table_is_refused_and_no_statement_reaches_the_engine() {
    let ch = MockServer::start().await;
    mount_engine(&ch).await;
    let TestApp { router, pool } = spin_up_with_clickhouse(&ch.uri()).await;
    let cookie = session_cookie_for_seeded_user(&pool, "rina@meridian.example").await;

    let (status, body) = post_sql(&router, &cookie, "/api/query/run", INTERNAL_SQL).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], INTERNAL_REFUSAL, "{body}");
    assert!(
        statements_reaching_the_engine(&ch).await.is_empty(),
        "the classifier precedes the run: the caller's statement never reaches the engine"
    );
}

#[tokio::test]
async fn an_estimate_of_an_internal_console_table_is_refused_and_no_statement_reaches_the_engine() {
    let ch = MockServer::start().await;
    mount_engine(&ch).await;
    let TestApp { router, pool } = spin_up_with_clickhouse(&ch.uri()).await;
    let cookie = session_cookie_for_seeded_user(&pool, "rina@meridian.example").await;

    let (status, body) = post_sql(&router, &cookie, "/api/query/estimate", INTERNAL_SQL).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], INTERNAL_REFUSAL, "{body}");
    assert!(
        statements_reaching_the_engine(&ch).await.is_empty(),
        "the classifier precedes the explain: the caller's statement never reaches the engine"
    );
}

#[tokio::test]
async fn a_download_of_an_internal_console_table_is_refused_and_no_statement_reaches_the_engine() {
    let ch = MockServer::start().await;
    mount_engine(&ch).await;
    let TestApp { router, pool } = spin_up_with_clickhouse(&ch.uri()).await;
    let cookie = session_cookie_for_seeded_user(&pool, "rina@meridian.example").await;
    insert_history_row(&pool, "q-200", INTERNAL_SQL).await;

    let (status, body) = download_csv(&router, &cookie, "q-200").await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], INTERNAL_REFUSAL, "{body}");
    assert!(
        statements_reaching_the_engine(&ch).await.is_empty(),
        "the classifier precedes the re-run: the caller's statement never reaches the engine"
    );
}

#[tokio::test]
async fn an_ordinary_governed_query_still_runs_on_all_three_routes() {
    // Run: one governed statement reaches the engine.
    let ch = MockServer::start().await;
    mount_engine(&ch).await;
    let TestApp { router, pool } = spin_up_with_clickhouse(&ch.uri()).await;
    let cookie = session_cookie_for_seeded_user(&pool, "rina@meridian.example").await;

    let (status, body) = post_sql(&router, &cookie, "/api/query/run", ORDINARY_SQL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(statements_reaching_the_engine(&ch).await.len(), 1, "{body}");

    // Estimate: the governed statement is sent as an `EXPLAIN ESTIMATE`.
    let ch = MockServer::start().await;
    mount_engine(&ch).await;
    let TestApp { router, pool } = spin_up_with_clickhouse(&ch.uri()).await;
    let cookie = session_cookie_for_seeded_user(&pool, "rina@meridian.example").await;
    let (status, body) = post_sql(&router, &cookie, "/api/query/estimate", ORDINARY_SQL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(statements_reaching_the_engine(&ch).await.len(), 1, "{body}");

    // Download: a stored governed row is re-run and reaches the engine.
    let ch = MockServer::start().await;
    mount_engine(&ch).await;
    let TestApp { router, pool } = spin_up_with_clickhouse(&ch.uri()).await;
    let cookie = session_cookie_for_seeded_user(&pool, "rina@meridian.example").await;
    insert_history_row(&pool, "q-201", ORDINARY_SQL).await;
    let (status, body) = download_csv(&router, &cookie, "q-201").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(statements_reaching_the_engine(&ch).await.len(), 1, "{body}");
}
