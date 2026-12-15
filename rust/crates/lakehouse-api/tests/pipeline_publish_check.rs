//! `BLD-17` D5: `POST /api/pipelines/runnable/{id}/publish-check`, the
//! orchestrator's question before it makes a run's staged rows live.
//!
//! Driven through the real router against a per-test Postgres and a
//! `wiremock` stand-in for `ClickHouse`, the harness the quality and compile
//! tests use: the route reads the staging and live columns and runs the
//! blocking rules' SQL, and both of those have to reach the same engine a run
//! does. Every sentence asserted here is D6's fixed text; no engine text is
//! ever expected in an answer.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::{
    TestApp, create_principal_with_permissions, session_cookie_for_seeded_user,
    session_cookie_for_user, spin_up_with_env,
};
use lakehouse_store::governance::{CreateQualityRuleInput, create_quality_rule};
use lakehouse_store::pipelines::{self, CreatePipelineInput, PipelineStep, PublishedStep};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Respond, ResponseTemplate};

/// The tenant that owns the shared catalog in these tests.
const CATALOG_TENANT: &str = "11111111-1111-4111-8111-000000000001";

/// The engine text the failing stand-in returns; an answer that carries it has
/// leaked upstream text (principle 4).
const ENGINE_TEXT: &str = "Code: 62. Syntax error near internal-bucket/x";

fn columns(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(name, kind)| ((*name).to_owned(), (*kind).to_owned()))
        .collect()
}

/// What the stand-in engine answers, mutable so a test can seed the pipeline
/// first (the table names are generated) and describe their columns after.
#[derive(Default)]
struct EngineData {
    /// `(exact table name, columns)` for `__staging_<table>` lookups.
    staging: Vec<(String, Vec<(String, String)>)>,
    /// `(exact table name, columns)` for the live tables.
    live: Vec<(String, Vec<(String, String)>)>,
    /// What the check query (and anything else) answers.
    check: Value,
    /// Whether the column lookup fails, with [`ENGINE_TEXT`] in its body.
    fail_columns: bool,
}

#[derive(Clone, Default)]
struct Engine(Arc<Mutex<EngineData>>);

impl Engine {
    fn set_staging(&self, table: &str, columns: Vec<(String, String)>) {
        self.0
            .lock()
            .unwrap()
            .staging
            .push((table.to_owned(), columns));
    }

    fn set_live(&self, table: &str, columns: Vec<(String, String)>) {
        self.0
            .lock()
            .unwrap()
            .live
            .push((table.to_owned(), columns));
    }

    fn set_check(&self, data: Value) {
        self.0.lock().unwrap().check = data;
    }

    fn fail_columns(&self) {
        self.0.lock().unwrap().fail_columns = true;
    }
}

fn answered(columns: &[(String, String)]) -> Value {
    json!({
        "meta": [],
        "rows": columns.len(),
        "data": columns
            .iter()
            .map(|(name, kind)| json!({"name": name, "type": kind}))
            .collect::<Vec<_>>(),
    })
}

impl Respond for Engine {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let data = self.0.lock().unwrap();
        let body = String::from_utf8_lossy(&request.body);
        if body.contains("system.columns") {
            if data.fail_columns {
                return ResponseTemplate::new(500).set_body_string(ENGINE_TEXT);
            }
            let set = if body.contains("__staging_") {
                &data.staging
            } else {
                &data.live
            };
            let found = set
                .iter()
                .find(|(name, _)| body.contains(&format!("'{name}'")))
                .map(|(_, columns)| answered(columns));
            return ResponseTemplate::new(200).set_body_json(
                found.unwrap_or_else(|| json!({"meta": [], "data": [], "rows": 0})),
            );
        }
        if body.contains("console.quality_incident") || body.contains("console.quality_run") {
            return ResponseTemplate::new(200)
                .set_body_json(json!({"meta": [], "data": [], "rows": 0}));
        }
        ResponseTemplate::new(200).set_body_json(json!({
            "meta": [],
            "rows": data.check.as_array().map_or(0, Vec::len),
            "data": data.check,
        }))
    }
}

struct App {
    router: axum::Router,
    pool: PgPool,
    cookie: String,
    engine: Engine,
    _ch: MockServer,
}

async fn app() -> App {
    let ch = MockServer::start().await;
    let engine = Engine::default();
    Mock::given(method("POST"))
        .respond_with(engine.clone())
        .mount(&ch)
        .await;
    let mut overrides = std::collections::HashMap::new();
    overrides.insert("CH_URL".to_owned(), ch.uri());
    overrides.insert("CATALOG_TENANT_ID".to_owned(), CATALOG_TENANT.to_owned());
    overrides.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
    let TestApp { router, pool } = spin_up_with_env(&overrides).await;
    // A Platform Admin is the other branch of the route's caller rule; the
    // orchestrator's service identity cannot be minted through the router.
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    App {
        router,
        pool,
        cookie,
        engine,
        _ch: ch,
    }
}

