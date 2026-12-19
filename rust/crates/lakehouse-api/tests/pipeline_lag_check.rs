//! HTTP-level tests for `POST /api/pipelines/runnable/{id}/lag-check`
//! (BLD-2 plan D5): who may ask, and what an honest answer looks like when
//! nothing can be measured.
//!
//! The decision arithmetic itself is proven in
//! `src/pipeline_lag.rs`'s own tests, where the token reader and the
//! orchestrator can both be handed a fixed answer. What is left for the
//! HTTP surface is the part a unit test cannot reach: the policy row, the
//! orchestrator-only gate, and the refusal shape for an id the caller may
//! not see. An id that exists in another tenant and an id that has never
//! existed must be indistinguishable — the same 404 body, not a 403 for
//! one and a 404 for the other.
//!
//! `ClickHouse` and Lakekeeper stay dead (`127.0.0.1:1`, see
//! `tests/common`), so the one 200 this file asserts is the honest one: a
//! pipeline whose input cannot be read is `not_measured`, never `met` and
//! never a run.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use lakehouse_auth::Secret;
use serde_json::Value;
use tower::ServiceExt;

use common::{TestApp, create_principal_with_permissions, session_cookie_for_user, spin_up};
use lakehouse_store::pipelines::{self, CreatePipelineInput, TargetLag};
use sqlx::PgPool;
use uuid::Uuid;

/// A service credential for the orchestrator, seeded the way
/// `main::bootstrap_*` does: an identity with no scopes plus its token.
async fn seed_orchestrator(pool: &PgPool, token: &str) {
    let identity = lakehouse_store::identity::create_service_identity(
        pool,
        &lakehouse_store::identity::CreateServiceIdentityInput {
            name: format!("lag-check-{}", uuid::Uuid::new_v4().simple()),
            // The same scope production gives
            // `bootstrap_pipeline_run_service`'s identity: enough to clear
            // the route's `pipeline:read` policy floor.
            scopes: vec!["pipeline:read".to_owned()],
            environment: "test".to_owned(),
        },
    )
    .await
    .expect("seed the orchestrator service identity");
    let id: Uuid = identity.id.parse().expect("a UUID service-identity id");
    lakehouse_auth::service_token::ensure_service_credential(
        pool,
        id,
        &Secret::new(token.to_owned()),
    )
    .await
    .expect("seed the orchestrator credential");
}

async fn lag_check(app: &TestApp, id: &str, headers: &[(&str, String)]) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(format!("/api/pipelines/runnable/{id}/lag-check"));
    for (name, value) in headers {
        builder = builder.header(*name, value.clone());
    }
    let response = app
        .router
        .clone()
        .oneshot(builder.body(Body::empty()).expect("build request"))
        .await
        .expect("the router answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("read body");
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, body)
}

async fn seed_lagged_pipeline(pool: &PgPool, name: &str, minutes: i32) -> String {
    let created = pipelines::create_pipeline(
        pool,
        &CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            name: name.to_owned(),
            kind: "batch".to_owned(),
            source_zone: "bronze".to_owned(),
            source_table: "orders".to_owned(),
            incremental_column: None,
            transforms: Vec::new(),
            fbic_enabled: false,
            target_zone: "silver".to_owned(),
            target_table: "orders_clean".to_owned(),
            schedule: "manual".to_owned(),
            owner: None,
            description: None,
            max_retries: None,
            tenant_id: None,
            depends_on: Vec::new(),
            connector_id: None,
            id: None,
            target_lag: Some(TargetLag::Lag { minutes }),
            // BLD-1 / D1: this test is about the lag check, not about who
            // the pipeline reads as.
            run_as: None,
        },
        None,
    )
    .await
    .expect("seed a pipeline with a target lag");
    pipelines::set_status(pool, &created.id, "ready")
        .await
        .expect("mark it ready")
        .expect("the row comes back");
    created.id
}

/// A user holding `pipeline:read` is authenticated but is NOT the
/// orchestrator: the policy row is only a floor, and the handler refuses.
#[tokio::test]
async fn a_pipeline_read_holder_is_refused_the_lag_check() {
    let app = spin_up().await;
    let user = create_principal_with_permissions(&app.pool, "pipeline:read").await;
    let cookie = session_cookie_for_user(&app.pool, user).await;
    let id = seed_lagged_pipeline(&app.pool, "lag-read-holder", 10).await;

    let (status, _) = lag_check(&app, &id, &[("cookie", cookie)]).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "only the orchestrator may ask whether a pipeline is behind"
    );
}

