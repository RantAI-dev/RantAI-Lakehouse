//! HTTP-level integration tests for the Tier 1 (T1.1-T1.3) operations
//! tools' `WriteHigh` members: `delete_connector`, `delete_alert_rule`,
//! `pause_pipeline`, `cancel_pipeline_run`. Each must create a pending
//! `approval_item` (via `POST /api/ai/tool`) instead of executing —
//! exactly like `delete_chart` in `tests/agents_approval.rs`, which this
//! file follows the style of.
//!
//! These deliberately do NOT re-prove the full approve/execute round trip
//! (`agents_approval.rs` already proves that generically, for any
//! `WriteHigh` tool, via `delete_chart`) — they prove the ONE thing that
//! is specific to each of these four tools: that they are wired up as
//! `WriteHigh` at all, so a copilot call never deletes a connector/alert
//! rule or pauses/cancels a pipeline without a human approval in between.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use common::{
    TestApp, create_principal_with_permissions, in_the_catalog_tenant,
    session_cookie_for_seeded_user, session_cookie_for_user, spin_up,
};

const MERIDIAN_GROUP: &str = "11111111-1111-4111-8111-000000000001";
const MERIDIAN_RETAIL: &str = "11111111-1111-4111-8111-000000000002";
/// The answer to a connector name or id that matches no connector the caller
/// may reach (`AI-16`). It is the same for an unknown name and for another
/// tenant's connector, so it says nothing about which connectors exist.
const NO_CONNECTOR: &str = "No connector has that id or name; call list_connectors to see yours.";

async fn post(
    app: &axum::Router,
    uri: &str,
    cookie: &str,
    body: Value,
) -> axum::http::Response<Body> {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .header("cookie", cookie)
                .body(Body::from(
                    serde_json::to_vec(&body).expect("serialize body"),
                ))
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright")
}

async fn json_body(resp: axum::http::Response<Body>) -> Value {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read response body");
    serde_json::from_slice(&bytes).expect("valid JSON body")
}