/// The seeded admin's `app_user` id — the pipeline's author, so the route's
/// D2 resolution finds one.
async fn author(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT id FROM app_user WHERE email = 'fajar@meridian.example'")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A stored pipeline with one published step. Returns `(id, output table,
/// published table)`; the caller describes those tables' columns on the
/// engine.
async fn seed_published_pipeline(
    app: &App,
    published_step: bool,
    on_column_change: &str,
) -> (String, String, Option<String>) {
    let suffix = Uuid::new_v4().simple().to_string();
    let name = format!("bld17pub_{suffix}");
    let target = format!("t_{suffix}");
    let paid = format!("t_{suffix}_paid");
    let published = if published_step {
        vec![PublishedStep {
            step: "paid".to_owned(),
            zone: "silver".to_owned(),
            table: paid.clone(),
        }]
    } else {
        Vec::new()
    };
    let created = pipelines::create_pipeline(
        &app.pool,
        &CreatePipelineInput {
            published,
            on_column_change: on_column_change.to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: vec![pipelines::PipelineInput {
                name: "source".to_owned(),
                zone: "silver".to_owned(),
                table: "orders".to_owned(),
            }],
            steps: vec![
                PipelineStep::Transform {
                    name: "paid".to_owned(),
                    reads: "source".to_owned(),
                    transforms: vec!["select(total)".to_owned()],
                },
                PipelineStep::Transform {
                    name: "final".to_owned(),
                    reads: "paid".to_owned(),
                    transforms: vec!["select(total)".to_owned()],
                },
            ],
            name,
            kind: "batch".to_owned(),
            source_zone: "silver".to_owned(),
            source_table: "orders".to_owned(),
            target_zone: "silver".to_owned(),
            target_table: target.clone(),
            schedule: "manual".to_owned(),
            description: None,
            incremental_column: None,
            transforms: Vec::new(),
            fbic_enabled: false,
            max_retries: None,
            owner: None,
            tenant_id: Some(Uuid::parse_str(CATALOG_TENANT).unwrap()),
            depends_on: Vec::new(),
            connector_id: None,
            id: None,
            run_as: Some(author(&app.pool).await),
            target_lag: None,
        },
        None,
    )
    .await
    .unwrap();
    (created.id, target, published_step.then_some(paid))
}

async fn blocking_rule(pool: &PgPool, asset: &str, threshold: &str) {
    create_quality_rule(
        pool,
        &CreateQualityRuleInput {
            blocks_publish: true,
            name: format!("gate_{}", Uuid::new_v4().simple()),
            asset: asset.to_owned(),
            dimension: "completeness".to_owned(),
            threshold: threshold.to_owned(),
            severity: "high".to_owned(),
        },
    )
    .await
    .unwrap();
}

fn staged(zone: &str, table: &str, mode: &str, rows: u64) -> Value {
    json!({"zone": zone, "table": table, "mode": mode, "rows": rows})
}

async fn publish_check(app: &App, id: &str, run_id: &str, staged: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(format!("/api/pipelines/runnable/{id}/publish-check"))
        .header("cookie", &app.cookie)
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"runId": run_id, "staged": staged}).to_string(),
        ))
        .unwrap();
    let resp = app.router.clone().oneshot(request).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// D5/P11: the same columns and no blocking rule answer `publish: true`.
#[tokio::test]
async fn a_matching_staging_table_with_no_blocking_rule_is_published() {
    let app = app().await;
    let (id, target, _) = seed_published_pipeline(&app, false, "add").await;
    app.engine.set_staging(
        &format!("__staging_{target}"),
        columns(&[("total", "Float64")]),
    );
    app.engine
        .set_live(&target, columns(&[("total", "Float64")]));
    let (status, body) = publish_check(
        &app,
        &id,
        "run-1",
        json!([staged("silver", &target, "full", 10)]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"publish": true}));
}