/// A pipeline in another tenant and a pipeline that has never existed must
/// be the same answer, for the one caller shape that is admitted but not
/// cross-tenant: a Platform Admin acting inside one tenant (`X-Tenant`).
/// Everyone else is refused earlier with an id-independent 403, so this
/// route cannot be used to learn whether an id exists at all.
#[tokio::test]
async fn another_tenants_pipeline_and_an_unknown_id_answer_the_same_404() {
    let app = spin_up().await;
    let tenant_a = provision_tenant(&app.pool, "lag-a").await;
    let tenant_b = provision_tenant(&app.pool, "lag-b").await;

    let theirs = pipelines::create_pipeline(
        &app.pool,
        &CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            name: format!("lag-theirs-{}", uuid::Uuid::new_v4().simple()),
            kind: "batch".to_owned(),
            source_zone: "bronze".to_owned(),
            source_table: "orders".to_owned(),
            incremental_column: None,
            transforms: Vec::new(),
            fbic_enabled: false,
            target_zone: "silver".to_owned(),
            target_table: "orders_clean".to_owned(),
            schedule: "manual".to_owned(),
            owner: None,
            description: None,
            max_retries: None,
            tenant_id: Some(tenant_b),
            depends_on: Vec::new(),
            connector_id: None,
            id: None,
            target_lag: Some(TargetLag::Lag { minutes: 10 }),
            // BLD-1 / D1: this test is about tenant scoping, not about who
            // the pipeline reads as.
            run_as: None,
        },
        None,
    )
    .await
    .expect("seed another tenant's pipeline");

    // The admin must belong to the tenant it acts as: `X-Tenant` is a
    // selection among the caller's OWN tenants, never a grant.
    sqlx::query(
        "INSERT INTO app_user_tenant (user_id, tenant_id) \
         SELECT id, $1 FROM app_user WHERE email = 'fajar@meridian.example'",
    )
    .bind(tenant_a)
    .execute(&app.pool)
    .await
    .expect("attach the platform admin to the tenant");
    let admin = common::session_cookie_for_seeded_user(&app.pool, "fajar@meridian.example").await;
    let headers = vec![
        ("cookie", admin.clone()),
        ("x-tenant", tenant_a.to_string()),
    ];
    let (foreign_status, foreign_body) = lag_check(&app, &theirs.id, &headers).await;
    let (unknown_status, unknown_body) = lag_check(&app, "pl-never-existed", &headers).await;

    assert_eq!(foreign_status, StatusCode::NOT_FOUND);
    assert_eq!(
        foreign_status, unknown_status,
        "another tenant's pipeline and an unknown id must be indistinguishable"
    );
    // Both bodies name ONLY the id the caller sent (which it already
    // knows); neither mentions the other pipeline, so the difference
    // carries no information.
    assert_eq!(
        foreign_body["error"].as_str(),
        Some(format!("Pipeline {} not found", theirs.id).as_str())
    );
    assert_eq!(
        unknown_body["error"].as_str(),
        Some("Pipeline pl-never-existed not found")
    );
}

async fn provision_tenant(pool: &PgPool, prefix: &str) -> Uuid {
    let tenant = lakehouse_store::identity::create_tenant(
        pool,
        &lakehouse_store::identity::CreateTenantInput {
            name: prefix.to_owned(),
            slug: format!("{prefix}-{}", uuid::Uuid::new_v4().simple()),
            plan: "starter".to_owned(),
            residency: "in-region".to_owned(),
        },
    )
    .await
    .expect("create a tenant");
    tenant.id.parse().expect("a UUID tenant id")
}

