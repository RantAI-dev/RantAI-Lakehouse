//! `POST /api/pipelines/runnable/{id}/compile` (BLD-1 part 1 / D8): the one
//! statement a pipeline's AUTHOR is allowed to run, compiled from the stored
//! definition and rewritten for them — the only SQL the orchestrator runs
//! (`dagster/dispar_orchestrate/authored_factory.py`).
//!
//! Driven through the real router against a real per-test Postgres (users,
//! roles, policies) and a `wiremock` stand-in for `ClickHouse`, the same
//! harness `explain_rewrite.rs` uses for the masking rewrite — the point of
//! these tests is that this route reaches the SAME engine those routes do,
//! so the harness has to be the same one that proves they do.
//!
//! The cases are the ones that decide whether the feature is safe: a
//! masked column comes back rewritten for an author who has the
//! obligation, comes back untouched for one who does not, a pipeline with
//! no usable author cannot run at all, a refused construct is refused with
//! a fixed message, a non-orchestrator caller cannot reach it, and an id
//! that is not this caller's pipeline answers the same 404 as an id that
//! does not exist at all.
//!
//! `SEC-50` adds the tenant gate: a pipeline acts as its OWN tenant
//! (`pipeline_definition.tenant_id`), so a pipeline of tenant B may not
//! read a `bronze.*` upload table that tenant A claimed. The fixtures
//! below give every pipeline a tenant and the deployment a catalog
//! tenant, because that is what a pipeline that can run at all looks
//! like; the gate is exercised by the tests at the end of this file.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use lakehouse_store::governance::{self, CreatePolicyInput};
use lakehouse_store::pipelines::{self, CreatePipelineInput};
use lakehouse_store::uploads::claim_table;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::{body_string_contains, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

use common::{TestApp, session_cookie_for_seeded_user, spin_up_with_env};

/// The table every test here reads. A `serving.` table, because that is
/// what an authored pipeline actually reads, and a name no other test in
/// this binary shares.
/// The statement under test: what the API compiles for the fixture below.
///
/// BLD-1 part 1 review R1-B8 / D4a: the fixture is today's shape — one input
/// and one `transform` step reading it — so this is exactly the text
/// `_build_select_sql` gave on `main`, and every assertion on it is exact
/// equality again.
const SQL: &str = "SELECT email FROM serving.`enforced_x`";
/// The input that step reads: a `serving.` table, because that is what an
/// authored pipeline actually reads.
const READS: (&str, &str) = ("serving", "enforced_x");

/// `SEC-50`: the upload table a pipeline may name — `bronze.*` is where
/// another tenant's upload lives, and it is the only namespace an
/// authored pipeline can read that a tenant owns.
const BRONZE_SQL: &str = "SELECT * FROM icecat_api.`bronze.group_orders`";
/// The Bronze input the upload-table cases read.
const BRONZE_READS: (&str, &str) = ("bronze", "group_orders");

/// The raw name that upload table is claimed under.
const BRONZE_TABLE: &str = "group_orders";

/// The refusal of [`BRONZE_SQL`], byte for byte (`SEC-20`'s sentence).
const BRONZE_REFUSAL: &str =
    "Table not found or not available to your organisation: bronze.group_orders";

/// The tenant that owns the shared catalog in these tests — Meridian
/// Group, the tenant the seeded identity migration gives `rina` and
/// `yoga`.
const CATALOG_TENANT: &str = "11111111-1111-4111-8111-000000000001";

/// Another tenant of the same deployment — Meridian Retail, the tenant
/// the seeded identity migration gives `sari`.
const OTHER_TENANT: &str = "11111111-1111-4111-8111-000000000002";

/// A BLD-21-valid output table derived from a test pipeline name.
///
/// BLD-20 made this fixture derive the table from the unique name (two
/// pipelines may not claim one output table); BLD-21 then made the engine's
/// identifier rule apply at save time. `compile-probe-<uuid>` has hyphens, so
/// folding them to `_` is what keeps the seeded pipeline saveable — and keeps
/// these tests about the compile route rather than a 400 on the fixture.
fn safe_test_target_table(name: &str) -> String {
    let mut out = String::from("t_");
    let mut last_underscore = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
            last_underscore = ch == '_';
        } else if !last_underscore {
            out.push('_');
            last_underscore = true;
        }
    }
    out.truncate(lakehouse_api::pipeline_compile::MAX_NAME_CHARS);
    out
}

async fn mount(ch: &MockServer) {
    // The column metadata the mask needs: the obligations source reads a
    // governed table's columns to decide what a mask is substituted OVER,
    // and refuses the substitution (`UnprovableSubstitution`) rather than
    // guessing when it cannot. Same mock `explain_rewrite.rs` mounts, for
    // the same reason.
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
    // The one other ClickHouse call the rewrite makes: the view catalog
    // lookup (`PolicyEngineObligations::prefetch_for_tables` ->
    // `system.tables`). No rows: none of these tables is a view, and an
    // empty answer keeps the tests about the MASK rather than the lookup.
    Mock::given(method("POST"))
        .and(body_string_contains("system.tables"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "meta": [], "data": [], "rows": 0,
        })))
        .mount(ch)
        .await;
}

/// The same app, without the engine handle.
///
/// The stand-in is a BARE `wiremock` server, not a pooled one. `wiremock`'s
/// `MockServer::start()` hands out a server from a global pool, and the
/// server goes back into that pool the moment the last handle to it is
/// dropped — so a helper that dropped the engine it built would leave the
/// app's `CH_URL` pointing at an address another test is then given, and
/// that test's requests would land in this one's request log. A bare
/// server is never pooled, so each test's engine is its own.
///
/// It is handed back to the caller so it stays ALIVE for the whole test:
/// a bare server stops when its last handle goes, and the app's `CH_URL`
/// must keep pointing at a running engine.
async fn app() -> (axum::Router, PgPool, String, MockServer) {
    app_with_engine().await
}

/// The same app, with the `ClickHouse` stand-in: a test that has to
/// prove what did NOT reach the engine needs it.
///
/// `SEC-50`: the deployment names its catalog tenant, because a
/// pipeline that can read the shared catalog at all is a pipeline whose
/// own tenant owns it.
async fn app_with_engine() -> (axum::Router, PgPool, String, MockServer) {
    let ch = MockServer::builder().start().await;
    mount(&ch).await;
    let mut overrides = std::collections::HashMap::new();
    overrides.insert("CH_URL".to_owned(), ch.uri());
    overrides.insert("CATALOG_TENANT_ID".to_owned(), CATALOG_TENANT.to_owned());
    // BLD-1 part 1 / D4: a Bronze input is compiled through the catalog
    // database (R1-CI2: named here, not in the shared harness, so a test that
    // asserts the "not configured" answer keeps its premise).
    overrides.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
    let TestApp { router, pool } = spin_up_with_env(&overrides).await;
    // A Platform Admin: `runnable`'s rule allows a service identity OR an
    // unrestricted principal, and a test cannot mint the orchestrator's
    // service credential through the router. The Admin is the other branch
    // of the same rule, so the allowed-path tests still prove the route is
    // reachable and that `route_auth.rs` proves the permission floor.
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    (router, pool, cookie, ch)
}

