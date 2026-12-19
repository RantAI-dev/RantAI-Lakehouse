//! BLD-1 part 1 / D3, D7, D9, D10, D12: the save path of an authored
//! pipeline.
//!
//! The route is driven through the real router against a real per-test
//! Postgres and a `wiremock` stand-in for `ClickHouse`, the harness
//! `pipeline_enforce.rs` uses — the save-time check is the same gate and the
//! same rewrite the run route applies, so the proof has to come from the same
//! place.
//!
//! What these tests decide: today's body still works and reports the new
//! shape; sending both forms is refused; a SQL step is compiled and stored;
//! a table the author may not read is refused when saved (F1) and a masked
//! column is not; an edit that changes what the pipeline reads moves the
//! author to the editor (D10, `SEC-71`) while an edit of the schedule does
//! not; a restore is held to the same rules; and another tenant's pipeline is
//! the same 404 as an unknown one.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::{
    TestApp, create_principal_with_permissions, session_cookie_for_seeded_user,
    session_cookie_for_user, spin_up_with_env,
};
use lakehouse_store::governance::{self, CreatePolicyInput};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::{body_string_contains, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The tenant that owns the shared catalog (Meridian Group, the tenant the
/// seeded identity migration gives `rina`, `fajar` and `yoga`).
const GROUP_TENANT: &str = "11111111-1111-4111-8111-000000000001";
/// Another seeded tenant (Meridian Retail, `andi`'s).
const RETAIL_TENANT: &str = "11111111-1111-4111-8111-000000000002";

async fn mount(ch: &MockServer) {
    // The column metadata the mask needs (`policy_engine`'s obligations
    // source), the same mock `pipeline_enforce.rs` mounts and for the same
    // reason: an unprovable substitution is refused rather than guessed.
    Mock::given(method("POST"))
        .and(body_string_contains("system.columns"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "meta": [
                {"name": "name", "type": "String"}, {"name": "type", "type": "String"},
                {"name": "default_kind", "type": "String"}, {"name": "default_expression", "type": "String"}
            ],
            "data": [
                {"name": "email", "type": "String", "default_kind": "", "default_expression": ""},
            ],
            "rows": 1,
        })))
        .mount(ch)
        .await;
    Mock::given(method("POST"))
        .and(body_string_contains("system.tables"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "meta": [], "data": [], "rows": 0,
        })))
        .mount(ch)
        .await;
}

async fn app() -> (axum::Router, PgPool, MockServer) {
    let ch = MockServer::builder().start().await;
    mount(&ch).await;
    let mut overrides = std::collections::HashMap::new();
    overrides.insert("CH_URL".to_owned(), ch.uri());
    overrides.insert("CATALOG_TENANT_ID".to_owned(), GROUP_TENANT.to_owned());
    let TestApp { router, pool } = spin_up_with_env(&overrides).await;
    (router, pool, ch)
}

/// A request as an in-tenant caller; `tenant` sets `X-Tenant`, so the
/// pipeline lands where the test says it does.
fn request(
    method: &str,
    uri: &str,
    cookie: &str,
    tenant: Option<&str>,
    body: Option<Value>,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", cookie);
    if let Some(tenant) = tenant {
        builder = builder.header("x-tenant", tenant);
    }
    match body {
        Some(body) => builder
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    }
}