/// With the orchestrator's own credentials and every upstream dead, the
/// check answers `not_measured` — not `met`, not a run. This is the AC5
/// shape at the HTTP boundary.
#[tokio::test]
async fn the_orchestrator_gets_not_measured_when_the_input_cannot_be_read() {
    let app = spin_up().await;
    let token = "lag-check-orchestrator-token";
    seed_orchestrator(&app.pool, token).await;
    let id = seed_lagged_pipeline(&app.pool, "lag-not-measured", 5).await;

    let (status, body) =
        lag_check(&app, &id, &[("authorization", format!("Bearer {token}"))]).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["decision"], "wait",
        "nothing may be requested on a guess"
    );
    assert_eq!(body["status"], "not_measured");
    assert_eq!(body["lagSeconds"], Value::Null);
    assert_eq!(
        body["targetSeconds"], 300,
        "the target is reported in seconds"
    );
    assert_eq!(body["reason"], "an input could not be read");
    let job = body["jobName"].as_str().expect("a job name");
    assert!(
        job.starts_with("authored__") && !job.contains('-'),
        "the job name is the pipeline's Dagster-safe name, got {job:?}"
    );

    // And the state row says the same thing, so the page cannot disagree
    // with the answer the orchestrator was given.
    let stored = pipelines::get_lag_state(&app.pool, &id)
        .await
        .expect("read the lag state")
        .expect("the check wrote a row");
    assert_eq!(stored.last_status.as_deref(), Some("not_measured"));
    assert_eq!(stored.behind_streak, 0);
    assert_eq!(stored.requested_run_key, None);
}

/// A `Dagster`-native job name is not an authored pipeline: the same 404
/// as an unknown authored id, never a check against a job the database
/// knows nothing about.
#[tokio::test]
async fn a_dagster_native_job_name_is_not_checked() {
    let app = spin_up().await;
    let token = "lag-check-native-token";
    seed_orchestrator(&app.pool, token).await;

    let (status, body) = lag_check(
        &app,
        "ingest_job",
        &[("authorization", format!("Bearer {token}"))],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "Pipeline ingest_job not found");
}

/// BLD-2 review R2 SHOULD-FIX 2: A pipeline with no target lag configured
/// returns wait with `not_measured` and does not touch `pipeline_lag_state` even if source is unparseable.
#[tokio::test]
async fn unparseable_source_with_no_target_lag_does_not_persist_state() {
    let app = spin_up().await;
    let token = "lag-check-token-no-target";
    seed_orchestrator(&app.pool, token).await;

    let created = pipelines::create_pipeline(
        &app.pool,
        &CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            name: "no-target-unparseable".to_owned(),
            kind: "batch".to_owned(),
            source_zone: "bronze".to_owned(),
            source_table: "orders".to_owned(),
            incremental_column: None,
            transforms: Vec::new(),
            fbic_enabled: false,
            target_zone: "silver".to_owned(),
            target_table: "out".to_owned(),
            schedule: "manual".to_owned(),
            owner: None,
            description: None,
            max_retries: None,
            tenant_id: None,
            depends_on: Vec::new(),
            connector_id: None,
            id: None,
            target_lag: None,
            run_as: None,
        },
        None,
    )
    .await
    .expect("create pipeline");

    sqlx::query("UPDATE pipeline_definition SET source = 'invalid' WHERE id = $1")
        .bind(&created.id)
        .execute(&app.pool)
        .await
        .expect("corrupt source");

    let (status, body) = lag_check(
        &app,
        &created.id,
        &[("authorization", format!("Bearer {token}"))],
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["decision"], "wait");
    assert_eq!(body["reason"], "pipeline has no target lag configured");

    let stored = pipelines::get_lag_state(&app.pool, &created.id)
        .await
        .expect("get lag state");
    assert!(
        stored.is_none(),
        "no state should be recorded when pipeline has no target lag"
    );
}