async fn seed_mask(pool: &PgPool, role: &str) {
    governance::create_policy(
        pool,
        &CreatePolicyInput {
            name: format!("pipeline-enforce-{role}"),
            kind: "Row filter".to_owned(),
            subjects: role.to_owned(),
            resources: "serving.enforced_x".to_owned(),
            effect: "Permit with obligation".to_owned(),
            conditions: Some(
                json!({"roles": [role], "table": "serving.enforced_x", "mask": ["email"]})
                    .to_string(),
            ),
            activate: true,
            owner: None,
        },
    )
    .await
    .unwrap();
}

/// A pipeline authored by `run_as` (which may be `None`, the "created by a
/// service identity" case), in `tenant_id` (also possibly `None`), reading
/// `reads` through one SQL step that runs `sql`.
///
/// BLD-1 part 1 / D1: the definition is seeded through the store on purpose —
/// these tests are about what the RUN route answers for a stored definition,
/// and the save-time check (D9) is `pipeline_definition_save.rs`'s subject.
enum FixtureStep<'a> {
    /// Today's shape with no step: `SELECT * FROM <the input's table>`.
    None,
    /// Today's shape with one `transform` step: `SELECT email FROM …`.
    SelectEmail,
    /// A SQL step, which is not today's shape (the compiled text is a `WITH`).
    Sql(&'a str),
    /// The steps given whole (BLD-16: the new form kinds), over the
    /// helper's single `source` input.
    Steps(Vec<pipelines::PipelineStep>),
}

async fn seed_pipeline_reading(
    pool: &PgPool,
    run_as: Option<Uuid>,
    tenant_id: Option<Uuid>,
    reads: (&str, &str),
    step: FixtureStep<'_>,
) -> String {
    let steps = match step {
        FixtureStep::None => Vec::new(),
        FixtureStep::SelectEmail => vec![pipelines::PipelineStep::Transform {
            name: "projected".to_owned(),
            reads: "source".to_owned(),
            transforms: vec!["select(email)".to_owned()],
        }],
        FixtureStep::Sql(sql) => vec![pipelines::PipelineStep::Sql {
            name: "projected".to_owned(),
            sql: sql.to_owned(),
        }],
        FixtureStep::Steps(steps) => steps,
    };
    // A unique name: one test seeds two pipelines, and the name is the
    // table's natural key. BLD-20 makes the output table a natural key too,
    // so derive it from the same unique name rather than pinning both
    // pipelines to `silver.orders_clean`. BLD-21 requires folding the name's
    // hyphens into a valid identifier (see `safe_test_target_table`).
    let name = format!("compile-probe-{}", Uuid::new_v4());
    let created = pipelines::create_pipeline(
        pool,
        &CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: vec![pipelines::PipelineInput {
                name: "source".to_owned(),
                zone: reads.0.to_owned(),
                table: reads.1.to_owned(),
            }],
            steps,
            name: name.clone(),

            kind: "batch".to_owned(),
            source_zone: reads.0.to_owned(),
            source_table: reads.1.to_owned(),
            target_zone: "silver".to_owned(),
            target_table: safe_test_target_table(&name),
            schedule: "0 3 * * *".to_owned(),
            description: None,
            incremental_column: None,
            transforms: Vec::new(),
            fbic_enabled: false,
            max_retries: None,
            owner: None,
            tenant_id,
            depends_on: Vec::new(),
            connector_id: None,
            id: None,
            run_as,
            // BLD-2: this fixture is about the enforce rewrite, not about a
            // target lag.
            target_lag: None,
        },
        run_as,
    )
    .await
    .unwrap();
    created.id
}