async fn send(router: &axum::Router, request: Request<Body>) -> (StatusCode, Value) {
    let resp = router.clone().oneshot(request).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Today's body shape, which every console before this change sends.
fn legacy_body(name: &str) -> Value {
    let target_table = format!("{}_out", name.replace('-', "_"));
    json!({
        "name": name,
        "kind": "batch",
        "sourceZone": "silver",
        "sourceTable": "orders",
        "transforms": ["dedupe(id)", "select(id,total)"],
        "targetZone": "silver",
        "targetTable": target_table,
        "schedule": "manual",
    })
}

/// The new body shape: one input and one SQL step over it.
fn new_body(name: &str) -> Value {
    let target_table = format!("{}_out", name.replace('-', "_"));
    json!({
        "name": name,
        "kind": "batch",
        "inputs": [
            {"name": "orders", "zone": "silver", "table": "orders"},
            {"name": "customers", "zone": "silver", "table": "customers"},
        ],
        "steps": [
            {"name": "joined", "kind": "sql",
             "sql": "SELECT o.id, c.name FROM orders AS o LEFT JOIN customers AS c ON o.customer_id = c.id"},
        ],
        "targetZone": "silver",
        "targetTable": target_table,
        "schedule": "manual",
    })
}

/// D3: today's body still creates a pipeline, and both shapes are readable —
/// the flat fields every pre-BLD-1 caller sends, and the inputs/steps the
/// console is moving to.
#[tokio::test]
async fn today_s_body_still_creates_and_reports_both_forms() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(legacy_body("save-legacy")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();

    let (status, detail) = send(
        &router,
        request(
            "GET",
            &format!("/api/pipelines/{id}"),
            &cookie,
            Some(GROUP_TENANT),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let definition = &detail["definition"];
    assert_eq!(definition["sourceZone"], "silver");
    assert_eq!(definition["sourceTable"], "orders");
    assert_eq!(definition["transforms"][0], "dedupe(id)");
    assert_eq!(definition["inputs"][0]["name"], "orders");
    assert_eq!(definition["inputs"][0]["zone"], "silver");
    assert_eq!(definition["steps"][0]["name"], "transformed");
    assert_eq!(definition["steps"][0]["kind"], "transform");
    assert_eq!(definition["steps"][0]["transforms"][1], "select(id,total)");
}

#[tokio::test]
async fn a_body_with_both_forms_is_400() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let mut body = legacy_body("save-both");
    body["inputs"] = json!([{"name": "orders", "zone": "silver", "table": "orders"}]);
    let (status, answer) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(body),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
}

/// D1/D4/D6: a pipeline written as inputs and a SQL step is stored with both,
/// and the compiled text names the inputs as CTEs.
#[tokio::test]
async fn a_new_form_body_creates_a_sql_step_pipeline() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(new_body("save-new")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();

    let (status, detail) = send(
        &router,
        request(
            "GET",
            &format!("/api/pipelines/{id}"),
            &cookie,
            Some(GROUP_TENANT),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let definition = &detail["definition"];
    assert_eq!(definition["inputs"].as_array().unwrap().len(), 2);
    assert_eq!(definition["steps"][0]["kind"], "sql");
    // D3: a two-input pipeline is not one input and one transform step, so the
    // legacy `transforms` field is empty rather than describing half of it.
    assert_eq!(definition["transforms"], json!([]));
    assert_eq!(definition["sourceZone"], "silver");
    assert_eq!(definition["sourceTable"], "orders");
}

/// D9 (F1) + `GOV-7` + BLD-34(b) / BLD-1 AC8: a table the author may not
/// read is refused when the pipeline is SAVED, not only when it runs, with
/// the honest authoring sentence. The general `SEC-20`/`GOV-7` hidden-table
/// wording stays everywhere else (Query Studio, dashboards, embeds, alerts,
/// the orchestrator compile route), where the missing-vs-hidden ambiguity is
/// part of non-disclosure; in the builder the caller named the table itself.
///
/// A table outside the inputs is refused earlier by D6 as a 400, so the
/// GOV-7 refusal can only be about an input — which is exactly the acceptance
/// case ("add T as an input and save").
#[tokio::test]
async fn saving_a_table_the_author_may_not_read_is_422_naming_the_input() {
    let (router, pool, _ch) = app().await;
    // A person who may build pipelines and read only one table.
    let user = create_principal_with_permissions(&pool, "pipeline:write, query:read").await;
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
        .bind(user)
        .bind(Uuid::parse_str(GROUP_TENANT).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let role: Uuid = sqlx::query_scalar("SELECT role_id FROM app_user_role WHERE user_id = $1")
        .bind(user)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE role SET read_scope = 'listed' WHERE id = $1")
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_read_grant (role_id, schema_name, table_name) VALUES ($1, 'silver', 'allowed')",
    )
    .bind(role)
    .execute(&pool)
    .await
    .unwrap();
    let cookie = session_cookie_for_user(&pool, user).await;

    let body = json!({
        "name": "save-governed",
        "kind": "batch",
        "inputs": [{"name": "hidden", "zone": "silver", "table": "orders"}],
        "steps": [{"name": "copied", "kind": "sql", "sql": "SELECT id FROM hidden"}],
        "targetZone": "silver",
        "targetTable": "save_governed_out",
        "schedule": "manual",
    });
    let (status, answer) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(body),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(
        answer["error"],
        json!("inputs[0]: you may not read this table; ask an administrator for read access"),
        "the refusal must name the input at fault with the honest sentence: {answer}"
    );
}

/// D9: a column the author's role has masked is not a refusal — the run
/// masks it, so the pipeline is allowed to be saved.
#[tokio::test]
async fn a_masked_column_passes_the_save() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "yoga@meridian.example").await;
    governance::create_policy(
        &pool,
        &CreatePolicyInput {
            name: "save-mask".to_owned(),
            kind: "Row filter".to_owned(),
            subjects: "Data Engineer".to_owned(),
            resources: "serving.enforced_x".to_owned(),
            effect: "Permit with obligation".to_owned(),
            conditions: Some(
                json!({"roles": ["Data Engineer"], "table": "serving.enforced_x", "mask": ["email"]})
                    .to_string(),
            ),
            activate: true,
            owner: None,
        },
    )
    .await
    .unwrap();
    let body = json!({
        "name": "save-masked",
        "kind": "batch",
        "inputs": [{"name": "governed", "zone": "serving", "table": "enforced_x"}],
        "steps": [{"name": "copied", "kind": "sql", "sql": "SELECT email FROM governed"}],
        "targetZone": "silver",
        "targetTable": "save_masked_out",
        "schedule": "manual",
    });
    let (status, answer) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(body),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
}

/// D10 (`SEC-71`): an edit of the STEPS by someone other than the author
/// makes that person the author, and the edit is checked as them.
#[tokio::test]
async fn an_edit_of_the_steps_by_another_user_moves_the_author() {
    let (router, pool, _ch) = app().await;
    let admin = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &admin,
            Some(GROUP_TENANT),
            Some(new_body("save-moves-author")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    let author_before = created["runAs"].as_str().unwrap().to_owned();

    // A Data Engineer of the same tenant edits the steps.
    let engineer = session_cookie_for_seeded_user(&pool, "yoga@meridian.example").await;
    let mut body = new_body("save-moves-author");
    body["steps"] = json!([
        {"name": "joined", "kind": "sql",
         "sql": "SELECT o.id FROM orders AS o"},
    ]);
    let (status, edited) = send(
        &router,
        request(
            "PUT",
            &format!("/api/pipelines/{id}"),
            &engineer,
            Some(GROUP_TENANT),
            Some(body),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    let author_after = edited["runAs"].as_str().unwrap_or_default().to_owned();
    assert_ne!(author_after, author_before, "the edit must move the author");
    let yoga: Uuid = sqlx::query_scalar("SELECT id FROM app_user WHERE email = $1")
        .bind("yoga@meridian.example")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(author_after, yoga.to_string());
}

/// D10: an edit that changes neither the inputs nor the steps (only the
/// schedule) leaves the author alone.
#[tokio::test]
async fn an_edit_of_only_the_schedule_leaves_the_author() {
    let (router, pool, _ch) = app().await;
    let admin = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &admin,
            Some(GROUP_TENANT),
            Some(new_body("save-keeps-author")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    let author_before = created["runAs"].as_str().unwrap().to_owned();

    let engineer = session_cookie_for_seeded_user(&pool, "yoga@meridian.example").await;
    let mut body = new_body("save-keeps-author");
    body["schedule"] = json!("0 4 * * *");
    let (status, edited) = send(
        &router,
        request(
            "PUT",
            &format!("/api/pipelines/{id}"),
            &engineer,
            Some(GROUP_TENANT),
            Some(body),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(
        edited["runAs"].as_str().unwrap_or_default(),
        author_before,
        "a schedule edit must not change who the pipeline reads as"
    );
}

/// D9 + D13: a restore is held to the same checks — an old version that reads
/// differently is compiled, gated and rewritten, and D10 moves the author to
/// the person restoring it.
#[tokio::test]
async fn restoring_an_earlier_version_runs_the_same_checks_and_moves_the_author() {
    let (router, pool, _ch) = app().await;
    let admin = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &admin,
            Some(GROUP_TENANT),
            Some(new_body("save-restore")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    let author_before = created["runAs"].as_str().unwrap_or_default().to_owned();

    // A second version with a different step, by the admin.
    let mut body = new_body("save-restore");
    body["steps"] = json!([
        {"name": "joined", "kind": "sql",
         "sql": "SELECT o.id FROM orders AS o"},
    ]);
    let (status, edited) = send(
        &router,
        request(
            "PUT",
            &format!("/api/pipelines/{id}"),
            &admin,
            Some(GROUP_TENANT),
            Some(body),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{edited}");

    // Someone else restores version 1: the definition reads differently from
    // the current one, so they become the author.
    let engineer = session_cookie_for_seeded_user(&pool, "yoga@meridian.example").await;
    let (status, restored) = send(
        &router,
        request(
            "POST",
            &format!("/api/pipelines/{id}/versions/1/restore"),
            &engineer,
            Some(GROUP_TENANT),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{restored}");
    let yoga: Uuid = sqlx::query_scalar("SELECT id FROM app_user WHERE email = $1")
        .bind("yoga@meridian.example")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        restored["runAs"].as_str().unwrap_or_default(),
        yoga.to_string()
    );
    assert_ne!(
        author_before,
        restored["runAs"].as_str().unwrap_or_default()
    );
}

/// F2.1/SEC: another tenant's pipeline answers the same 404 as an id that
/// does not exist — the save path adds no oracle.
#[tokio::test]
async fn a_pipeline_in_another_tenant_answers_the_same_404_as_an_unknown_one() {
    let (router, pool, _ch) = app().await;
    let admin = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &admin,
            Some(GROUP_TENANT),
            Some(legacy_body("save-cross-tenant")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();

    let outsider = session_cookie_for_seeded_user(&pool, "andi@meridian.example").await;
    let (out_of_scope, their_body) = send(
        &router,
        request(
            "PUT",
            &format!("/api/pipelines/{id}"),
            &outsider,
            Some(RETAIL_TENANT),
            Some(legacy_body("save-cross-tenant")),
        ),
    )
    .await;
    let (unknown, unknown_body) = send(
        &router,
        request(
            "PUT",
            "/api/pipelines/pl-does-not-exist",
            &outsider,
            Some(RETAIL_TENANT),
            Some(legacy_body("save-cross-tenant")),
        ),
    )
    .await;
    assert_eq!(out_of_scope, StatusCode::NOT_FOUND, "{their_body}");
    assert_eq!(unknown, StatusCode::NOT_FOUND, "{unknown_body}");
    // The sentence names the id the caller sent -- which the caller already
    // knows -- and nothing else: the two failures differ only in that id.
    assert_eq!(
        their_body["error"]
            .as_str()
            .unwrap_or_default()
            .replace(&id, "<id>"),
        unknown_body["error"]
            .as_str()
            .unwrap_or_default()
            .replace("pl-does-not-exist", "<id>"),
        "an out-of-tenant id must be indistinguishable from one that does not exist"
    );
}

/// R1-B3 / D3a: until S3 ships, the console sends today's form on every
/// save. Over a pipeline with its own inputs and steps that form cannot hold
/// them, so it is refused (409) and nothing changes — rather than storing one
/// input and no step, which the next run would use to overwrite the output
/// with a copy of the first input.
#[tokio::test]
async fn a_today_s_form_edit_of_a_two_input_pipeline_is_409_and_changes_nothing() {
    let (router, pool, _ch) = app().await;
    let admin = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &admin,
            Some(GROUP_TENANT),
            Some(new_body("save-d3a")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();

    let (status, refused) = send(
        &router,
        request(
            "PUT",
            &format!("/api/pipelines/{id}"),
            &admin,
            Some(GROUP_TENANT),
            Some(legacy_body("save-d3a")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(
        refused["error"].as_str(),
        Some(
            "This pipeline has inputs and steps this form cannot hold; edit it in the pipeline \
             editor, which sends inputs and steps."
        ),
        "{refused}"
    );

    let (_, detail) = send(
        &router,
        request(
            "GET",
            &format!("/api/pipelines/{id}"),
            &admin,
            Some(GROUP_TENANT),
            None,
        ),
    )
    .await;
    let definition = &detail["definition"];
    assert_eq!(definition["inputs"].as_array().unwrap().len(), 2);
    assert_eq!(definition["steps"][0]["kind"], "sql");
}

/// R1-B3 / D3a: on a pipeline today's form CAN hold, a save in that form
/// keeps the input's and the step's own names and changes only the zone, the
/// table and the transforms — so it neither renames the pipeline's definition
/// nor moves who it reads as.
#[tokio::test]
async fn a_today_s_form_edit_keeps_the_stored_names_and_the_author() {
    let (router, pool, _ch) = app().await;
    let admin = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let create = json!({
        "name": "save-d3a-names",
        "kind": "batch",
        "inputs": [{"name": "orders_named", "zone": "silver", "table": "orders"}],
        "steps": [{"name": "my_step", "kind": "transform", "reads": "orders_named",
                   "transforms": ["select(id)"]}],
        "targetZone": "silver",
        "targetTable": "save_d3a_names_out",
        "schedule": "manual",
    });
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &admin,
            Some(GROUP_TENANT),
            Some(create),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    let author = created["runAs"].as_str().unwrap_or_default().to_owned();

    // The same transforms, sent in today's form, by someone else.
    let engineer = session_cookie_for_seeded_user(&pool, "yoga@meridian.example").await;
    let body = json!({
        "kind": "batch",
        "sourceZone": "silver",
        "sourceTable": "orders",
        "transforms": ["select(id)"],
        "targetZone": "silver",
        "targetTable": "save_d3a_names_out",
        "schedule": "manual",
    });
    let (status, edited) = send(
        &router,
        request(
            "PUT",
            &format!("/api/pipelines/{id}"),
            &engineer,
            Some(GROUP_TENANT),
            Some(body),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{edited}");

    let (_, detail) = send(
        &router,
        request(
            "GET",
            &format!("/api/pipelines/{id}"),
            &engineer,
            Some(GROUP_TENANT),
            None,
        ),
    )
    .await;
    let definition = &detail["definition"];
    assert_eq!(definition["inputs"][0]["name"], "orders_named", "{detail}");
    assert_eq!(definition["steps"][0]["name"], "my_step", "{detail}");
    assert_eq!(
        edited["runAs"].as_str().unwrap_or_default(),
        author,
        "the definition did not change, so the author must not move"
    );
}

/// R1-B9 (D9 + D10): someone other than the author changes what the pipeline
/// reads, and the save is checked as THEM — so a table they may not read is
/// refused, naming the input, instead of the edit being accepted and the
/// pipeline continuing to read as its old author (`SEC-71`).
#[tokio::test]
async fn an_editors_change_is_refused_when_they_may_not_read_an_input() {
    let (router, pool, _ch) = app().await;
    let admin = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &admin,
            Some(GROUP_TENANT),
            Some(new_body("save-editor-refused")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();

    // A Data Engineer who may build pipelines and read only `finance.orders`
    // (a table this pipeline does not read).
    let editor = create_principal_with_permissions(&pool, "pipeline:write, query:read").await;
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
        .bind(editor)
        .bind(Uuid::parse_str(GROUP_TENANT).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let role: Uuid = sqlx::query_scalar("SELECT role_id FROM app_user_role WHERE user_id = $1")
        .bind(editor)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE role SET read_scope = 'listed' WHERE id = $1")
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_read_grant (role_id, schema_name, table_name) \
         VALUES ($1, 'finance', 'orders')",
    )
    .bind(role)
    .execute(&pool)
    .await
    .unwrap();
    let cookie = session_cookie_for_user(&pool, editor).await;

    // The editor changes the steps; the inputs (`silver.orders`,
    // `silver.customers`) are tables they may not read.
    let mut body = new_body("save-editor-refused");
    body["steps"] = json!([
        {"name": "joined", "kind": "sql", "sql": "SELECT o.id FROM orders AS o"},
    ]);
    let (status, refused) = send(
        &router,
        request(
            "PUT",
            &format!("/api/pipelines/{id}"),
            &cookie,
            Some(GROUP_TENANT),
            Some(body),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    let message = refused["error"].as_str().unwrap_or_default();
    assert!(
        message.starts_with("inputs["),
        "the refusal must name the input they may not read: {message}"
    );
}

/// R1-S4 / D13: a version written before `inputs`/`steps` existed restores
/// through the route into D3's shape — one input named after the table, one
/// `transform` step — and runs the same checks as a save.
#[tokio::test]
async fn an_old_snapshot_restores_through_the_route_into_todays_shape() {
    let (router, pool, _ch) = app().await;
    let admin = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &admin,
            Some(GROUP_TENANT),
            Some(legacy_body("save-old-snapshot")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();

    // A snapshot in the pre-BLD-1 shape: no `inputs`, no `steps`.
    let old = json!({
        "kind": "batch",
        "sourceZone": "silver",
        "sourceTable": "orders",
        "incrementalColumn": null,
        "transforms": ["dedupe(id)"],
        "fbicEnabled": false,
        "targetZone": "silver",
        "targetTable": "save_old_snapshot_out",
        "schedule": "manual",
        "owner": "Current user",
        "description": null,
        "maxRetries": 2,
        "dependsOn": [],
        "name": "save-old-snapshot",
        "status": "draft"
    });
    sqlx::query(
        "UPDATE pipeline_definition_version SET snapshot = $2 \
         WHERE pipeline_id = $1 AND version = 1",
    )
    .bind(&id)
    .bind(&old)
    .execute(&pool)
    .await
    .unwrap();

    let (status, restored) = send(
        &router,
        request(
            "POST",
            &format!("/api/pipelines/{id}/versions/1/restore"),
            &admin,
            Some(GROUP_TENANT),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{restored}");

    let (_, detail) = send(
        &router,
        request(
            "GET",
            &format!("/api/pipelines/{id}"),
            &admin,
            Some(GROUP_TENANT),
            None,
        ),
    )
    .await;
    let definition = &detail["definition"];
    assert_eq!(definition["inputs"][0]["name"], "orders", "{detail}");
    assert_eq!(definition["inputs"][0]["table"], "orders", "{detail}");
    assert_eq!(definition["steps"][0]["name"], "transformed", "{detail}");
    assert_eq!(definition["steps"][0]["reads"], "orders", "{detail}");
    assert_eq!(definition["steps"][0]["kind"], "transform", "{detail}");
}

// ── BLD-16 (BLD-1 part 2): the form kinds through the save path ─────────

/// D9, the form-step twin of the governed case above: a `join` step
/// reading a table the author may not read is refused when the pipeline
/// is SAVED, naming the input — the form step goes into the same one
/// compiled statement, so the save-time check sees the input's table
/// exactly as it does for a SQL step.
#[tokio::test]
async fn a_join_step_reading_a_table_the_author_may_not_read_is_422_naming_the_input() {
    let (router, pool, _ch) = app().await;
    // A person who may build pipelines and read only one table.
    let user = create_principal_with_permissions(&pool, "pipeline:write, query:read").await;
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
        .bind(user)
        .bind(Uuid::parse_str(GROUP_TENANT).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let role: Uuid = sqlx::query_scalar("SELECT role_id FROM app_user_role WHERE user_id = $1")
        .bind(user)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE role SET read_scope = 'listed' WHERE id = $1")
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_read_grant (role_id, schema_name, table_name) \
         VALUES ($1, 'silver', 'allowed')",
    )
    .bind(role)
    .execute(&pool)
    .await
    .unwrap();
    let cookie = session_cookie_for_user(&pool, user).await;

    let (status, answer) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(json!({
                "name": "save-governed-join",
                "kind": "batch",
                "inputs": [{"name": "hidden", "zone": "silver", "table": "orders"}],
                "steps": [{"name": "joined", "kind": "join",
                           "left": "hidden", "right": "hidden", "joinType": "inner",
                           "on": [{"left": "id", "right": "id"}],
                           "columns": [{"side": "left", "column": "id"}]}],
                "targetZone": "silver",
                "targetTable": "save_governed_join_out",
                "schedule": "manual",
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    let message = answer["error"].as_str().unwrap_or_default();
    assert!(
        message.starts_with("inputs[0]: "),
        "the refusal must name the input at fault: {message}"
    );
}

/// D7, the form-step shape: a bad column of a form step is a 400 naming
/// the field and the row — `steps[0].on[0]` — never serde's or the
/// parser's own words.
#[tokio::test]
async fn a_join_step_with_a_bad_column_is_400_naming_the_column() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;

    let (status, answer) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(json!({
                "name": "save-bad-column",
                "kind": "batch",
                "inputs": [{"name": "orders", "zone": "silver", "table": "orders"}],
                "steps": [{"name": "joined", "kind": "join",
                           "left": "orders", "right": "orders", "joinType": "inner",
                           "on": [{"left": "id; DROP TABLE x", "right": "id"}],
                           "columns": [{"side": "left", "column": "id"}]}],
                "targetZone": "silver",
                "targetTable": "save_bad_column_out",
                "schedule": "manual",
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(
        answer["error"].as_str(),
        Some(concat!(
            "steps[0].on[0]: a column must be a plain name ",
            "(letters, digits and underscores, not starting with a digit)"
        )),
        "{answer}"
    );
}

/// J2: a definition of all three new kinds is saved and read back with its
/// steps equal to what was sent — the store keeps what the route accepted,
/// byte for byte in the API's own shape.
#[tokio::test]
async fn a_pipeline_with_join_aggregate_and_filter_steps_is_saved_and_read_back() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let steps = json!([
        {"name": "joined", "kind": "join",
         "left": "orders", "right": "customers", "joinType": "left",
         "on": [ { "left": "customer_id", "right": "id" } ],
         "columns": [
             { "side": "left",  "column": "order_id" },
             { "side": "left",  "column": "amount" },
             { "side": "right", "column": "country" },
             { "side": "right", "column": "id", "name": "customer_ref" } ] },
        {"name": "by_country", "kind": "aggregate", "reads": "joined",
         "groupBy": ["country"],
         "measures": [ { "function": "sum",   "column": "amount", "name": "revenue" },
                       { "function": "count", "name": "order_count" } ],
         "havingMatch": "all",
         "having": [ { "column": "revenue", "operator": ">", "value": "1000" } ] },
        {"name": "big_or_local", "kind": "filter", "reads": "by_country",
         "match": "any",
         "conditions": [ { "column": "revenue", "operator": ">=", "value": "5000" },
                         { "column": "country", "operator": "=",  "value": "ID" } ] }
    ]);
    let body = json!({
        "name": "save-three-kinds",
        "kind": "batch",
        "inputs": [
            {"name": "orders", "zone": "silver", "table": "orders"},
            {"name": "customers", "zone": "silver", "table": "customers"},
        ],
        "steps": steps,
        "targetZone": "silver",
        "targetTable": "save_three_kinds_out",
        "schedule": "manual",
    });
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(body.clone()),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();

    let (status, detail) = send(
        &router,
        request(
            "GET",
            &format!("/api/pipelines/{id}"),
            &cookie,
            Some(GROUP_TENANT),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["definition"]["steps"], steps, "{detail}");
    assert_eq!(detail["definition"]["transforms"], json!([]), "{detail}");
}

/// D10 (`SEC-71`), the form-step twin: an edit of the STEPS by someone
/// other than the author makes that person the author, and the edit is
/// checked as them — the new kinds change nothing about the rule.
#[tokio::test]
async fn an_edit_of_a_form_step_by_another_user_moves_the_author() {
    let (router, pool, _ch) = app().await;
    let admin = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let body = json!({
        "name": "save-form-moves-author",
        "kind": "batch",
        "inputs": [
            {"name": "orders", "zone": "silver", "table": "orders"},
            {"name": "customers", "zone": "silver", "table": "customers"},
        ],
        "steps": [{"name": "joined", "kind": "join",
                   "left": "orders", "right": "customers", "joinType": "inner",
                   "on": [{"left": "customer_id", "right": "id"}],
                   "columns": [{"side": "left", "column": "id"},
                               {"side": "right", "column": "country"}]}],
        "targetZone": "silver",
        "targetTable": "save_form_moves_out",
        "schedule": "manual",
    });
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &admin,
            Some(GROUP_TENANT),
            Some(body.clone()),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    let author_before = created["runAs"].as_str().unwrap().to_owned();

    // A Data Engineer of the same tenant edits the steps.
    let engineer = session_cookie_for_seeded_user(&pool, "yoga@meridian.example").await;
    let mut edited_body = body;
    edited_body["steps"] = json!([
        {"name": "joined", "kind": "join",
         "left": "orders", "right": "customers", "joinType": "left",
         "on": [{"left": "customer_id", "right": "id"}],
         "columns": [{"side": "left", "column": "id"},
                     {"side": "right", "column": "country"}]}
    ]);
    let (status, edited) = send(
        &router,
        request(
            "PUT",
            &format!("/api/pipelines/{id}"),
            &engineer,
            Some(GROUP_TENANT),
            Some(edited_body),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    let author_after = edited["runAs"].as_str().unwrap_or_default().to_owned();
    assert_ne!(author_after, author_before, "the edit must move the author");
    let yoga: Uuid = sqlx::query_scalar("SELECT id FROM app_user WHERE email = $1")
        .bind("yoga@meridian.example")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(author_after, yoga.to_string());
}

// ── BLD-20: one pipeline per output table (HTTP level) ───────────────────
//
// The store owns the guard, so every save route inherits it. These prove the
// 409 and its plain-English message reach the caller through the three write
// routes a person actually uses: create, edit and version restore.

/// `new_body` with a caller-chosen output table, so two different pipeline
/// names can claim the same one.
fn body_with_target(name: &str, zone: &str, table: &str) -> Value {
    let mut body = new_body(name);
    body["targetZone"] = json!(zone);
    body["targetTable"] = json!(table);
    body
}

/// The shared assertion on a BLD-20 refusal: 409 with a message that says
/// another pipeline writes that output table and names the normalized key.
fn assert_output_conflict(status: StatusCode, body: &Value, key: &str) {
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let message = body["error"].as_str().unwrap_or_default();
    assert!(
        message.contains("another pipeline already writes the output table"),
        "the 409 must say what happened in plain English, got {message:?}"
    );
    assert!(
        message.contains(key),
        "the 409 must name the claimed output table {key:?}, got {message:?}"
    );
}

#[tokio::test]
async fn creating_a_pipeline_whose_output_table_is_taken_is_409() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(body_with_target(
                "bld20-create-a",
                "silver",
                "shared_output",
            )),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");

    // Different pipeline name, same (case-different) output table. BLD-33
    // closes the target zone to exact `silver`/`serving`, so the zone is
    // lowercase here; the table's case still proves the BLD-20 normalization.
    let (status, refused) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(body_with_target(
                "bld20-create-b",
                "silver",
                "Shared_Output",
            )),
        ),
    )
    .await;
    assert_output_conflict(status, &refused, "silver.shared_output");

    // The refused create wrote no row.
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM pipeline_definition")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1, "the 409 must not leave a second pipeline behind");
}

#[tokio::test]
async fn editing_a_pipeline_to_steal_another_output_table_is_409() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, a) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(body_with_target("bld20-edit-a", "silver", "edit_shared")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{a}");
    let (status, b) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(body_with_target("bld20-edit-b", "gold", "b_only")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{b}");
    let b_id = b["id"].as_str().unwrap().to_owned();

    let (status, refused) = send(
        &router,
        request(
            "PUT",
            &format!("/api/pipelines/{b_id}"),
            &cookie,
            Some(GROUP_TENANT),
            Some(body_with_target("bld20-edit-b", "silver", "edit_shared")),
        ),
    )
    .await;
    assert_output_conflict(status, &refused, "silver.edit_shared");

    // B kept its own output table — the refused edit changed nothing.
    let target: String = sqlx::query_scalar("SELECT target FROM pipeline_definition WHERE id = $1")
        .bind(&b_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    // BLD-19 (04e6ff031) canonicalizes a `gold` target to `serving` at the
    // API write boundary, so B's own unchanged table is `serving.b_only`.
    assert_eq!(target, "serving.b_only");
}

#[tokio::test]
async fn restoring_a_version_that_claims_a_taken_output_table_is_409() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    // A's version 1 claims `silver.restore_shared`.
    let (status, a) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(body_with_target(
                "bld20-restore-a",
                "silver",
                "restore_shared",
            )),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{a}");
    let a_id = a["id"].as_str().unwrap().to_owned();

    // Move A off that table, then let B claim it.
    let (status, moved) = send(
        &router,
        request(
            "PUT",
            &format!("/api/pipelines/{a_id}"),
            &cookie,
            Some(GROUP_TENANT),
            Some(body_with_target("bld20-restore-a", "gold", "a_only")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    let (status, b) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(body_with_target(
                "bld20-restore-b",
                "silver",
                "restore_shared",
            )),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{b}");

    // Restoring A's version 1 would overwrite B's table — refused.
    let (status, refused) = send(
        &router,
        request(
            "POST",
            &format!("/api/pipelines/{a_id}/versions/1/restore"),
            &cookie,
            Some(GROUP_TENANT),
            None,
        ),
    )
    .await;
    assert_output_conflict(status, &refused, "silver.restore_shared");
}

// ── BLD-17 S1-T3: create, update and restore take `published` and
// `onColumnChange` ──────────────────────────────────────────────────────
//
// The route's half of D3 and P3: the list is stored as sent (zones
// canonicalised), an absent field keeps what is stored, and every entry is
// checked by `pipeline_compile::check_published` and gated as the author
// before anything is written.

/// A two-step pipeline (so `paid` is not the last step) with the given
/// published list and column choice.
fn published_body(name: &str, published: Value, on_column_change: Option<&str>) -> Value {
    let target_table = format!("{}_out", name.replace('-', "_"));
    let mut body = json!({
        "name": name,
        "kind": "batch",
        "inputs": [{"name": "orders", "zone": "silver", "table": "orders"}],
        "steps": [
            {"name": "paid", "kind": "sql", "sql": "SELECT id, total FROM orders"},
            {"name": "by_country", "kind": "sql", "sql": "SELECT id FROM paid"},
        ],
        "targetZone": "silver",
        "targetTable": target_table,
        "schedule": "manual",
    });
    body["published"] = published;
    if let Some(choice) = on_column_change {
        body["onColumnChange"] = json!(choice);
    }
    body
}

async fn detail_of(router: &axum::Router, cookie: &str, id: &str) -> Value {
    let (status, detail) = send(
        router,
        request(
            "GET",
            &format!("/api/pipelines/{id}"),
            cookie,
            Some(GROUP_TENANT),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    detail
}

/// D2/D3: both fields are stored on create and read back on the row and in
/// the definition.
#[tokio::test]
async fn a_pipeline_is_created_with_a_published_step_and_reads_it_back() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(published_body(
                "bld17-create",
                json!([{"step": "paid", "zone": "silver", "table": "bld17_create_paid"}]),
                Some("fail"),
            )),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(
        created["publishedTables"],
        json!(["silver.bld17_create_paid"]),
        "the row carries the locations the readers match"
    );

    let detail = detail_of(&router, &cookie, &id).await;
    assert_eq!(
        detail["definition"]["published"],
        json!([{"step": "paid", "zone": "silver", "table": "bld17_create_paid"}])
    );
    assert_eq!(detail["definition"]["onColumnChange"], "fail");
}

/// P10: a new pipeline that does not name a choice starts on `add`.
#[tokio::test]
async fn a_create_without_on_column_change_stores_add() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(published_body("bld17-default", json!([]), None)),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    let detail = detail_of(&router, &cookie, &id).await;
    assert_eq!(detail["definition"]["onColumnChange"], "add");
    assert_eq!(detail["definition"]["published"], json!([]));
}

/// D3: an update that sends neither field keeps both stored values — a
/// console that does not know them cannot unpublish a step by saving.
#[tokio::test]
async fn an_update_without_the_new_fields_keeps_them() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(published_body(
                "bld17-keep",
                json!([{"step": "paid", "zone": "silver", "table": "bld17_keep_paid"}]),
                Some("fail"),
            )),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();

    let mut update = published_body("bld17-keep", json!([]), None);
    update.as_object_mut().unwrap().remove("published");
    update["schedule"] = json!("0 3 * * *");
    let (status, updated) = send(
        &router,
        request(
            "PUT",
            &format!("/api/pipelines/{id}"),
            &cookie,
            Some(GROUP_TENANT),
            Some(update),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let detail = detail_of(&router, &cookie, &id).await;
    assert_eq!(
        detail["definition"]["published"],
        json!([{"step": "paid", "zone": "silver", "table": "bld17_keep_paid"}]),
        "an update without `published` keeps the stored list"
    );
    assert_eq!(detail["definition"]["onColumnChange"], "fail");
    assert_eq!(detail["schedule"], "0 3 * * *");
}

/// P3/BLD-20: another pipeline's output table is not free to publish into.
#[tokio::test]
async fn a_published_table_another_pipeline_writes_is_refused_with_409() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, first) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(body_with_target("bld17-a", "silver", "bld17_shared")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");

    let (status, refused) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(published_body(
                "bld17-b",
                json!([{"step": "paid", "zone": "silver", "table": "bld17_shared"}]),
                Some("add"),
            )),
        ),
    )
    .await;
    assert_output_conflict(status, &refused, "silver.bld17_shared");
}

/// P3: a published table cannot be the pipeline's own output — it already
/// writes it, and one run would fill it twice.
#[tokio::test]
async fn a_published_table_equal_to_the_output_is_refused() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, refused) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(published_body(
                "bld17-self",
                json!([{"step": "paid", "zone": "silver", "table": "bld17_self_out"}]),
                Some("add"),
            )),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let message = refused["error"].as_str().unwrap_or_default();
    assert_eq!(
        message,
        "published[0].table: this table is already the output or an input of this pipeline"
    );
}

/// BLD-19: a legacy `gold` published zone is stored as `serving`, the way
/// the target is.
#[tokio::test]
async fn a_gold_published_zone_is_stored_as_serving() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(published_body(
                "bld17-gold",
                json!([{"step": "paid", "zone": "gold", "table": "bld17_gold_paid"}]),
                Some("add"),
            )),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(
        created["publishedTables"],
        json!(["serving.bld17_gold_paid"])
    );
    let detail = detail_of(&router, &cookie, &id).await;
    assert_eq!(detail["definition"]["published"][0]["zone"], "serving");
}

/// BLD-3/D4: Bronze is written by ingestion, so it is refused as a published
/// zone with the same sentence the target gets.
#[tokio::test]
async fn a_bronze_published_zone_is_refused() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, refused) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(published_body(
                "bld17-bronze",
                json!([{"step": "paid", "zone": "bronze", "table": "bld17_bronze_paid"}]),
                Some("add"),
            )),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let message = refused["error"].as_str().unwrap_or_default();
    assert_eq!(
        message,
        "published[0].zone: a pipeline cannot write to bronze; bronze is written by ingestion"
    );
}

/// D3: a client that does not know `published` and renames the published
/// step is refused at the entry, not left with a dangling name.
#[tokio::test]
async fn renaming_a_published_step_without_sending_published_is_refused_at_published_0_step() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(published_body(
                "bld17-rename",
                json!([{"step": "paid", "zone": "silver", "table": "bld17_rename_paid"}]),
                Some("add"),
            )),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();

    let mut update = published_body("bld17-rename", json!([]), None);
    update.as_object_mut().unwrap().remove("published");
    update["steps"][0]["name"] = json!("settled");
    let (status, refused) = send(
        &router,
        request(
            "PUT",
            &format!("/api/pipelines/{id}"),
            &cookie,
            Some(GROUP_TENANT),
            Some(update),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let message = refused["error"].as_str().unwrap_or_default();
    assert_eq!(
        message,
        "published[0].step: this names no step of this pipeline"
    );
}

/// D4/security rule 1: a published statement is gated as the author too — a
/// save that adds a published step does not bypass the read check.
#[tokio::test]
async fn a_published_step_reading_a_table_the_author_may_not_read_is_refused_at_save() {
    let (router, pool, _ch) = app().await;
    let user = create_principal_with_permissions(&pool, "pipeline:write, query:read").await;
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
        .bind(user)
        .bind(Uuid::parse_str(GROUP_TENANT).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let role: Uuid = sqlx::query_scalar("SELECT role_id FROM app_user_role WHERE user_id = $1")
        .bind(user)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE role SET read_scope = 'listed' WHERE id = $1")
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_read_grant (role_id, schema_name, table_name) VALUES ($1, 'silver', 'allowed')",
    )
    .bind(role)
    .execute(&pool)
    .await
    .unwrap();
    let cookie = session_cookie_for_user(&pool, user).await;

    let mut body = published_body(
        "bld17-governed",
        json!([{"step": "paid", "zone": "silver", "table": "bld17_governed_paid"}]),
        Some("add"),
    );
    body["inputs"] = json!([{"name": "hidden", "zone": "silver", "table": "orders"}]);
    body["steps"] = json!([
        {"name": "paid", "kind": "sql", "sql": "SELECT id FROM hidden"},
        {"name": "by_country", "kind": "sql", "sql": "SELECT id FROM paid"},
    ]);
    let (status, refused) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(body),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    let message = refused["error"].as_str().unwrap_or_default();
    assert!(
        message.starts_with("published[0]: "),
        "the published statement's refusal must name the entry: {message}"
    );
}

/// D6/P9: an `onColumnChange` outside the three choices is a 400 with the
/// fixed sentence, on create and on update.
#[tokio::test]
async fn an_unknown_on_column_change_is_a_400() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let (status, refused) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(published_body("bld17-choice", json!([]), Some("merge"))),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(
        refused["error"],
        "onColumnChange must be fail, add or replace"
    );

    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(published_body("bld17-choice-2", json!([]), None)),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    let mut update = published_body("bld17-choice-2", json!([]), None);
    update["onColumnChange"] = json!("merge");
    let (status, refused) = send(
        &router,
        request(
            "PUT",
            &format!("/api/pipelines/{id}"),
            &cookie,
            Some(GROUP_TENANT),
            Some(update),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(
        refused["error"],
        "onColumnChange must be fail, add or replace"
    );
}

async fn mount_describe_mocks(ch: &MockServer) {
    Mock::given(method("POST"))
        .and(body_string_contains("DESCRIBE"))
        .and(body_string_contains("nonexistent_col"))
        .respond_with(ResponseTemplate::new(404).set_body_string(
            "Code: 47. DB::Exception: Unknown expression or function identifier \
             `nonexistent_col` in scope. (UNKNOWN_IDENTIFIER)",
        ))
        .mount(ch)
        .await;
    Mock::given(method("POST"))
        .and(body_string_contains("DESCRIBE"))
        .and(body_string_contains("o.id"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "meta": [
                {"name": "name", "type": "String"},
                {"name": "type", "type": "String"}
            ],
            "data": [{"name": "id", "type": "UInt64"}],
            "rows": 1
        })))
        .mount(ch)
        .await;
    Mock::given(method("POST"))
        .and(body_string_contains("DESCRIBE"))
        .and(body_string_contains("future_upstream"))
        .respond_with(ResponseTemplate::new(404).set_body_string(
            "Code: 60. DB::Exception: Table silver.future_upstream does not exist. (UNKNOWN_TABLE)",
        ))
        .mount(ch)
        .await;
}

/// `BLD-25` (QA `LH-BLD-15-06`): saving (`POST` / `PUT`) a pipeline whose SQL
/// references a nonexistent column is rejected with `422` by the `ClickHouse`
/// `DESCRIBE` schema probe before persisting, without leaking raw engine error
/// text.
#[tokio::test]
async fn save_and_update_reject_nonexistent_column_via_clickhouse_describe() {
    let (router, pool, ch) = app().await;
    mount_describe_mocks(&ch).await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;

    let bad_create = json!({
        "name": "bld25-bad-col-create",
        "kind": "batch",
        "inputs": [{"name": "orders", "zone": "silver", "table": "orders"}],
        "steps": [
            {"name": "broken", "kind": "sql", "sql": "SELECT nonexistent_col FROM orders"}
        ],
        "targetZone": "silver",
        "targetTable": "bld25_bad_col_out",
        "schedule": "manual",
    });
    let (status, refused) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(bad_create),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    let msg = refused["error"].as_str().unwrap_or_default();
    assert!(
        msg.contains("column that does not exist"),
        "expected missing-column message, got: {msg:?}"
    );
    assert!(
        !msg.contains("DB::Exception") && !msg.contains("UNKNOWN_IDENTIFIER"),
        "SEC-11: must not leak raw ClickHouse error: {msg:?}"
    );
    let stored: Option<(String,)> =
        sqlx::query_as("SELECT id FROM pipeline_definition WHERE name = $1")
            .bind("bld25-bad-col-create")
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert!(stored.is_none(), "refused pipeline must not be persisted");

    // Valid create succeeds, then PUT introducing a bad column returns 422.
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(new_body("bld25-valid-then-bad")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();

    let bad_update = json!({
        "name": "bld25-valid-then-bad",
        "kind": "batch",
        "inputs": [{"name": "orders", "zone": "silver", "table": "orders"}],
        "steps": [
            {"name": "broken", "kind": "sql", "sql": "SELECT nonexistent_col FROM orders"}
        ],
        "targetZone": "silver",
        "targetTable": "bld25_valid_then_bad_out",
        "schedule": "manual",
    });
    let (status, refused_update) = send(
        &router,
        request(
            "PUT",
            &format!("/api/pipelines/{id}"),
            &cookie,
            Some(GROUP_TENANT),
            Some(bad_update),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused_update}");
    assert!(
        refused_update["error"]
            .as_str()
            .unwrap_or_default()
            .contains("column that does not exist")
    );
}

/// `BLD-25` (QA `LH-BLD-15-06`): an unmaterialized upstream table (`Code: 60` /
/// `UNKNOWN_TABLE`) on `DESCRIBE` still allows authoring a chained pipeline
/// before its upstream has run.
#[tokio::test]
async fn save_allows_unmaterialized_upstream_table_on_clickhouse_describe() {
    let (router, pool, ch) = app().await;
    mount_describe_mocks(&ch).await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;

    let chained = json!({
        "name": "bld25-chained-upstream",
        "kind": "batch",
        "inputs": [{"name": "future_upstream", "zone": "silver", "table": "future_upstream"}],
        "steps": [
            {"name": "pass", "kind": "sql", "sql": "SELECT * FROM future_upstream"}
        ],
        "targetZone": "silver",
        "targetTable": "bld25_chained_out",
        "schedule": "manual",
    });
    let (status, created_chained) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(chained),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created_chained}");
}

/// BLD-30 (QA `LH-BLD-2-01` finding F4): an incremental cursor must be a
/// column of the source table.
///
/// The QA pipeline stored `incrementalColumn: updated_at` on a source table
/// whose columns are `id`, `cat`, `v` and `_ingested_at`; the save was
/// accepted and the run silently ignored the setting. The mock's column
/// lookup (the same `system.columns` response the gate uses) answers
/// `email` only, so `updated_at` is missing.
#[tokio::test]
async fn saving_an_incremental_cursor_missing_from_the_source_table_is_400() {
    let (router, pool, _ch) = app().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;

    let body = json!({
        "name": "bld30-bad-cursor",
        "kind": "incremental",
        "incrementalColumn": "updated_at",
        "inputs": [{"name": "orders", "zone": "silver", "table": "orders"}],
        "steps": [{"name": "copied", "kind": "sql", "sql": "SELECT * FROM orders"}],
        "targetZone": "silver",
        "targetTable": "bld30_bad_cursor_out",
        "schedule": "manual",
    });
    let (status, answer) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(body),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    let message = answer["error"].as_str().unwrap_or_default();
    assert!(
        message.contains("updated_at") && message.contains("silver.orders"),
        "the refusal must name the column and its source table: {message}"
    );
    let stored: Option<String> =
        sqlx::query_scalar("SELECT id FROM pipeline_definition WHERE name = 'bld30-bad-cursor'")
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert!(stored.is_none(), "a refused save must store nothing");
}

/// BLD-30 (QA `LH-BLD-2-01` finding F4), the promotion half: a draft stored
/// before the save-time check existed (here inserted directly, the way a
/// pre-fix row is) cannot become `ready` while its cursor is not a column of
/// its source table.
#[tokio::test]
async fn marking_ready_an_incremental_cursor_missing_from_the_source_table_is_400() {
    let (router, pool, _ch) = app().await;
    let tenant = Uuid::parse_str(GROUP_TENANT).unwrap();
    sqlx::query(
        "INSERT INTO pipeline_definition \
            (id, name, kind, status, source, target, schedule, tenant_id, \
             incremental_column, incremental_strategy) \
         VALUES ('pl-bld30-draft', 'bld30 draft', 'incremental', 'draft', \
                 'silver.orders', 'silver.bld30_draft_out', 'manual', $1, \
                 'updated_at', 'append')",
    )
    .bind(tenant)
    .execute(&pool)
    .await
    .unwrap();
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;

    let (status, answer) = send(
        &router,
        request(
            "POST",
            "/api/pipelines/pl-bld30-draft/status",
            &cookie,
            Some(GROUP_TENANT),
            Some(json!({"status": "ready"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    let message = answer["error"].as_str().unwrap_or_default();
    assert!(
        message.contains("updated_at") && message.contains("silver.orders"),
        "the refusal must name the column and its source table: {message}"
    );
    let still: String =
        sqlx::query_scalar("SELECT status FROM pipeline_definition WHERE id = 'pl-bld30-draft'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        still, "draft",
        "a refused promotion must leave the row draft"
    );
}

/// BLD-30 (QA `LH-BLD-2-01` finding F4), PR #840 review 1 SHOULD-FIX 2: a
/// draft is allowed to name a source that has not materialized yet (a chained
/// pipeline's first input is an upstream pipeline's output), so an
/// incremental draft saves even when the column lookup fails. The same check
/// runs at `draft -> ready`, where the result is not a draft and the
/// unreadable source is refused.
#[tokio::test]
async fn an_incremental_draft_saves_when_its_source_cannot_be_read_and_ready_refuses_it() {
    let ch = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(body_string_contains("system.columns"))
        .respond_with(
            ResponseTemplate::new(500)
                .set_body_string("Code: 241. DB::Exception: Memory limit (total) exceeded"),
        )
        .mount(&ch)
        .await;
    Mock::given(method("POST"))
        .and(body_string_contains("system.tables"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "meta": [], "data": [], "rows": 0,
        })))
        .mount(&ch)
        .await;
    let mut overrides = std::collections::HashMap::new();
    overrides.insert("CH_URL".to_owned(), ch.uri());
    overrides.insert("CATALOG_TENANT_ID".to_owned(), GROUP_TENANT.to_owned());
    let TestApp { router, pool } = spin_up_with_env(&overrides).await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;

    let body = json!({
        "name": "bld30-unreadable-source",
        "kind": "incremental",
        "incrementalColumn": "updated_at",
        "inputs": [{"name": "future_upstream", "zone": "silver", "table": "future_upstream"}],
        "steps": [{"name": "copied", "kind": "sql", "sql": "SELECT * FROM future_upstream"}],
        "targetZone": "silver",
        "targetTable": "bld30_unreadable_out",
        "schedule": "manual",
    });
    let (status, created) = send(
        &router,
        request(
            "POST",
            "/api/pipelines",
            &cookie,
            Some(GROUP_TENANT),
            Some(body),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "an incremental draft must save while its source does not exist: {created}"
    );
    let id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["status"], "draft");

    let (status, answer) = send(
        &router,
        request(
            "POST",
            &format!("/api/pipelines/{id}/status"),
            &cookie,
            Some(GROUP_TENANT),
            Some(json!({"status": "ready"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    let message = answer["error"].as_str().unwrap_or_default();
    assert!(
        message.contains("could not be read"),
        "the refusal must say the source schema could not be read: {message}"
    );
    assert!(
        !message.contains("DB::Exception") && !message.contains("Memory limit"),
        "SEC-11: raw ClickHouse text must never leak: {message}"
    );
    let still: String = sqlx::query_scalar("SELECT status FROM pipeline_definition WHERE id = $1")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        still, "draft",
        "a refused promotion must leave the row draft"
    );
}

/// BLD-30, PR #840 review 1 SHOULD-FIX 2, the update half: a READY pipeline
/// being edited is not a draft save, so an unreadable source is refused
/// instead of leaving a runnable row whose cursor cannot be verified.
#[tokio::test]
async fn editing_a_ready_pipeline_whose_source_cannot_be_read_is_refused() {
    let ch = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(body_string_contains("system.columns"))
        .respond_with(
            ResponseTemplate::new(500)
                .set_body_string("Code: 241. DB::Exception: Memory limit (total) exceeded"),
        )
        .mount(&ch)
        .await;
    Mock::given(method("POST"))
        .and(body_string_contains("system.tables"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "meta": [], "data": [], "rows": 0,
        })))
        .mount(&ch)
        .await;
    let mut overrides = std::collections::HashMap::new();
    overrides.insert("CH_URL".to_owned(), ch.uri());
    overrides.insert("CATALOG_TENANT_ID".to_owned(), GROUP_TENANT.to_owned());
    let TestApp { router, pool } = spin_up_with_env(&overrides).await;
    let tenant = Uuid::parse_str(GROUP_TENANT).unwrap();
    sqlx::query(
        "INSERT INTO pipeline_definition \
            (id, name, kind, status, source, target, schedule, tenant_id, \
             incremental_column, incremental_strategy) \
         VALUES ('pl-bld30-ready', 'bld30 ready', 'incremental', 'ready', \
                 'silver.future_upstream', 'silver.bld30_ready_unreadable_out', \
                 'manual', $1, 'updated_at', 'append')",
    )
    .bind(tenant)
    .execute(&pool)
    .await
    .unwrap();
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;

    let (status, answer) = send(
        &router,
        request(
            "PUT",
            "/api/pipelines/pl-bld30-ready",
            &cookie,
            Some(GROUP_TENANT),
            Some(json!({
                "kind": "incremental",
                "incrementalColumn": "updated_at",
                "inputs": [{"name": "future_upstream", "zone": "silver", "table": "future_upstream"}],
                "steps": [{"name": "copied", "kind": "sql", "sql": "SELECT * FROM future_upstream"}],
                "targetZone": "silver",
                "targetTable": "bld30_ready_unreadable_out",
                "schedule": "manual",
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    let message = answer["error"].as_str().unwrap_or_default();
    assert!(
        message.contains("could not be read"),
        "the refusal must say the source schema could not be read: {message}"
    );
}