/// BLD-2 review R2 SHOULD-FIX 2 (BLD-1 part 1 / D11 moved the read to
/// `input_tables`): an unreadable input preserves the existing row
/// (consumed tokens, requested run key, request attempt) and records `not_measured`.
#[tokio::test]
async fn unparseable_source_preserves_existing_state() {
    let app = spin_up().await;
    let token = "lag-check-token-unparseable";
    seed_orchestrator(&app.pool, token).await;
    let id = seed_lagged_pipeline(&app.pool, "unparseable-preserve", 10).await;

    let now = time::OffsetDateTime::now_utc();
    let initial_update = lakehouse_store::pipelines::LagStateUpdate {
        pipeline_id: id.clone(),
        tenant_id: None,
        consumed_tokens: Some(serde_json::json!({"bronze.orders": "fp:1"})),
        consumed_at: Some(now),
        pending_since: Some(now),
        requested_run_key: Some("pl-run-key:0".to_owned()),
        requested_tokens: Some(serde_json::json!({"bronze.orders": "fp:1"})),
        requested_at: Some(now),
        request_attempt: 2,
        last_check_at: now,
        last_status: "behind".to_owned(),
        behind_streak: 2,
    };
    pipelines::upsert_lag_state(&app.pool, &initial_update)
        .await
        .expect("seed initial state");

    // BLD-1 part 1 / D11: the reader asks `input_tables`, so that is the
    // column that has to be unreadable for this case to exist at all.
    sqlx::query("UPDATE pipeline_definition SET input_tables = ARRAY['invalid'] WHERE id = $1")
        .bind(&id)
        .execute(&app.pool)
        .await
        .expect("corrupt source");

    let (status, body) =
        lag_check(&app, &id, &[("authorization", format!("Bearer {token}"))]).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["decision"], "wait");
    assert_eq!(body["status"], "not_measured");
    assert_eq!(
        body["reason"],
        "pipeline source is not a valid <zone>.<table> location"
    );

    let stored = pipelines::get_lag_state(&app.pool, &id)
        .await
        .expect("read lag state")
        .expect("state exists");
    assert_eq!(stored.last_status.as_deref(), Some("not_measured"));
    assert_eq!(stored.behind_streak, 0);
    assert_eq!(
        stored.request_attempt, 2,
        "request_attempt must be preserved"
    );
    assert_eq!(
        stored.requested_run_key.as_deref(),
        Some("pl-run-key:0"),
        "requested_run_key must be preserved"
    );
    assert!(
        stored.consumed_tokens.is_some(),
        "consumed_tokens must be preserved"
    );
}

/// Token reader that mutates `pipeline_lag_state` in `PostgreSQL` during
/// Phase 2 (strictly after Phase 1 commits and before Phase 3 locks the rows),
/// deterministically exercising the BLD-22 Phase 1 -> Phase 3 concurrency gap.
struct ConcurrentWriterTokenReader {
    pool: PgPool,
    concurrent_update: lakehouse_store::pipelines::LagStateUpdate,
    token_value: String,
    applied: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl lakehouse_api::pipeline_lag::LagTokenReader for ConcurrentWriterTokenReader {
    async fn token(
        &self,
        _input: &lakehouse_api::pipeline_lag::InputTable,
    ) -> Result<Option<String>, lakehouse_api::pipeline_lag::TokenError> {
        if !self.applied.swap(true, std::sync::atomic::Ordering::SeqCst) {
            pipelines::upsert_lag_state(&self.pool, &self.concurrent_update)
                .await
                .expect("concurrent writer upsert during Phase 2");
        }
        Ok(Some(self.token_value.clone()))
    }
}

async fn mock_dagster_empty() -> (lakehouse_dagster::DgClient, wiremock::MockServer) {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": {
                    "pipelineRunsOrError": { "__typename": "Runs", "results": [] },
                    "runsOrError": { "__typename": "Runs", "results": [] },
                }
            })),
        )
        .mount(&server)
        .await;
    (
        lakehouse_dagster::DgClient::new(format!("{}/graphql", server.uri())),
        server,
    )
}