/// The tenant a caller resolves to when they send no `X-Tenant`: their
/// first one (`tenant_scope::resolve`). `GET /api/pipelines/{id}` scopes
/// against it, so a pipeline these tests READ back has to live in it --
/// a tenant-NULL row is correctly invisible to a restricted caller.
async fn first_tenant_of(pool: &PgPool, email: &str) -> Uuid {
    sqlx::query_scalar(
        "SELECT tenant_id FROM app_user_tenant \
         WHERE user_id = (SELECT id FROM app_user WHERE email = $1) \
         ORDER BY tenant_id LIMIT 1",
    )
    .bind(email)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The run route: no body — the API compiles the stored definition (D8).
async fn compile(router: &axum::Router, cookie: &str, id: &str) -> (StatusCode, Value) {
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/pipelines/runnable/{id}/compile"))
                .header("cookie", cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn detail(
    router: &axum::Router,
    cookie: &str,
    id: &str,
    tenant: Option<Uuid>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method("GET")
        .uri(format!("/api/pipelines/{id}"))
        .header("cookie", cookie);
    // The detail read is tenant-scoped, and with no `X-Tenant` the scope
    // is `principal.tenant_ids.first()` -- which the auth query returns in
    // whatever order the database feels like. Naming the tenant makes the
    // test say what it means instead of depending on that.
    if let Some(tenant) = tenant {
        request = request.header("x-tenant", tenant.to_string());
    }
    let resp = router
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The console's source for "Reads as: <name>" (BLD-1 / D2's console half).
///
/// It cannot get the name from `GET /api/identity/users` — that route is
/// `identity:read`, which no ordinary role holds, and the people who
/// operate pipelines are Data Engineers. So the detail read carries it,
/// and this pins both halves: a named author arrives as `runAsName`, and a
/// pipeline with no author carries `runAsName: null` rather than an
/// invented one.
#[tokio::test]
async fn the_pipeline_detail_carries_the_author_name_for_the_console() {
    let (router, pool, cookie, _engine) = app().await;
    let tenant = first_tenant_of(&pool, "fajar@meridian.example").await;
    let id = seed_pipeline(
        &pool,
        Some(seeded_user_id(&pool, "rina@meridian.example").await),
        Some(tenant),
    )
    .await;

    let (status, body) = detail(&router, &cookie, &id, Some(tenant)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["runAsName"].as_str(), Some("Rina Wijaya"), "{body}");
    assert!(
        body["runAs"].is_string(),
        "the author id must travel too: {body}"
    );
}

#[tokio::test]
async fn the_pipeline_detail_carries_no_author_name_when_there_is_no_author() {
    let (router, pool, cookie, _engine) = app().await;
    let tenant = first_tenant_of(&pool, "fajar@meridian.example").await;
    let id = seed_pipeline(&pool, None, Some(tenant)).await;

    let (status, body) = detail(&router, &cookie, &id, Some(tenant)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["runAsName"], Value::Null, "{body}");
    assert!(
        body.get("runAs").is_none(),
        "an absent author must be an absent key, not a null one: {body}"
    );
}

/// [`seed_pipeline_reading`] over the serving fixture.
async fn seed_pipeline(pool: &PgPool, run_as: Option<Uuid>, tenant_id: Option<Uuid>) -> String {
    seed_pipeline_reading(pool, run_as, tenant_id, READS, FixtureStep::SelectEmail).await
}

/// [`seed_pipeline_reading`] over the Bronze upload-table fixture.
async fn seed_bronze_pipeline(
    pool: &PgPool,
    run_as: Option<Uuid>,
    tenant_id: Option<Uuid>,
) -> String {
    seed_pipeline_reading(pool, run_as, tenant_id, BRONZE_READS, FixtureStep::None).await
}

async fn seeded_user_id(pool: &PgPool, email: &str) -> Uuid {
    sqlx::query_scalar("SELECT id FROM app_user WHERE email = $1")
        .bind(email)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The headline of the whole feature: a pipeline authored by a user the
/// mask governs gets the column rewritten, so the orchestrator cannot copy
/// a masked value into a Silver table in clear (`GOV-4`).
#[tokio::test]
async fn a_masked_column_is_rewritten_for_an_author_who_has_the_obligation() {
    let (router, pool, cookie, _engine) = app().await;
    seed_mask(&pool, "Analyst").await;
    let id = seed_pipeline(
        &pool,
        Some(seeded_user_id(&pool, "rina@meridian.example").await),
        Some(first_tenant_of(&pool, "rina@meridian.example").await),
    )
    .await;

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sql = body["sql"].as_str().expect("a sql string");
    assert!(
        sql.contains("replaceRegexpOne(toString(`email`)"),
        "the mask was not applied: {sql}"
    );
    // The rewrite wraps the governed table in a masked subquery and
    // projects the ORIGINAL column name from it, so the text that must be
    // gone is the original statement, not the bare word `SELECT email`.
    assert!(
        !sql.contains(SQL),
        "the unmasked statement survived the rewrite: {sql}"
    );
}

/// The other half, and the one that would make the feature useless if it
/// were wrong: an author the policy does not govern reads its own rows.
#[tokio::test]
async fn an_author_without_the_obligation_gets_the_query_unchanged() {
    let (router, pool, cookie, _engine) = app().await;
    // Masked for the Analyst; the author below is a Data Engineer, which
    // the policy does not name.
    seed_mask(&pool, "Analyst").await;
    let id = seed_pipeline(
        &pool,
        Some(seeded_user_id(&pool, "yoga@meridian.example").await),
        Some(first_tenant_of(&pool, "yoga@meridian.example").await),
    )
    .await;

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["sql"].as_str(), Some(SQL), "{body}");
    assert!(
        !body["sql"]
            .as_str()
            .unwrap_or_default()
            .contains("replaceRegexpOne"),
        "no obligation means no mask: {body}"
    );
}

/// D2, first case: no author at all. The op must not be told to run the
/// query unrewritten, and must be told why in a fixed message.
#[tokio::test]
async fn a_pipeline_with_no_author_is_refused_with_d2s_message() {
    let (router, pool, cookie, _engine) = app().await;
    seed_mask(&pool, "Analyst").await;
    let id = seed_pipeline(&pool, None, None).await;

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["error"].as_str(),
        Some("this pipeline has no author to read as; an administrator must assign one"),
        "{body}"
    );
}

/// D2, second case: the author row exists but is deactivated, so loading
/// its roles would enforce the query as if the user were still working.
#[tokio::test]
async fn a_pipeline_authored_by_a_deactivated_user_is_refused_with_d2s_message() {
    let (router, pool, cookie, _engine) = app().await;
    seed_mask(&pool, "Analyst").await;
    let author = seeded_user_id(&pool, "rina@meridian.example").await;
    let id = seed_pipeline(&pool, Some(author), None).await;
    sqlx::query("UPDATE app_user SET status = 'inactive' WHERE id = $1")
        .bind(author)
        .execute(&pool)
        .await
        .unwrap();

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["error"].as_str(),
        Some("this pipeline has no author to read as; an administrator must assign one"),
        "{body}"
    );
}

/// A user deleted outright leaves `run_as` NULL (`ON DELETE SET NULL`),
/// which is the first case again — reached without anyone deciding it.
#[tokio::test]
async fn a_pipeline_whose_author_was_deleted_is_refused_with_d2s_message() {
    let (router, pool, cookie, _engine) = app().await;
    seed_mask(&pool, "Analyst").await;
    let author = seeded_user_id(&pool, "rina@meridian.example").await;
    let id = seed_pipeline(&pool, Some(author), None).await;
    sqlx::query("DELETE FROM app_user WHERE id = $1")
        .bind(author)
        .execute(&pool)
        .await
        .unwrap();

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["error"].as_str(),
        Some("this pipeline has no author to read as; an administrator must assign one"),
        "{body}"
    );
}

/// A construct the rewriter will not accept is refused with the engine's
/// own FIXED message, and never with the parser's or `ClickHouse`'s text
/// (`AGENTS.md` rule 4).
#[tokio::test]
async fn a_refused_construct_is_refused_with_the_fixed_message_only() {
    let (router, pool, cookie, _engine) = app().await;
    seed_mask(&pool, "Analyst").await;
    let id = seed_pipeline_reading(
        &pool,
        Some(seeded_user_id(&pool, "rina@meridian.example").await),
        Some(first_tenant_of(&pool, "rina@meridian.example").await),
        READS,
        FixtureStep::Sql("SELECT * FROM numbers(5)"),
    )
    .await;

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let message = body["error"].as_str().expect("an error string");
    assert!(!message.is_empty(), "{body}");
    assert!(
        !message.contains("numbers"),
        "the refusal echoed the statement it refused: {message}"
    );
}

/// The orchestrator-only rule: a seeded Data Engineer holds `pipeline:*`
/// (so they pass the policy floor) and is still refused, because this
/// route answers for every tenant's pipelines.
///
/// The pipeline below has no tenant of its own on purpose: the refusal
/// is the caller's, and it comes before the tenant gate (`SEC-50`) — a
/// pipeline with no tenant would be refused by that gate, so this test
/// also proves the order.
#[tokio::test]
async fn a_caller_who_is_neither_service_nor_admin_is_refused() {
    let (router, pool, _cookie, _engine) = app().await;
    seed_mask(&pool, "Analyst").await;
    let id = seed_pipeline(
        &pool,
        Some(seeded_user_id(&pool, "rina@meridian.example").await),
        None,
    )
    .await;
    let data_engineer = session_cookie_for_seeded_user(&pool, "bayu@meridian.example").await;

    let (status, body) = compile(&router, &data_engineer, &id).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

/// An id that is not a pipeline answers 404 — and so does a `Dagster`
/// job id, which has no `pipeline_definition` row and therefore no
/// `run_as`: the same answer either way, so this route cannot be used to
/// tell a real pipeline from a job, or a live tenant from another one.
#[tokio::test]
async fn an_unknown_pipeline_and_a_dagster_job_id_answer_the_same_404() {
    let (router, pool, cookie, _engine) = app().await;
    seed_mask(&pool, "Analyst").await;
    let id = seed_pipeline(
        &pool,
        Some(seeded_user_id(&pool, "rina@meridian.example").await),
        None,
    )
    .await;

    let (unknown_status, unknown_body) = compile(&router, &cookie, "pl-does-not-exist").await;
    let (job_status, job_body) = compile(&router, &cookie, "ingest_job").await;

    assert_eq!(unknown_status, StatusCode::NOT_FOUND, "{unknown_body}");
    assert_eq!(job_status, StatusCode::NOT_FOUND, "{job_body}");
    // The same SHAPE, differing only in the id each request asked for --
    // which is the no-leak property that matters here: nothing in either
    // answer says whether a live pipeline with that id exists, so this
    // route cannot be used to enumerate another tenant's pipelines.
    assert_eq!(
        unknown_body["error"]
            .as_str()
            .map(|m| m.replace("pl-does-not-exist", "<id>")),
        job_body["error"]
            .as_str()
            .map(|m| m.replace("ingest_job", "<id>")),
        "the two 404s differ in a way that leaks existence"
    );
    assert_ne!(unknown_body["error"].as_str(), Some(id.as_str()));
}

/// The author's roles are read live, not copied at create: a user who is
/// given a governed role AFTER authoring the pipeline starts being masked
/// on its next run.
#[tokio::test]
async fn the_authors_roles_are_read_at_enforcement_time_not_at_create() {
    let (router, pool, cookie, _engine) = app().await;
    seed_mask(&pool, "Analyst").await;
    let author = seeded_user_id(&pool, "yoga@meridian.example").await;
    let id = seed_pipeline(
        &pool,
        Some(author),
        Some(first_tenant_of(&pool, "yoga@meridian.example").await),
    )
    .await;

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["sql"].as_str(), Some(SQL), "not governed yet: {body}");

    sqlx::query(
        "INSERT INTO app_user_role (user_id, role_id) \
         SELECT $1, id FROM role WHERE name = 'Analyst'",
    )
    .bind(author)
    .execute(&pool)
    .await
    .unwrap();

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sql = body["sql"].as_str().expect("a sql string");
    assert!(
        sql.contains("replaceRegexpOne(toString(`email`)"),
        "the newly granted role did not take effect: {sql}"
    );
}