/// Calls `POST /api/ai/tool` for `tool`/`args` as Fajar (Platform Admin:
/// `*:*`, so every tool's own permission is held) in build mode, and
/// asserts it produced a pending approval rather than executing —
/// returning the response body for any further, tool-specific assertion.
async fn assert_creates_pending_approval(
    router: &axum::Router,
    pool: &sqlx::PgPool,
    tool: &str,
    args: Value,
) -> Value {
    let cookie = session_cookie_for_seeded_user(pool, "fajar@meridian.example").await;
    let resp = post(
        router,
        "/api/ai/tool",
        &cookie,
        json!({ "tool": tool, "args": args, "mode": "build" }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "{tool}");
    let body = json_body(resp).await;
    assert_eq!(
        body["outcome"], "needs_approval",
        "{tool} must create a pending approval, not execute: {body}"
    );
    assert_eq!(body["result"]["needs_approval"], json!(true), "{tool}");
    assert!(
        body["result"]["approval_id"].as_str().is_some(),
        "{tool} must return an approval_id: {body}"
    );
    body
}

#[tokio::test]
async fn delete_connector_creates_a_pending_approval_and_does_not_delete() {
    let TestApp { router, pool } = spin_up().await;
    // A real connector row, so "still present after the call" is a
    // meaningful assertion rather than vacuously true.
    sqlx::query(
        "INSERT INTO connector (id, tenant_id, \
         name, type, direction, health, environment, tenant, host, \
         secret_ref, residency, capabilities, owner) VALUES \
         ('conn-t1', '11111111-1111-4111-8111-000000000001', \
         'Test Connector', 'PostgreSQL', 'source', 'healthy', 'production', \
         'Meridian', 'db:5432', 'env:PW', '', '{}', 'ops@meridian.example')",
    )
    .execute(&pool)
    .await
    .expect("seed a connector row");

    assert_creates_pending_approval(
        &router,
        &pool,
        "delete_connector",
        json!({ "id": "conn-t1" }),
    )
    .await;

    let (still_there,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM connector WHERE id = 'conn-t1'")
            .fetch_one(&pool)
            .await
            .expect("count connector rows");
    assert_eq!(
        still_there, 1,
        "delete_connector must not have executed yet"
    );
}

#[tokio::test]
async fn delete_alert_rule_creates_a_pending_approval() {
    let TestApp { router, pool } = spin_up().await;
    assert_creates_pending_approval(
        &router,
        &pool,
        "delete_alert_rule",
        json!({ "id": "al-t1" }),
    )
    .await;
}

#[tokio::test]
async fn pause_pipeline_creates_a_pending_approval() {
    let TestApp { router, pool } = spin_up().await;
    assert_creates_pending_approval(&router, &pool, "pause_pipeline", json!({ "id": "pl-t1" }))
        .await;
}

#[tokio::test]
async fn cancel_pipeline_run_creates_a_pending_approval() {
    let TestApp { router, pool } = spin_up().await;
    assert_creates_pending_approval(
        &router,
        &pool,
        "cancel_pipeline_run",
        json!({ "runId": "run-t1" }),
    )
    .await;
}

/// Calls `POST /api/ai/tool` for `tool`/`args` as the cookie holder in build
/// mode and returns the body, whatever the outcome.
async fn call_tool(router: &axum::Router, cookie: &str, tool: &str, args: Value) -> Value {
    let resp = post(
        router,
        "/api/ai/tool",
        cookie,
        json!({ "tool": tool, "args": args, "mode": "build" }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "{tool}");
    json_body(resp).await
}

async fn approval_count(pool: &sqlx::PgPool) -> i64 {
    let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM approval_item")
        .fetch_one(pool)
        .await
        .expect("count approval rows");
    count
}

async fn connector_rows(pool: &sqlx::PgPool, id: &str) -> i64 {
    let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM connector WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("count connector rows");
    count
}

/// Inserts one connector row named `name` in the tenant `tenant_id`. The row
/// is a batch `sql` connector, not a CDC one, so deleting it does not need a
/// replication slot to be dropped (the columns follow the SEC-86 fixture in
/// `agents_tenant.rs`).
async fn seed_connector(pool: &sqlx::PgPool, id: &str, name: &str, tenant_id: &str) {
    sqlx::query(
        "INSERT INTO connector (id, tenant_id, name, type, direction, host, secret_ref, \
         environment, tenant, adapter, ingest_mode, dial) VALUES \
         ($1, $2::uuid, $3, 'PostgreSQL', 'source', 'unused', 'env:CONNECTOR_PG_PASSWORD', \
         'production', 'meridian', 'sql', 'batch', \
         '{\"driver\":\"postgres\",\"host\":\"127.0.0.1\",\"port\":5432,\"database\":\"d\",\"user\":\"u\"}'::jsonb)",
    )
    .bind(id)
    .bind(tenant_id)
    .bind(name)
    .execute(pool)
    .await
    .expect("seed a connector row");
}

/// AI-16: a name given for a connector resolves to its id before the approval
/// is written. The approval's resource and evidence name the real connector,
/// and approving it deletes that connector.
#[tokio::test]
async fn delete_connector_by_name_stores_the_real_id_in_the_approval_and_approving_deletes_it() {
    let TestApp { router, pool } = spin_up().await;
    seed_connector(&pool, "conn-zz-named", "zz-named", MERIDIAN_GROUP).await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;

    let body = call_tool(
        &router,
        &cookie,
        "delete_connector",
        json!({ "id": "zz-named" }),
    )
    .await;
    assert_eq!(body["outcome"], "needs_approval", "{body}");
    let approval_id = body["result"]["approval_id"]
        .as_str()
        .expect("approval_id present")
        .to_owned();

    let approval = lakehouse_store::agents::list_approvals(&pool, None)
        .await
        .expect("list approvals")
        .into_iter()
        .find(|item| item.id == approval_id)
        .expect("the approval exists");
    assert_eq!(approval.resource.as_deref(), Some("conn-zz-named"));
    let evidence = approval.evidence.unwrap_or_default().join("\n");
    assert!(evidence.contains("conn-zz-named"), "{evidence}");
    assert!(!evidence.contains("\"zz-named\""), "{evidence}");

    let approver =
        create_principal_with_permissions(&pool, "connector:manage, agent:approve").await;
    in_the_catalog_tenant(&pool, approver).await;
    let approver_cookie = session_cookie_for_user(&pool, approver).await;
    let resp = post(
        &router,
        &format!("/api/agents/approvals/{approval_id}/decide"),
        &approver_cookie,
        json!({ "decision": "approved" }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let decided = json_body(resp).await;
    assert_eq!(decided["executed"], json!(true), "{decided}");
    assert!(decided["result"].get("error").is_none(), "{decided}");
    assert_eq!(
        connector_rows(&pool, "conn-zz-named").await,
        0,
        "approving the request must delete the named connector"
    );
}

/// AI-16: an unknown name creates no approval, and the answer names no
/// connector.
#[tokio::test]
async fn delete_connector_with_an_unknown_name_creates_no_approval() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let before = approval_count(&pool).await;

    let body = call_tool(
        &router,
        &cookie,
        "delete_connector",
        json!({ "id": "zz-no-such-connector" }),
    )
    .await;
    assert_eq!(body["outcome"], "failed", "{body}");
    assert_eq!(body["result"]["error"], NO_CONNECTOR, "{body}");
    assert_eq!(approval_count(&pool).await, before);
}

/// AI-16: a connector of another tenant is not found by its name. The answer
/// is the one an unknown name gets, and no approval is made.
#[tokio::test]
async fn delete_connector_by_the_name_of_another_tenants_connector_creates_no_approval() {
    let TestApp { router, pool } = spin_up().await;
    seed_connector(&pool, "conn-zz-retail", "zz-retail", MERIDIAN_RETAIL).await;
    // Only the Meridian Group tenant: the Retail connector is out of reach.
    // `assistant:use` is the permission `POST /api/ai/tool` requires.
    let user =
        create_principal_with_permissions(&pool, "assistant:use, connector:manage, agent:approve")
            .await;
    in_the_catalog_tenant(&pool, user).await;
    let cookie = session_cookie_for_user(&pool, user).await;
    let before = approval_count(&pool).await;

    let body = call_tool(
        &router,
        &cookie,
        "delete_connector",
        json!({ "id": "zz-retail" }),
    )
    .await;
    assert_eq!(body["outcome"], "failed", "{body}");
    assert_eq!(body["result"]["error"], NO_CONNECTOR, "{body}");
    assert_eq!(approval_count(&pool).await, before);
    assert_eq!(connector_rows(&pool, "conn-zz-retail").await, 1);
}

/// AI-16, after `0164_connector_name_unique_ignoring_case.sql`: the store
/// can no longer hold two connectors whose names differ only in case — the
/// create and rename routes refuse them (see
/// `connector_name_conflicts.rs`), and the migration renamed any pair an
/// older database still had. A name that differs from one connector's name
/// only in case therefore resolves to that one connector, and the approval
/// names the real row.
#[tokio::test]
async fn a_name_that_differs_only_in_case_resolves_to_its_one_connector_and_creates_the_approval() {
    let TestApp { router, pool } = spin_up().await;
    seed_connector(&pool, "conn-zz-dup-lower", "zz-dup", MERIDIAN_GROUP).await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;

    let body = call_tool(
        &router,
        &cookie,
        "delete_connector",
        json!({ "id": "ZZ-DUP" }),
    )
    .await;
    assert_eq!(body["outcome"], "needs_approval", "{body}");
    let approval_id = body["result"]["approval_id"]
        .as_str()
        .expect("approval_id present")
        .to_owned();
    let approval = lakehouse_store::agents::list_approvals(&pool, None)
        .await
        .expect("list approvals")
        .into_iter()
        .find(|item| item.id == approval_id)
        .expect("the approval exists");
    assert_eq!(approval.resource.as_deref(), Some("conn-zz-dup-lower"));
    assert_eq!(connector_rows(&pool, "conn-zz-dup-lower").await, 1);
}

/// AI-16: a real connector id still creates the approval with that id, as it
/// did before the name lookup.
#[tokio::test]
async fn delete_connector_by_a_real_id_stores_that_id_in_the_approval() {
    let TestApp { router, pool } = spin_up().await;
    seed_connector(&pool, "conn-zz-real", "zz-real", MERIDIAN_GROUP).await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;

    let body = call_tool(
        &router,
        &cookie,
        "delete_connector",
        json!({ "id": "conn-zz-real" }),
    )
    .await;
    assert_eq!(body["outcome"], "needs_approval", "{body}");
    let approval_id = body["result"]["approval_id"]
        .as_str()
        .expect("approval_id present");
    let approval = lakehouse_store::agents::list_approvals(&pool, None)
        .await
        .expect("list approvals")
        .into_iter()
        .find(|item| item.id == approval_id)
        .expect("the approval exists");
    assert_eq!(approval.resource.as_deref(), Some("conn-zz-real"));
}

/// AI-16: a name given to a `WriteLow` connector tool gets a confirm card that
/// carries the real id, and an unknown name gets no card.
#[tokio::test]
async fn run_ingest_by_name_offers_a_card_with_the_real_id_and_an_unknown_name_offers_none() {
    let TestApp { router, pool } = spin_up().await;
    seed_connector(&pool, "conn-zz-card", "zz-card", MERIDIAN_GROUP).await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;

    let body = call_tool(&router, &cookie, "run_ingest", json!({ "id": "zz-card" })).await;
    assert_eq!(body["outcome"], "needs_confirmation", "{body}");
    assert_eq!(
        body["result"]["args"]["id"],
        json!("conn-zz-card"),
        "{body}"
    );

    let body = call_tool(
        &router,
        &cookie,
        "run_ingest",
        json!({ "id": "zz-no-such-connector" }),
    )
    .await;
    assert_eq!(body["outcome"], "failed", "{body}");
    assert_eq!(body["result"]["error"], NO_CONNECTOR, "{body}");
}

/// AI-16: a read tool given a connector's name answers what the same call
/// answers with its id.
#[tokio::test]
async fn read_connector_tools_given_a_name_answer_what_the_id_answers() {
    let TestApp { router, pool } = spin_up().await;
    seed_connector(&pool, "conn-zz-read", "zz-read", MERIDIAN_GROUP).await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;

    for tool in ["get_ingest_spec", "list_ingest_runs"] {
        let by_name = call_tool(&router, &cookie, tool, json!({ "id": "zz-read" })).await;
        let by_id = call_tool(&router, &cookie, tool, json!({ "id": "conn-zz-read" })).await;
        assert_eq!(by_name["result"], by_id["result"], "{tool}");
        assert!(
            !by_name.to_string().contains(NO_CONNECTOR),
            "{tool} must resolve the name: {by_name}"
        );
    }
}