/// BLD-22 review fix (BLOCKER B1): if another writer updates a pipeline's
/// `pipeline_lag_state` row between Phase 1's snapshot read and Phase 3's
/// locked write, Phase 3 detects the mismatch, rolls back without applying its
/// stale staged update, returns a classified `"superseded"` `Wait` outcome,
/// and leaves the concurrent writer's newer row intact.
#[sqlx::test(migrations = "../../migrations")]
async fn phase3_skips_stale_write_when_lag_state_changes_between_phase1_and_phase3(pool: PgPool) {
    let tenant_id = provision_tenant(&pool, "lag-b1-race").await;
    let pipeline = pipelines::create_pipeline(
        &pool,
        &CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            name: "lag-b1-existing".to_owned(),
            kind: "batch".to_owned(),
            source_zone: "bronze".to_owned(),
            source_table: "orders".to_owned(),
            incremental_column: None,
            transforms: Vec::new(),
            fbic_enabled: false,
            target_zone: "silver".to_owned(),
            target_table: "orders_clean".to_owned(),
            schedule: "manual".to_owned(),
            owner: None,
            description: None,
            max_retries: None,
            tenant_id: Some(tenant_id),
            depends_on: Vec::new(),
            connector_id: None,
            id: Some("pl-b1-existing".to_owned()),
            target_lag: Some(TargetLag::Lag { minutes: 10 }),
            run_as: None,
        },
        None,
    )
    .await
    .expect("create pipeline");

    let t0 = time::OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(10_000);
    let t_concurrent = t0 + time::Duration::seconds(15);
    let t_check = t0 + time::Duration::seconds(30);

    // Seed Phase 1 initial state.
    pipelines::upsert_lag_state(
        &pool,
        &pipelines::LagStateUpdate {
            pipeline_id: pipeline.id.clone(),
            tenant_id: Some(tenant_id),
            consumed_tokens: Some(serde_json::json!({"bronze.orders": "snap-1"})),
            consumed_at: Some(t0),
            pending_since: None,
            requested_run_key: None,
            requested_tokens: None,
            requested_at: None,
            request_attempt: 0,
            last_check_at: t0,
            last_status: "met".to_owned(),
            behind_streak: 0,
        },
    )
    .await
    .expect("seed phase 1 state");

    // Concurrent writer commits a newer state during Phase 2.
    let newer_update = pipelines::LagStateUpdate {
        pipeline_id: pipeline.id.clone(),
        tenant_id: Some(tenant_id),
        consumed_tokens: Some(serde_json::json!({"bronze.orders": "snap-99"})),
        consumed_at: Some(t_concurrent),
        pending_since: None,
        requested_run_key: Some("lag:pl-b1-existing:concurrent:0".to_owned()),
        requested_tokens: Some(serde_json::json!({"bronze.orders": "snap-100"})),
        requested_at: Some(t_concurrent),
        request_attempt: 1,
        last_check_at: t_concurrent,
        last_status: "met".to_owned(),
        behind_streak: 0,
    };
    let reader = ConcurrentWriterTokenReader {
        pool: pool.clone(),
        concurrent_update: newer_update.clone(),
        token_value: "snap-2".to_owned(),
        applied: std::sync::atomic::AtomicBool::new(false),
    };
    let (dagster, _server) = mock_dagster_empty().await;
    let inputs = vec![lakehouse_api::pipeline_lag::InputTable {
        zone: "bronze".to_owned(),
        table: "orders".to_owned(),
    }];

    let outcome = lakehouse_api::pipeline_lag::run_lag_check(
        &pool, &dagster, &reader, &pipeline, &inputs, t_check,
    )
    .await
    .expect("superseded lag check returns Ok(Wait), not an error");

    assert_eq!(
        outcome.decision,
        lakehouse_api::pipeline_lag::Decision::Wait
    );
    assert_eq!(outcome.run_key, None);
    assert_eq!(outcome.behind_streak, 0);
    assert!(
        outcome
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("superseded")),
        "expected classified superseded reason, got {:?}",
        outcome.reason
    );

    // The concurrent writer's newer row must survive intact — not clobbered by Phase 2's stale decision.
    let stored = pipelines::get_lag_state(&pool, &pipeline.id)
        .await
        .expect("read lag state")
        .expect("row still exists");
    assert_eq!(
        stored.consumed_tokens,
        Some(serde_json::json!({"bronze.orders": "snap-99"}))
    );
    assert_eq!(
        stored.requested_run_key.as_deref(),
        Some("lag:pl-b1-existing:concurrent:0")
    );
    assert_eq!(stored.request_attempt, 1);
    assert_eq!(stored.last_check_at, Some(t_concurrent));
}