/// Seeds the orchestrator's service identity and credential the way
/// `main::bootstrap_gold_export_service` and
/// `security_regressions.rs::seed_agent_run_service_credential` do — the
/// same production functions, because those bootstraps are private to the
/// `bin` crate and this HTTP-level harness cannot call them. The scope is
/// the `pipeline:read` floor `POLICY_TABLE` puts on this route.
async fn seed_orchestrator_credential(pool: &PgPool, token: &str) {
    let identity = lakehouse_store::identity::create_service_identity(
        pool,
        &lakehouse_store::identity::CreateServiceIdentityInput {
            name: "pipeline-enforce-orchestrator".to_owned(),
            scopes: vec!["pipeline:read".to_owned()],
            environment: "test".to_owned(),
        },
    )
    .await
    .unwrap();
    let service_identity_id: Uuid = identity.id.parse().unwrap();
    lakehouse_auth::service_token::ensure_service_credential(
        pool,
        service_identity_id,
        &lakehouse_auth::Secret::new(token.to_owned()),
    )
    .await
    .unwrap();
}

/// BLD-1 review BLOCKER 1: a failure loading the author's principal is an
/// UPSTREAM error, and its text must never reach a response body
/// (`AGENTS.md` principle 4). The body carries only the fixed
/// `upstream_error` message and a reference id; the driver's own text goes
/// to the log under that reference.
#[tokio::test]
async fn an_upstream_database_failure_loading_the_author_carries_no_upstream_text() {
    const TOKEN: &str = "orch-pipeline-enforce-test-token";
    let (router, pool, _cookie, _engine) = app().await;
    let id = seed_pipeline(
        &pool,
        Some(seeded_user_id(&pool, "rina@meridian.example").await),
        None,
    )
    .await;
    // The caller is the orchestrator's service identity, so authenticating
    // reads `service_credential` and `service_identity` and never
    // `app_user_tenant` -- the table about to go away.
    seed_orchestrator_credential(&pool, TOKEN).await;

    // Take away the table `load_principal_for_user` reads the author's
    // tenants and roles through, so the loader fails with the database's
    // own "relation ... does not exist" text. `user_status` above it still
    // reads `app_user`, so the request reaches the loader rather than
    // failing earlier.
    sqlx::query("DROP TABLE app_user_tenant CASCADE")
        .execute(&pool)
        .await
        .unwrap();

    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/pipelines/runnable/{id}/compile"))
                .header("authorization", format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let message = body["error"].as_str().expect("an error string");
    // Asserted against the helper's own context rather than a copied
    // literal: the body has to be exactly what `upstream_error` renders,
    // so a route that answered something else fails here instead of
    // quietly passing on an unrelated fixed wording.
    let prefix = format!(
        "{} Reference: ",
        lakehouse_api::upstream_error::STORE.failed
    );
    let Some(reference) = message.strip_prefix(&prefix) else {
        panic!("the fixed message and a reference, got: {message}");
    };
    assert_eq!(
        reference.len(),
        10,
        "a ten-character reference an operator can look up: {message}"
    );
    for upstream in ["relation", "app_user_tenant", "does not exist", "ERROR"] {
        assert!(
            !message.contains(upstream),
            "the upstream text {upstream:?} reached the response: {message}"
        );
    }
}

/// A tenant claims an upload table, the way an upload does.
async fn claim_table_for(pool: &PgPool, tenant: &str) {
    let claimed = claim_table(
        pool,
        tenant.parse::<Uuid>().expect("a seeded tenant id"),
        BRONZE_TABLE,
        "upload-group-orders",
    )
    .await
    .expect("claim the upload table for the tenant");
    assert!(claimed, "the tenant must hold the claim");
}

/// `SEC-50`: a pipeline acts as its OWN tenant, so a pipeline of tenant B
/// may not read an upload table that tenant A claimed — the one path in
/// this service that can name another tenant's `bronze.*` table. The
/// refusal is `SEC-20`'s, and it comes before the statement reaches the
/// engine.
///
/// `SEC-50` R2: the status is 422, not 404. The route is called by the
/// orchestrator and by nobody else, and the orchestrator treats only 409
/// and 422 as final — a 404 would be retried as a transient failure.
#[tokio::test]
async fn a_pipeline_cannot_read_an_upload_table_another_tenant_claimed() {
    let (router, pool, cookie, engine) = app_with_engine().await;
    // The table belongs to the catalog's tenant; the pipeline belongs to
    // the other one.
    claim_table_for(&pool, CATALOG_TENANT).await;
    let id = seed_bronze_pipeline(
        &pool,
        Some(seeded_user_id(&pool, "sari@meridian.example").await),
        Some(OTHER_TENANT.parse::<Uuid>().expect("a seeded tenant id")),
    )
    .await;

    let (status, body) = compile(&router, &cookie, &id).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"].as_str(), Some(BRONZE_REFUSAL), "{body}");
    let requests = engine
        .received_requests()
        .await
        .expect("the mock engine records requests");
    assert!(
        requests.is_empty(),
        "the refusal precedes the engine: nothing may be asked: {requests:?}"
    );
}

/// The other half of the same rule: the tenant that HOLDS the table
/// reads it, and the pipeline's own tenant is the one that acts.
#[tokio::test]
async fn a_pipeline_reads_an_upload_table_its_own_tenant_claimed() {
    let (router, pool, cookie, _engine) = app_with_engine().await;
    claim_table_for(&pool, OTHER_TENANT).await;
    let id = seed_bronze_pipeline(
        &pool,
        Some(seeded_user_id(&pool, "sari@meridian.example").await),
        Some(OTHER_TENANT.parse::<Uuid>().expect("a seeded tenant id")),
    )
    .await;

    let (status, body) = compile(&router, &cookie, &id).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["sql"].as_str(), Some(BRONZE_SQL), "{body}");
}

