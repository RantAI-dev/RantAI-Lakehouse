//! `BLD-17` P11/P12: the "Stop pipelines from publishing this table when this
//! check fails" switch on a quality rule.
//!
//! The switch is refused, with D6's sentence, when the rule could never decide
//! a publish: a threshold the evaluator cannot parse, or a table in Bronze
//! (nothing publishes into Bronze, so the switch would be a promise the gate
//! could not keep). Every case here is a save that must be refused before the
//! row changes — the API is the authority, not the console.
//!
//! The gate that CONSUMES the switch (`check_before_publish`) is
//! `pub(crate)` (plan T6), so its own tests are unit tests in
//! `routes/quality.rs`; this file covers the routes that set it.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::{TestApp, create_principal_with_permissions, session_cookie_for_user};
use lakehouse_store::governance::{CreateQualityRuleInput, create_quality_rule};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

/// The tenant that owns the shared catalog in these tests.
const CATALOG_TENANT: &str = "11111111-1111-4111-8111-000000000001";

/// A caller who may edit governance, inside the catalog tenant.
async fn governor(pool: &PgPool) -> String {
    let user = create_principal_with_permissions(pool, "governance:write, query:read").await;
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
        .bind(user)
        .bind(Uuid::parse_str(CATALOG_TENANT).unwrap())
        .execute(pool)
        .await
        .unwrap();
    session_cookie_for_user(pool, user).await
}

async fn send(
    router: &axum::Router,
    method: &str,
    uri: &str,
    cookie: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", cookie)
        .header("x-tenant", CATALOG_TENANT);
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    let request = builder
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .unwrap();
    let resp = router.clone().oneshot(request).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn app() -> (axum::Router, PgPool) {
    // The deployment names the tenant that owns the shared catalog: every
    // governance route refuses a non-admin caller otherwise, and the refusal
    // under test has to be the field's, not that gate's.
    let mut overrides = std::collections::HashMap::new();
    overrides.insert("CATALOG_TENANT_ID".to_owned(), CATALOG_TENANT.to_owned());
    let TestApp { router, pool } = common::spin_up_with_env(&overrides).await;
    (router, pool)
}

fn rule_body(name: &str, asset: &str, threshold: &str, blocks_publish: bool) -> Value {
    json!({
        "name": name,
        "asset": asset,
        "dimension": "completeness",
        "threshold": threshold,
        "severity": "high",
        "blocksPublish": blocks_publish,
    })
}

/// P12/D6 on create and on update: a threshold the evaluator cannot read can
/// never be the switch, and turning it on is refused with the fixed sentence
/// (nothing is written).
#[tokio::test]
async fn marking_a_rule_with_an_unreadable_threshold_as_blocking_is_refused() {
    let (router, pool) = app().await;
    let cookie = governor(&pool).await;

    let (status, refused) = send(
        &router,
        "POST",
        "/api/governance/quality",
        &cookie,
        Some(rule_body(
            "unreadable_blocker",
            "silver.orders",
            ">= 95%",
            true,
        )),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(
        refused["error"],
        "only a check with a threshold the evaluator can read can stop a pipeline from publishing"
    );
    let stored_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*)::bigint FROM quality_rule WHERE name = $1")
            .bind("unreadable_blocker")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored_count, 0, "the refused create writes nothing");

    // The same on an edit: a stored blocking rule whose threshold is rewritten
    // to one the evaluator cannot read is refused, and its threshold stays.
    let stored = create_quality_rule(
        &pool,
        &CreateQualityRuleInput {
            blocks_publish: true,
            name: "unreadable_edit".to_owned(),
            asset: "silver.orders".to_owned(),
            dimension: "completeness".to_owned(),
            threshold: "rows >= 1".to_owned(),
            severity: "high".to_owned(),
        },
    )
    .await
    .unwrap();
    let (status, refused) = send(
        &router,
        "PUT",
        &format!("/api/governance/quality/{}", stored.id),
        &cookie,
        Some(rule_body(
            "unreadable_edit",
            "silver.orders",
            ">= 95%",
            true,
        )),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(
        refused["error"],
        "only a check with a threshold the evaluator can read can stop a pipeline from publishing"
    );
    let threshold: String =
        sqlx::query_scalar("SELECT threshold FROM quality_rule WHERE name = $1")
            .bind("unreadable_edit")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(threshold, "rows >= 1");
}

/// P12/D6: a Bronze table's rule cannot block a publish — nothing publishes
/// into Bronze, so the switch would never run.
#[tokio::test]
async fn marking_a_bronze_rule_as_blocking_is_refused() {
    let (router, pool) = app().await;
    let cookie = governor(&pool).await;

    let (status, refused) = send(
        &router,
        "POST",
        "/api/governance/quality",
        &cookie,
        Some(rule_body(
            "bronze_blocker",
            "bronze.orders",
            "rows >= 1",
            true,
        )),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(
        refused["error"],
        "a Bronze table's rule cannot stop a pipeline from publishing"
    );
    let stored_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*)::bigint FROM quality_rule WHERE name = $1")
            .bind("bronze_blocker")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored_count, 0, "the refused create writes nothing");
}