/// BLD-22 review fix (BLOCKER B1 + SHOULD-FIX S4): when no `pipeline_lag_state`
/// row exists in Phase 1 (`None` in snapshot) and a concurrent writer inserts a
/// fresh row before Phase 3, Phase 3 detects `None != Some(...)`, rolls back,
/// and preserves the newly inserted row intact.
#[sqlx::test(migrations = "../../migrations")]
async fn phase3_skips_stale_write_when_row_is_inserted_between_phase1_and_phase3(pool: PgPool) {
    let tenant_id = provision_tenant(&pool, "lag-b1-insert").await;
    let pipeline = pipelines::create_pipeline(
        &pool,
        &CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            name: "lag-b1-fresh".to_owned(),
            kind: "batch".to_owned(),
            source_zone: "bronze".to_owned(),
            source_table: "orders".to_owned(),
            incremental_column: None,
            transforms: Vec::new(),
            fbic_enabled: false,
            target_zone: "silver".to_owned(),
            target_table: "orders_clean".to_owned(),
            schedule: "manual".to_owned(),
            owner: None,
            description: None,
            max_retries: None,
            tenant_id: Some(tenant_id),
            depends_on: Vec::new(),
            connector_id: None,
            id: Some("pl-b1-fresh".to_owned()),
            target_lag: Some(TargetLag::Lag { minutes: 10 }),
            run_as: None,
        },
        None,
    )
    .await
    .expect("create pipeline");

    let t_concurrent = time::OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(20_000);
    let t_check = t_concurrent + time::Duration::seconds(10);

    let concurrent_insert = pipelines::LagStateUpdate {
        pipeline_id: pipeline.id.clone(),
        tenant_id: Some(tenant_id),
        consumed_tokens: Some(serde_json::json!({"bronze.orders": "snap-inserted"})),
        consumed_at: Some(t_concurrent),
        pending_since: None,
        requested_run_key: None,
        requested_tokens: None,
        requested_at: None,
        request_attempt: 0,
        last_check_at: t_concurrent,
        last_status: "met".to_owned(),
        behind_streak: 0,
    };
    let reader = ConcurrentWriterTokenReader {
        pool: pool.clone(),
        concurrent_update: concurrent_insert,
        token_value: "snap-stale".to_owned(),
        applied: std::sync::atomic::AtomicBool::new(false),
    };
    let (dagster, _server) = mock_dagster_empty().await;
    let inputs = vec![lakehouse_api::pipeline_lag::InputTable {
        zone: "bronze".to_owned(),
        table: "orders".to_owned(),
    }];

    let outcome = lakehouse_api::pipeline_lag::run_lag_check(
        &pool, &dagster, &reader, &pipeline, &inputs, t_check,
    )
    .await
    .expect("superseded lag check returns Ok(Wait)");

    assert_eq!(
        outcome.decision,
        lakehouse_api::pipeline_lag::Decision::Wait
    );
    assert!(
        outcome
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("superseded")),
        "expected superseded reason, got {:?}",
        outcome.reason
    );

    let stored = pipelines::get_lag_state(&pool, &pipeline.id)
        .await
        .expect("read lag state")
        .expect("concurrently inserted row survives");
    assert_eq!(
        stored.consumed_tokens,
        Some(serde_json::json!({"bronze.orders": "snap-inserted"}))
    );
    assert_eq!(stored.last_status.as_deref(), Some("met"));
    assert_eq!(stored.last_check_at, Some(t_concurrent));
}

/// BLD-24 D4a (`LH-BLD-1-12`): `POST /api/pipelines/runnable/lag-checks`
/// rejects humans holding `pipeline:read` with 403, rejects invalid tokens
/// with 401, and accepts the orchestrator bearer token returning a structured
/// batch summary and recording a `pipeline_lag_check_cycle` row.
#[tokio::test]
async fn batch_lag_checks_route_requires_orchestrator_and_records_cycle() {
    let app = spin_up().await;
    let user = create_principal_with_permissions(&app.pool, "pipeline:read").await;
    let cookie = session_cookie_for_user(&app.pool, user).await;

    let post_batch = |headers: Vec<(&'static str, String)>| {
        let router = app.router.clone();
        async move {
            let mut builder = Request::builder()
                .method("POST")
                .uri("/api/pipelines/runnable/lag-checks");
            for (name, value) in headers {
                builder = builder.header(name, value);
            }
            let response = router
                .oneshot(builder.body(Body::empty()).expect("build request"))
                .await
                .expect("router answers");
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 64 * 1024)
                .await
                .expect("read body");
            let body = if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes).unwrap_or(Value::Null)
            };
            (status, body)
        }
    };

    // Human holding pipeline:read -> 403.
    let (status, _) = post_batch(vec![("cookie", cookie)]).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Unauthenticated -> 401.
    let (status, _) = post_batch(Vec::new()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Valid orchestrator token -> 200 with structured batch summary and cycle row.
    let token = format!("batch-orc-{}", uuid::Uuid::new_v4().simple());
    seed_orchestrator(&app.pool, &token).await;
    let (status, body) = post_batch(vec![("authorization", format!("Bearer {token}"))]).await;
    assert_eq!(status, StatusCode::OK, "unexpected response: {body}");
    assert_eq!(body["waiting"], 0);
    assert_eq!(body["budgetExhausted"], false);
    assert!(body["decisions"].is_array());
    assert!(body["checked"].is_u64());

    let latest = pipelines::latest_lag_check_cycle(&app.pool)
        .await
        .expect("read latest lag check cycle")
        .expect("POST /api/pipelines/runnable/lag-checks must record a cycle row");
    assert_eq!(latest.waiting_count, 0);
    assert!(!latest.budget_exhausted);
}