/// `SEC-50` R3: a pipeline that belongs to no tenant is refused with its
/// OWN sentence — not the gate's table sentence, which would blame a
/// table for a pipeline that was never assigned a tenant — and with a
/// 409, which is final for the orchestrator.
#[tokio::test]
async fn a_pipeline_with_no_tenant_is_refused() {
    let (router, pool, cookie, _engine) = app_with_engine().await;
    claim_table_for(&pool, OTHER_TENANT).await;
    let id = seed_bronze_pipeline(
        &pool,
        Some(seeded_user_id(&pool, "sari@meridian.example").await),
        None,
    )
    .await;

    let (status, body) = compile(&router, &cookie, &id).await;

    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["error"].as_str(),
        Some(
            "This pipeline belongs to no tenant. An administrator assigns one with PUT /api/pipelines/{id}/tenant."
        ),
        "{body}"
    );
}

/// `SEC-50` R1 (review round 1, BLOCKER 1): an author holding the
/// unrestricted (`*:*`) grant reaches everything, so a pipeline of such an
/// author is not refused for a tenant it never had — here, a pipeline with
/// no tenant of its own, the state an operator meets on a pipeline created
/// before `0042_tenant_provisioning.sql` backfilled nothing.
///
/// Only that shape is checked here. A pipeline in a tenant the author is
/// not a member of is the same rule (`routes::query` checks the
/// unrestricted grant before it looks at the tenant at all), but this test
/// does not state it, and no CI harness produces it either: the G7 gate
/// joins its account to `meridian-group` before `POST /api/pipelines`, so
/// its pipeline is stored WITH that tenant (PR #281 review round 2 NIT).
#[tokio::test]
async fn a_pipeline_authored_by_an_unrestricted_principal_is_not_refused_for_its_tenant() {
    let (router, pool, cookie, _engine) = app_with_engine().await;
    claim_table_for(&pool, OTHER_TENANT).await;
    // `fajar` is the seeded Platform Admin: its role grants `*:*`.
    let id = seed_bronze_pipeline(
        &pool,
        Some(seeded_user_id(&pool, "fajar@meridian.example").await),
        None,
    )
    .await;

    let (status, body) = compile(&router, &cookie, &id).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["sql"].as_str(), Some(BRONZE_SQL), "{body}");
}

/// `SEC-50`: the author is applied as if they had sent the pipeline's
/// tenant in `X-Tenant`, so an author who left that tenant is refused —
/// the same sentence a header naming a foreign tenant gets.
///
/// `SEC-50` R2: the status is 422, not 404, for the same reason as the
/// cross-tenant refusal above.
#[tokio::test]
async fn an_author_who_left_the_pipelines_tenant_is_refused() {
    let (router, pool, cookie, _engine) = app_with_engine().await;
    claim_table_for(&pool, OTHER_TENANT).await;
    let author = seeded_user_id(&pool, "sari@meridian.example").await;
    let id = seed_bronze_pipeline(
        &pool,
        Some(author),
        Some(OTHER_TENANT.parse::<Uuid>().expect("a seeded tenant id")),
    )
    .await;
    // The author leaves the tenant the pipeline belongs to.
    sqlx::query("DELETE FROM app_user_tenant WHERE user_id = $1")
        .bind(author)
        .execute(&pool)
        .await
        .unwrap();

    let (status, body) = compile(&router, &cookie, &id).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"].as_str(), Some("tenant not found"), "{body}");
}

/// BLD-1 part 1 / D8: a join of two governed inputs comes back with BOTH
/// rewritten — the rewrite runs over the compiled statement, so every table
/// the definition reads is held to the author's policies, not only the first.
#[tokio::test]
async fn a_join_of_two_governed_inputs_comes_back_with_both_rewritten() {
    let (router, pool, cookie, _engine) = app().await;
    for table in ["serving.enforced_x", "serving.enforced_y"] {
        governance::create_policy(
            &pool,
            &CreatePolicyInput {
                name: format!("join-mask-{table}"),
                kind: "Row filter".to_owned(),
                subjects: "Analyst".to_owned(),
                resources: table.to_owned(),
                effect: "Permit with obligation".to_owned(),
                conditions: Some(
                    json!({"roles": ["Analyst"], "table": table, "mask": ["email"]}).to_string(),
                ),
                activate: true,
                owner: None,
            },
        )
        .await
        .unwrap();
    }
    let created = pipelines::create_pipeline(
        &pool,
        &CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: vec![
                pipelines::PipelineInput {
                    name: "left_t".to_owned(),
                    zone: "serving".to_owned(),
                    table: "enforced_x".to_owned(),
                },
                pipelines::PipelineInput {
                    name: "right_t".to_owned(),
                    zone: "serving".to_owned(),
                    table: "enforced_y".to_owned(),
                },
            ],
            steps: vec![pipelines::PipelineStep::Sql {
                name: "joined".to_owned(),
                sql: "SELECT a.email AS ea, b.email AS eb FROM left_t AS a \
                      JOIN right_t AS b ON a.email = b.email"
                    .to_owned(),
            }],
            name: "compile-join".to_owned(),
            kind: "batch".to_owned(),
            source_zone: "serving".to_owned(),
            source_table: "enforced_x".to_owned(),
            target_zone: "silver".to_owned(),
            target_table: "compile_join_out".to_owned(),
            schedule: "manual".to_owned(),
            description: None,
            incremental_column: None,
            transforms: Vec::new(),
            fbic_enabled: false,
            max_retries: None,
            owner: None,
            tenant_id: Some(first_tenant_of(&pool, "rina@meridian.example").await),
            depends_on: Vec::new(),
            connector_id: None,
            id: None,
            target_lag: None,
            run_as: Some(seeded_user_id(&pool, "rina@meridian.example").await),
        },
        None,
    )
    .await
    .unwrap();

    let (status, body) = compile(&router, &cookie, &created.id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sql = body["sql"].as_str().expect("a sql string");
    assert_eq!(
        sql.matches("replaceRegexpOne(toString(`email`)").count(),
        2,
        "both governed inputs must be masked: {sql}"
    );
}

/// D8: `readsIceberg` says whether the orchestrator must attach
/// `allow_database_iceberg` — true exactly when an input is Bronze.
#[tokio::test]
async fn reads_iceberg_is_true_only_with_a_bronze_input() {
    let (router, pool, cookie, _engine) = app().await;
    let serving = seed_pipeline(
        &pool,
        Some(seeded_user_id(&pool, "fajar@meridian.example").await),
        Some(first_tenant_of(&pool, "fajar@meridian.example").await),
    )
    .await;
    let (status, body) = compile(&router, &cookie, &serving).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["readsIceberg"], false, "{body}");

    let bronze = seed_bronze_pipeline(
        &pool,
        Some(seeded_user_id(&pool, "fajar@meridian.example").await),
        Some(first_tenant_of(&pool, "fajar@meridian.example").await),
    )
    .await;
    let (status, body) = compile(&router, &cookie, &bronze).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["readsIceberg"], true, "{body}");
}