/// P9's `fail`: an added column stops the run, with D6's sentence.
#[tokio::test]
async fn stop_the_run_refuses_an_added_column_with_its_sentence() {
    let app = app().await;
    let (id, target, _) = seed_published_pipeline(&app, false, "fail").await;
    app.engine.set_staging(
        &format!("__staging_{target}"),
        columns(&[("total", "Float64"), ("note", "String")]),
    );
    app.engine
        .set_live(&target, columns(&[("total", "Float64")]));
    let (status, body) = publish_check(
        &app,
        &id,
        "run-2",
        json!([staged("silver", &target, "full", 10)]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({
            "publish": false,
            "reason": format!(
                "silver.{target} was not published: columns changed (added: note). It keeps its \
                 last version. Change the steps, or allow the change under Output."
            ),
        })
    );
}

/// P9: the column change of a PUBLISHED table names that table, not the
/// output — and the output, checked first, passes.
#[tokio::test]
async fn a_published_tables_column_change_is_reported_with_its_own_name() {
    let app = app().await;
    let (id, target, published) = seed_published_pipeline(&app, true, "fail").await;
    let published = published.expect("the seed publishes one step");
    app.engine.set_staging(
        &format!("__staging_{target}"),
        columns(&[("total", "Float64")]),
    );
    app.engine
        .set_live(&target, columns(&[("total", "Float64")]));
    app.engine.set_staging(
        &format!("__staging_{published}"),
        columns(&[("total", "Float64"), ("note", "String")]),
    );
    app.engine
        .set_live(&published, columns(&[("total", "Float64")]));
    let (status, body) = publish_check(
        &app,
        &id,
        "run-3",
        json!([
            staged("silver", &target, "full", 10),
            staged("silver", &published, "full", 4),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["publish"], false, "{body}");
    let reason = body["reason"].as_str().unwrap();
    assert!(
        reason.starts_with(&format!(
            "silver.{published} was not published: columns changed (added: note)"
        )),
        "{reason}"
    );
}

/// P11/P13: a failed blocking rule on the OUTPUT refuses the publish.
#[tokio::test]
async fn a_failed_blocking_rule_on_the_output_refuses_the_publish() {
    let app = app().await;
    let (id, target, _) = seed_published_pipeline(&app, false, "add").await;
    app.engine.set_staging(
        &format!("__staging_{target}"),
        columns(&[("total", "Float64")]),
    );
    app.engine
        .set_live(&target, columns(&[("total", "Float64")]));
    app.engine.set_check(json!([{"n": "5"}]));
    blocking_rule(&app.pool, &format!("silver.{target}"), "rows >= 1000").await;
    let (status, body) = publish_check(
        &app,
        &id,
        "run-4",
        json!([staged("silver", &target, "full", 5)]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["publish"], false, "{body}");
    let reason = body["reason"].as_str().unwrap();
    assert!(
        reason.starts_with(&format!(
            "silver.{target} was not published: quality rule \""
        )) && reason.contains("failed (5 rows; expected rows >= 1000)"),
        "{reason}"
    );
}

/// P16: an empty `append` batch checks no rule on the output (the column
/// check still runs).
#[tokio::test]
async fn an_empty_append_batch_checks_no_rule_on_the_output() {
    let app = app().await;
    let (id, target, _) = seed_published_pipeline(&app, false, "add").await;
    app.engine.set_staging(
        &format!("__staging_{target}"),
        columns(&[("total", "Float64")]),
    );
    app.engine
        .set_live(&target, columns(&[("total", "Float64")]));
    app.engine.set_check(json!([{"n": "0"}]));
    blocking_rule(&app.pool, &format!("silver.{target}"), "rows >= 1000").await;
    let (status, body) = publish_check(
        &app,
        &id,
        "run-5",
        json!([staged("silver", &target, "append", 0)]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"publish": true}), "{body}");
}

/// D5: a `staged` list that is not exactly the tables this pipeline writes is
/// refused, fail closed.
#[tokio::test]
async fn a_staged_list_missing_a_published_table_is_refused_with_422() {
    let app = app().await;
    let (id, target, _) = seed_published_pipeline(&app, true, "add").await;
    let (status, body) = publish_check(
        &app,
        &id,
        "run-6",
        json!([staged("silver", &target, "full", 1)]),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["error"],
        "the tables the run staged are not the tables this pipeline writes; nothing was published"
    );
}

/// D5: a staging table that does not exist answers `publish: false` with
/// `STAGING_MISSING` (fail closed).
#[tokio::test]
async fn a_missing_staging_table_refuses_the_publish() {
    let app = app().await;
    let (id, target, _) = seed_published_pipeline(&app, false, "add").await;
    app.engine
        .set_live(&target, columns(&[("total", "Float64")]));
    let (status, body) = publish_check(
        &app,
        &id,
        "run-7",
        json!([staged("silver", &target, "full", 1)]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({"publish": false, "reason": "the new rows were not found; nothing was published"})
    );
}

/// D5/principle 4: a failed `ClickHouse` read is a 503 without the engine's
/// text.
#[tokio::test]
async fn a_clickhouse_failure_is_a_503_without_the_engines_text() {
    let app = app().await;
    let (id, target, _) = seed_published_pipeline(&app, false, "add").await;
    app.engine.fail_columns();
    let (status, body) = publish_check(
        &app,
        &id,
        "run-8",
        json!([staged("silver", &target, "full", 1)]),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        !body.to_string().contains("internal-bucket"),
        "the engine's text reached the answer: {body}"
    );
}

/// Security rule 2: `pipeline:read` alone is not enough — the route admits
/// the orchestrator's service identity or a Platform Admin.
#[tokio::test]
async fn a_user_with_pipeline_read_who_is_not_an_admin_is_refused_with_403() {
    let app = app().await;
    let user = create_principal_with_permissions(&app.pool, "pipeline:read").await;
    let cookie = session_cookie_for_user(&app.pool, user).await;
    let request = Request::builder()
        .method("POST")
        .uri("/api/pipelines/runnable/pl-publish-any/publish-check")
        .header("cookie", cookie)
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"runId": "run-9", "staged": []}).to_string(),
        ))
        .unwrap();
    let resp = app.router.clone().oneshot(request).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}