async fn seed_trigger_pipeline_with_status(
    pool: &sqlx::PgPool,
    name: &str,
    target_table: &str,
    status: Option<&str>,
) -> String {
    let input = CreatePipelineInput {
        published: Vec::new(),
        on_column_change: "replace".to_owned(),
        incremental_strategy: "append".to_owned(),
        partition_granularity: "day".to_owned(),
        lookback_hours: 0,
        inputs: Vec::new(),
        steps: Vec::new(),
        name: name.to_owned(),
        kind: "batch".to_owned(),
        source_zone: "bronze".to_owned(),
        source_table: "orders".to_owned(),
        incremental_column: None,
        transforms: Vec::new(),
        fbic_enabled: false,
        target_zone: "silver".to_owned(),
        target_table: target_table.to_owned(),
        schedule: "manual".to_owned(),
        owner: None,
        description: None,
        max_retries: None,
        tenant_id: None,
        depends_on: vec!["ingest_job".to_owned()],
        connector_id: None,
        id: None,
        target_lag: None,
        run_as: None,
    };
    let created = pipelines::create_pipeline(pool, &input, None)
        .await
        .expect("create pipeline");
    if let Some(st) = status {
        pipelines::set_status(pool, &created.id, st)
            .await
            .expect("set pipeline status");
    }
    created.id
}

async fn bearer_json_call(
    router: &axum::Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<&Value>,
) -> Value {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    let body = match body {
        Some(payload) => {
            builder = builder.header("content-type", "application/json");
            Body::from(serde_json::to_vec(payload).expect("encode json"))
        }
        None => Body::empty(),
    };
    let resp = router
        .clone()
        .oneshot(builder.body(body).expect("build request"))
        .await
        .expect("dispatch request");
    assert_eq!(resp.status(), StatusCode::OK, "{method} {uri}");
    let bytes = to_bytes(resp.into_body(), 256 * 1024)
        .await
        .expect("read body");
    serde_json::from_slice(&bytes).expect("parse json")
}

async fn start_mock_dagster_no_schedule() -> wiremock::MockServer {
    let dagster = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::body_string_contains("scheduleOrError"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": {
                    "scheduleOrError": {
                        "__typename": "ScheduleNotFoundError",
                        "message": "manual pipeline has no cron schedule"
                    }
                }
            })),
        )
        .mount(&dagster)
        .await;
    dagster
}

async fn admin_get_json(router: &axum::Router, pool: &sqlx::PgPool, uri: &str) -> Value {
    let admin = common::session_cookie_for_seeded_user(pool, "fajar@meridian.example").await;
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header("cookie", admin)
                .body(Body::empty())
                .expect("build admin GET"),
        )
        .await
        .expect("dispatch admin GET");
    assert_eq!(resp.status(), StatusCode::OK, "GET {uri}");
    let bytes = to_bytes(resp.into_body(), 64 * 1024)
        .await
        .expect("read body");
    serde_json::from_slice(&bytes).expect("parse json")
}

fn assert_ready_trigger_entry(entry: &serde_json::Value) {
    assert_eq!(entry["sourceZone"], "bronze");
    assert_eq!(entry["sourceTable"], "orders");
    assert_eq!(entry["targetZone"], "silver");
    assert_eq!(entry["targetTable"], "orders_clean");
    let created_at = entry["createdAt"]
        .as_str()
        .expect("createdAt string on runnable trigger");
    time::OffsetDateTime::parse(created_at, &time::format_description::well_known::Rfc3339)
        .expect("createdAt must be valid RFC 3339");
    assert!(entry["inputs"].is_array());
    assert!(entry["published"].is_array());
}