/// BLD-1 part 1 review R1-B8: a SQL step is not today's shape, so it keeps
/// the `WITH` form — and the whole answer is pinned, not a substring.
#[tokio::test]
async fn a_sql_step_pipeline_compiles_to_the_with_form() {
    let (router, pool, cookie, _engine) = app().await;
    let id = seed_pipeline_reading(
        &pool,
        Some(seeded_user_id(&pool, "yoga@meridian.example").await),
        Some(first_tenant_of(&pool, "yoga@meridian.example").await),
        READS,
        FixtureStep::Sql("SELECT email FROM source"),
    )
    .await;

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["sql"].as_str(),
        Some(
            "WITH `source` AS (SELECT * FROM serving.`enforced_x`), `projected` AS \
             (SELECT email FROM source) SELECT * FROM `projected`"
        ),
        "{body}"
    );
    assert_eq!(body["readsIceberg"], false, "{body}");
    assert!(
        !body["sql"]
            .as_str()
            .unwrap_or_default()
            .contains("replaceRegexpOne"),
        "no obligation means no mask: {body}"
    );
}

/// BLD-1 part 1 review R1-B8: the mask sits where the column is read inside
/// a SQL step, and the unmasked projection is gone.
#[tokio::test]
async fn a_masked_column_inside_a_sql_step_comes_back_masked() {
    let (router, pool, cookie, _engine) = app().await;
    seed_mask(&pool, "Analyst").await;
    let id = seed_pipeline_reading(
        &pool,
        Some(seeded_user_id(&pool, "rina@meridian.example").await),
        Some(first_tenant_of(&pool, "rina@meridian.example").await),
        READS,
        FixtureStep::Sql("SELECT email FROM source"),
    )
    .await;

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sql = body["sql"].as_str().expect("a sql string");
    assert_eq!(
        sql.matches("replaceRegexpOne(toString(`email`)").count(),
        1,
        "{sql}"
    );
    assert!(sql.contains("FROM serving.`enforced_x`"), "{sql}");
}

/// R1-S4: a `transform`-step pipeline (today's shape) through the compile
/// route — the exact statement, and the mask where the column is read.
#[tokio::test]
async fn a_transform_step_pipeline_compiles_to_todays_statement() {
    let (router, pool, cookie, _engine) = app().await;
    seed_mask(&pool, "Analyst").await;
    let id = seed_pipeline_reading(
        &pool,
        Some(seeded_user_id(&pool, "rina@meridian.example").await),
        Some(first_tenant_of(&pool, "rina@meridian.example").await),
        READS,
        FixtureStep::SelectEmail,
    )
    .await;

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sql = body["sql"].as_str().expect("a sql string");
    // The rewrite wraps the source in a masked subquery and projects the
    // column from it, so the mask sits where the column is read and the
    // unmasked projection is gone.
    assert!(
        sql.contains("SELECT replaceRegexpOne(toString(`email`)"),
        "a transform step's column is masked where it is read: {sql}"
    );
    assert!(sql.contains("FROM serving.`enforced_x`"), "{sql}");
    assert!(
        !sql.contains("SELECT email FROM serving.`enforced_x`"),
        "the unmasked statement survived the rewrite: {sql}"
    );
}

/// R1-S4: a stored definition that does not compile answers the route's 422
/// with the item at fault named — never a parser's text (D7).
#[tokio::test]
async fn a_stored_definition_that_does_not_compile_is_422() {
    let (router, pool, cookie, _engine) = app().await;
    let id = seed_pipeline_reading(
        &pool,
        Some(seeded_user_id(&pool, "fajar@meridian.example").await),
        Some(first_tenant_of(&pool, "fajar@meridian.example").await),
        READS,
        // A qualified name in a step is refused by D6a, so this cannot be
        // stored through the API — which is the point: a row that an older
        // API (or a direct write) left behind is refused at run time.
        FixtureStep::Sql("SELECT * FROM silver.enforced_x"),
    )
    .await;

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let message = body["error"].as_str().expect("an error string");
    assert!(message.starts_with("steps[0]: "), "{message}");
    assert!(
        !message.contains("silver.enforced_x"),
        "the refusal must not echo the statement: {message}"
    );
}

// ── BLD-16 (BLD-1 part 2): the form kinds through the compile route ───

/// Security rule 2 (plan section 3): a run reads as the AUTHOR. A masked
/// column of an input, carried through a `join` form step, comes back
/// masked from the compile route — the form step goes into the same one
/// compiled statement, so the gate and the rewrite see the input's table
/// exactly as they do for a SQL step.
#[tokio::test]
async fn a_masked_column_carried_through_a_join_step_comes_back_masked() {
    let (router, pool, cookie, _engine) = app().await;
    seed_mask(&pool, "Analyst").await;
    let join = pipelines::PipelineStep::Join {
        name: "joined".to_owned(),
        left: "source".to_owned(),
        right: "source".to_owned(),
        join_type: "inner".to_owned(),
        on: vec![pipelines::JoinPair {
            left: "id".to_owned(),
            right: "id".to_owned(),
        }],
        columns: vec![
            pipelines::JoinColumn {
                side: "left".to_owned(),
                column: "id".to_owned(),
                name: String::new(),
            },
            pipelines::JoinColumn {
                side: "left".to_owned(),
                column: "email".to_owned(),
                name: String::new(),
            },
        ],
    };
    let id = seed_pipeline_reading(
        &pool,
        Some(seeded_user_id(&pool, "rina@meridian.example").await),
        Some(first_tenant_of(&pool, "rina@meridian.example").await),
        READS,
        FixtureStep::Steps(vec![join]),
    )
    .await;

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sql = body["sql"].as_str().expect("a sql string");
    assert!(
        sql.contains("INNER JOIN `source` AS `__right`"),
        "the join step compiled into the statement: {sql}"
    );
    assert!(
        sql.matches("replaceRegexpOne(toString(`email`)").count() >= 1,
        "the author's mask must reach the read the join carries: {sql}"
    );
    assert!(
        !sql.contains("SELECT `__left`.`email` AS `email` FROM `source` AS `__left`"),
        "an unmasked email survived the rewrite: {sql}"
    );
}

/// J7, the form twin of the join-of-two-governed-inputs case above: BOTH
/// governed inputs come back rewritten, because the join form step is
/// rendered into the one statement the rewrite walks.
#[tokio::test]
async fn a_join_of_two_governed_inputs_through_a_join_step_comes_back_with_both_rewritten() {
    let (router, pool, cookie, _engine) = app().await;
    for table in ["serving.enforced_x", "serving.enforced_y"] {
        governance::create_policy(
            &pool,
            &CreatePolicyInput {
                name: format!("join-form-mask-{table}"),
                kind: "Row filter".to_owned(),
                subjects: "Analyst".to_owned(),
                resources: table.to_owned(),
                effect: "Permit with obligation".to_owned(),
                conditions: Some(
                    json!({"roles": ["Analyst"], "table": table, "mask": ["email"]}).to_string(),
                ),
                activate: true,
                owner: None,
            },
        )
        .await
        .unwrap();
    }
    let join = pipelines::PipelineStep::Join {
        name: "joined".to_owned(),
        left: "left_t".to_owned(),
        right: "right_t".to_owned(),
        join_type: "inner".to_owned(),
        on: vec![pipelines::JoinPair {
            left: "email".to_owned(),
            right: "email".to_owned(),
        }],
        columns: vec![
            pipelines::JoinColumn {
                side: "left".to_owned(),
                column: "email".to_owned(),
                name: String::new(),
            },
            pipelines::JoinColumn {
                side: "right".to_owned(),
                column: "email".to_owned(),
                name: "email_2".to_owned(),
            },
        ],
    };
    let created = pipelines::create_pipeline(
        &pool,
        &CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: vec![
                pipelines::PipelineInput {
                    name: "left_t".to_owned(),
                    zone: "serving".to_owned(),
                    table: "enforced_x".to_owned(),
                },
                pipelines::PipelineInput {
                    name: "right_t".to_owned(),
                    zone: "serving".to_owned(),
                    table: "enforced_y".to_owned(),
                },
            ],
            steps: vec![join],
            name: "compile-join-form".to_owned(),
            kind: "batch".to_owned(),
            source_zone: "serving".to_owned(),
            source_table: "enforced_x".to_owned(),
            target_zone: "silver".to_owned(),
            target_table: "compile_join_form_out".to_owned(),
            schedule: "manual".to_owned(),
            description: None,
            incremental_column: None,
            transforms: Vec::new(),
            fbic_enabled: false,
            max_retries: None,
            owner: None,
            tenant_id: Some(first_tenant_of(&pool, "rina@meridian.example").await),
            depends_on: Vec::new(),
            connector_id: None,
            id: None,
            target_lag: None,
            run_as: Some(seeded_user_id(&pool, "rina@meridian.example").await),
        },
        None,
    )
    .await
    .unwrap();

    let (status, body) = compile(&router, &cookie, &created.id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sql = body["sql"].as_str().expect("a sql string");
    assert_eq!(
        sql.matches("replaceRegexpOne(toString(`email`)").count(),
        2,
        "both governed inputs must be masked through the form join: {sql}"
    );
}

/// J7 / `DATA-57` D9: a pipeline with a form step compiles to the `WITH`
/// form, which the lineage mapper now reads, so its statement is noted like
/// every other compiled statement. What the mapper cannot prove is stored
/// as a partial row with its reason, never a guessed edge.
#[tokio::test]
async fn a_form_step_pipeline_is_noted_for_column_lineage() {
    let (router, pool, cookie, _engine) = app().await;
    let join = pipelines::PipelineStep::Join {
        name: "joined".to_owned(),
        left: "source".to_owned(),
        right: "source".to_owned(),
        join_type: "inner".to_owned(),
        on: vec![pipelines::JoinPair {
            left: "id".to_owned(),
            right: "id".to_owned(),
        }],
        columns: vec![pipelines::JoinColumn {
            side: "left".to_owned(),
            column: "id".to_owned(),
            name: String::new(),
        }],
    };
    let id = seed_pipeline_reading(
        &pool,
        Some(seeded_user_id(&pool, "fajar@meridian.example").await),
        Some(first_tenant_of(&pool, "fajar@meridian.example").await),
        READS,
        FixtureStep::Steps(vec![join]),
    )
    .await;

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let noted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM column_lineage_pending WHERE pipeline_id = $1")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        noted, 1,
        "every compiled statement is noted for column lineage (DATA-57 D9)"
    );
}

// ── BLD-17 S1-T4: the compile answer carries the published statements ───

fn published_step(step: &str, zone: &str, table: &str) -> pipelines::PublishedStep {
    pipelines::PublishedStep {
        step: step.to_owned(),
        zone: zone.to_owned(),
        table: table.to_owned(),
    }
}

/// Two steps over one input, so `paid` is not the last step and can be
/// published (P1).
fn published_fixture_steps() -> Vec<pipelines::PipelineStep> {
    vec![
        pipelines::PipelineStep::Transform {
            name: "paid".to_owned(),
            reads: "source".to_owned(),
            transforms: vec!["select(email)".to_owned()],
        },
        pipelines::PipelineStep::Transform {
            name: "final".to_owned(),
            reads: "paid".to_owned(),
            transforms: vec!["select(email)".to_owned()],
        },
    ]
}

/// A stored pipeline with a published step, seeded through the store (the
/// save route is `pipeline_definition_save.rs`'s subject; these tests are
/// about what the compile answer says for a stored definition).
async fn seed_published_pipeline(
    pool: &PgPool,
    run_as: Option<Uuid>,
    tenant_id: Option<Uuid>,
    reads: (&str, &str),
    published: Vec<pipelines::PublishedStep>,
    on_column_change: &str,
) -> String {
    let name = format!("compile-published-{}", Uuid::new_v4());
    let created = pipelines::create_pipeline(
        pool,
        &CreatePipelineInput {
            published,
            on_column_change: on_column_change.to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: vec![pipelines::PipelineInput {
                name: "source".to_owned(),
                zone: reads.0.to_owned(),
                table: reads.1.to_owned(),
            }],
            steps: published_fixture_steps(),
            name: name.clone(),
            kind: "batch".to_owned(),
            source_zone: reads.0.to_owned(),
            source_table: reads.1.to_owned(),
            target_zone: "silver".to_owned(),
            target_table: safe_test_target_table(&name),
            schedule: "0 3 * * *".to_owned(),
            description: None,
            incremental_column: None,
            transforms: Vec::new(),
            fbic_enabled: false,
            max_retries: None,
            owner: None,
            tenant_id,
            depends_on: Vec::new(),
            connector_id: None,
            id: None,
            run_as,
            target_lag: None,
        },
        run_as,
    )
    .await
    .unwrap();
    created.id
}

/// D4: the answer lists each published step with its own statement, and that
/// statement is rewritten as the author — the mask that governs the input is
/// in the published SQL too, so the table cannot hold the clear value.
#[tokio::test]
async fn the_compile_answer_lists_each_published_step_rewritten_as_the_author() {
    let (router, pool, cookie, _engine) = app().await;
    seed_mask(&pool, "Analyst").await;
    let id = seed_published_pipeline(
        &pool,
        Some(seeded_user_id(&pool, "rina@meridian.example").await),
        Some(first_tenant_of(&pool, "rina@meridian.example").await),
        READS,
        vec![published_step("paid", "silver", "compile_published_paid")],
        "add",
    )
    .await;

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let published = body["published"].as_array().expect("a published list");
    assert_eq!(published.len(), 1, "{body}");
    assert_eq!(published[0]["step"], "paid");
    assert_eq!(published[0]["zone"], "silver");
    assert_eq!(published[0]["table"], "compile_published_paid");
    let sql = published[0]["sql"].as_str().expect("a published sql");
    assert!(
        sql.contains("replaceRegexpOne(toString(`email`)"),
        "the published statement must carry the author's mask: {sql}"
    );
    assert!(
        !sql.contains(SQL),
        "the unmasked statement survived in the published sql: {sql}"
    );
    // P5: the statement stops at its step — the later `final` step is not in
    // it, so the table holds `paid`'s rows.
    assert!(
        !sql.contains("`final`"),
        "the published statement must stop at its step: {sql}"
    );
}