/// BLD-24 D4b (`LH-EXTRA-16`) / BLD-28: `GET /api/pipelines/runnable/triggers`
/// returns active `ready` pipelines with slim trigger fields while excluding
/// `paused` and `draft` pipelines; `POST
/// /api/pipelines/runnable/trigger-checks` persists ticks; and
/// `GET /api/pipelines/{id}/schedule-ticks` merges those persisted checks with
/// the exact `ScheduleTick` + `kind: "sensor"` JSON shape plus the additive
/// `sensorKind` field.
#[tokio::test]
async fn runnable_triggers_and_trigger_checks_round_trip_through_schedule_ticks() {
    let dagster = start_mock_dagster_no_schedule().await;
    let app = common::spin_up_with_env(&std::collections::HashMap::from([(
        "DAGSTER_URL".to_owned(),
        format!("{}/graphql", dagster.uri()),
    )]))
    .await;
    let token = format!("trig-orc-{}", uuid::Uuid::new_v4().simple());
    seed_orchestrator(&app.pool, &token).await;

    let ready_id = seed_lagged_pipeline(&app.pool, "trig-ready-http", 10).await;
    let tenant: uuid::Uuid = "11111111-1111-4111-8111-000000000001"
        .parse()
        .expect("seeded tenant uuid");
    pipelines::assign_tenant(&app.pool, &ready_id, tenant)
        .await
        .expect("assign tenant");
    pipelines::set_status(&app.pool, &ready_id, "ready")
        .await
        .expect("mark ready");
    let paused_id = seed_trigger_pipeline_with_status(
        &app.pool,
        "trig-paused-http",
        "orders_paused_http",
        Some("paused"),
    )
    .await;
    let draft_id =
        seed_trigger_pipeline_with_status(&app.pool, "trig-draft-http", "orders_draft_http", None)
            .await;

    // 1. GET /api/pipelines/runnable/triggers returns ONLY the ready pipeline.
    let body = bearer_json_call(
        &app.router,
        "GET",
        "/api/pipelines/runnable/triggers",
        &token,
        None,
    )
    .await;
    let list = body["pipelines"].as_array().expect("pipelines array");
    let ids: Vec<&str> = list.iter().filter_map(|p| p["id"].as_str()).collect();
    assert!(ids.contains(&ready_id.as_str()), "ready missing: {ids:?}");
    assert!(!ids.contains(&paused_id.as_str()), "paused leaked: {ids:?}");
    assert!(!ids.contains(&draft_id.as_str()), "draft leaked: {ids:?}");
    let ready_entry = list
        .iter()
        .find(|p| p["id"] == ready_id)
        .expect("ready entry");
    assert_ready_trigger_entry(ready_entry);

    // 2. POST /api/pipelines/runnable/trigger-checks persists dependency & chain ticks.
    let post_body = serde_json::json!({
        "checks": [
            {
                "pipelineId": ready_id,
                "sensorKind": "dependency",
                "status": "SKIPPED",
                "checkedAt": 1_800_000_030.5,
                "runId": null,
                "skipReason": "waiting on upstream"
            },
            {
                "pipelineId": ready_id,
                "sensorKind": "chain",
                "status": "SUCCESS",
                "checkedAt": 1_800_000_060.0,
                "runId": "run-chain-1",
                "skipReason": null
            }
        ]
    });
    let rec_body = bearer_json_call(
        &app.router,
        "POST",
        "/api/pipelines/runnable/trigger-checks",
        &token,
        Some(&post_body),
    )
    .await;
    assert_eq!(rec_body["recorded"], 2);

    // 3. GET /api/pipelines/{id}/schedule-ticks returns those ticks with exact
    // ScheduleTick + kind: "sensor" JSON shape.
    let ticks_body = admin_get_json(
        &app.router,
        &app.pool,
        &format!("/api/pipelines/{ready_id}/schedule-ticks"),
    )
    .await;
    let ticks = ticks_body["ticks"].as_array().expect("ticks array");
    assert_eq!(ticks.len(), 2, "expected 2 sensor ticks: {ticks_body}");
    assert_eq!(ticks[0]["kind"], "sensor");
    assert_eq!(ticks[0]["sensorKind"], "chain");
    assert_eq!(ticks[0]["status"], "SUCCESS");
    assert_eq!(ticks[0]["runIds"], serde_json::json!(["run-chain-1"]));
    assert_eq!(ticks[0]["failed"], false);
    assert!(ticks[0]["tickId"].is_string());
    assert_eq!(ticks[0]["timestamp"].as_f64(), Some(1_800_000_060.0));

    assert_eq!(ticks[1]["kind"], "sensor");
    assert_eq!(ticks[1]["sensorKind"], "dependency");
    assert_eq!(ticks[1]["status"], "SKIPPED");
    assert_eq!(ticks[1]["skipReason"], "waiting on upstream");
    assert_eq!(ticks[1]["runIds"], serde_json::json!([]));
    assert_eq!(ticks[1]["failed"], false);
    assert_eq!(ticks[1]["timestamp"].as_f64(), Some(1_800_000_030.5));
}