/// D4: a pipeline with no published step answers an empty list and its stored
/// column choice.
#[tokio::test]
async fn a_pipeline_with_no_published_step_answers_an_empty_list_and_its_choice() {
    let (router, pool, cookie, _engine) = app().await;
    let id = seed_published_pipeline(
        &pool,
        Some(seeded_user_id(&pool, "fajar@meridian.example").await),
        Some(first_tenant_of(&pool, "fajar@meridian.example").await),
        READS,
        Vec::new(),
        "fail",
    )
    .await;

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["published"], json!([]), "{body}");
    assert_eq!(body["onColumnChange"], "fail", "{body}");
}

/// D4: `readsIceberg` is per entry — a published step over a Silver input
/// says `false` even when the output's own answer is the same.
#[tokio::test]
async fn a_published_step_that_reads_no_bronze_input_says_reads_iceberg_false() {
    let (router, pool, cookie, _engine) = app().await;
    let id = seed_published_pipeline(
        &pool,
        Some(seeded_user_id(&pool, "fajar@meridian.example").await),
        Some(first_tenant_of(&pool, "fajar@meridian.example").await),
        READS,
        vec![published_step(
            "paid",
            "silver",
            "compile_published_serving",
        )],
        "add",
    )
    .await;

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["readsIceberg"], false, "{body}");
    assert_eq!(body["published"][0]["readsIceberg"], false, "{body}");
}

/// D4: a stored published step that no longer compiles refuses the whole
/// answer with 422, naming the entry.
#[tokio::test]
async fn a_published_step_that_no_longer_compiles_refuses_the_whole_compile_with_422() {
    let (router, pool, cookie, _engine) = app().await;
    let id = seed_published_pipeline(
        &pool,
        Some(seeded_user_id(&pool, "fajar@meridian.example").await),
        Some(first_tenant_of(&pool, "fajar@meridian.example").await),
        READS,
        vec![published_step("paid", "silver", "compile_published_stale")],
        "add",
    )
    .await;
    // A row an older API (or a direct write) left behind: the entry names a
    // step the definition no longer holds.
    sqlx::query("UPDATE pipeline_definition SET published = $1::jsonb WHERE id = $2")
        .bind(
            json!([{"step": "missing", "zone": "silver", "table": "compile_published_stale"}])
                .to_string(),
        )
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // The compile refuses at the entry, with the compiler's own sentence for
    // a name it cannot stop at — never the engine's text.
    assert_eq!(
        body["error"], "published[0]: upTo must name an input or a step of this pipeline",
        "{body}"
    );
}

/// BLD-22 / LH-EXTRA-16: `POST /api/pipelines/runnable/{id}/compile` includes
/// the live `target` (`zone` + `table`) alongside the compiled SQL so an
/// orchestrator running from a cached catalog never writes into a stale table.
#[tokio::test]
async fn compile_pipeline_returns_live_target_zone_and_table() {
    let (router, pool, cookie, _engine) = app().await;
    let tenant = first_tenant_of(&pool, "fajar@meridian.example").await;
    let id = seed_pipeline(
        &pool,
        Some(seeded_user_id(&pool, "fajar@meridian.example").await),
        Some(tenant),
    )
    .await;
    let def = pipelines::get_definition(&pool, &id)
        .await
        .expect("get_definition")
        .expect("seeded pipeline definition");

    let (status, body) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["target"]["zone"].as_str(),
        Some(def.target_zone.as_str()),
        "{body}"
    );
    assert_eq!(
        body["target"]["table"].as_str(),
        Some(def.target_table.as_str()),
        "{body}"
    );
}

/// BLD-22 review fix (SHOULD-FIX S1): `POST /api/pipelines/runnable/{id}/compile`
/// returns the live incremental settings (`kind`, `incrementalColumn`,
/// `incrementalStrategy`, `partitionGranularity`, `lookbackHours`) alongside
/// `target`, reflecting updates made after code-location load so a cached
/// catalog never applies stale merge/partition rules to newly compiled SQL.
#[tokio::test]
async fn compile_pipeline_returns_live_incremental_settings_after_update() {
    let (router, pool, cookie, _engine) = app().await;
    let tenant = first_tenant_of(&pool, "fajar@meridian.example").await;
    let id = seed_pipeline(
        &pool,
        Some(seeded_user_id(&pool, "fajar@meridian.example").await),
        Some(tenant),
    )
    .await;

    // Initial compile reflects the seeded batch defaults.
    let (status, initial) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::OK, "{initial}");
    assert_eq!(initial["kind"].as_str(), Some("batch"), "{initial}");
    assert!(initial["incrementalColumn"].is_null(), "{initial}");
    assert_eq!(
        initial["incrementalStrategy"].as_str(),
        Some("append"),
        "{initial}"
    );
    assert_eq!(
        initial["partitionGranularity"].as_str(),
        Some("day"),
        "{initial}"
    );
    assert_eq!(initial["lookbackHours"].as_i64(), Some(0), "{initial}");

    // Update the pipeline to incremental with partition_replace + lookback.
    let def = pipelines::get_definition(&pool, &id)
        .await
        .expect("get_definition")
        .expect("seeded definition");
    pipelines::update_pipeline(
        &pool,
        &id,
        &pipelines::UpdatePipelineInput {
            kind: "incremental".to_owned(),
            source_zone: def.source_zone,
            source_table: def.source_table,
            incremental_column: Some("updated_at".to_owned()),
            incremental_strategy: "partition_replace".to_owned(),
            partition_granularity: "month".to_owned(),
            lookback_hours: 48,
            transforms: def.transforms,
            inputs: def.inputs,
            steps: def.steps,
            published: None,
            on_column_change: None,
            fbic_enabled: def.fbic_enabled,
            target_zone: def.target_zone,
            target_table: def.target_table,
            schedule: "manual".to_owned(),
            owner: None,
            description: None,
            max_retries: None,
            depends_on: None,
            connector_id: pipelines::ConnectorChange::Keep,
            run_as: pipelines::RunAsChange::Keep,
        },
        None,
    )
    .await
    .expect("update pipeline incremental settings");

    let (status, updated) = compile(&router, &cookie, &id).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["kind"].as_str(), Some("incremental"), "{updated}");
    assert_eq!(
        updated["incrementalColumn"].as_str(),
        Some("updated_at"),
        "{updated}"
    );
    assert_eq!(
        updated["incrementalStrategy"].as_str(),
        Some("partition_replace"),
        "{updated}"
    );
    assert_eq!(
        updated["partitionGranularity"].as_str(),
        Some("month"),
        "{updated}"
    );
    assert_eq!(updated["lookbackHours"].as_i64(), Some(48), "{updated}");
}
