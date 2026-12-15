//! Integration tests for the background `Dagster` drift reconciler
//! (`BLD-23`, `LH-EXTRA-16`).
//!
//! Exercises [`lakehouse_api::orchestrator_reconciler::reconcile_once`]
//! against a real per-test `Postgres` database and a `wiremock` `Dagster`
//! `GraphQL` endpoint wired through [`OrchestratorReloader`].

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use lakehouse_api::orchestrator_reconciler::{
    DriftReason, ReconcileOutcome, authored_job_name as job_name, reconcile_once,
};
use lakehouse_api::orchestrator_reloader::OrchestratorReloader;
use lakehouse_dagster::DgClient;
use lakehouse_store::pipelines::{self, CreatePipelineInput};
use serde_json::{Value, json};
use sqlx::PgPool;
use wiremock::matchers::{body_string_contains, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TEST_LOCATION: &str = "dispar_orchestrate.definitions";

async fn seed_pipeline(pool: &PgPool, slug: &str, status: &str) -> String {
    let input = CreatePipelineInput {
        id: None,
        name: format!("reconcile-{slug}"),
        kind: "batch".to_owned(),
        source_zone: "bronze".to_owned(),
        source_table: format!("src_{slug}"),
        target_zone: "silver".to_owned(),
        target_table: format!("tgt_{slug}"),
        schedule: "0 * * * *".to_owned(),
        owner: None,
        description: None,
        incremental_column: None,
        incremental_strategy: "append".to_owned(),
        partition_granularity: "day".to_owned(),
        lookback_hours: 0,
        transforms: Vec::new(),
        inputs: Vec::new(),
        steps: Vec::new(),
        published: Vec::new(),
        on_column_change: "replace".to_owned(),
        fbic_enabled: false,
        connector_id: None,
        max_retries: Some(0),
        depends_on: Vec::new(),
        target_lag: None,
        tenant_id: None,
        run_as: None,
    };
    let created = pipelines::create_pipeline(pool, &input, None)
        .await
        .expect("create pipeline");
    if status != "draft" {
        pipelines::set_status(pool, &created.id, status)
            .await
            .expect("set status");
    }
    created.id
}

fn orchestrator_status_body(location_typename: &str, loaded_jobs: &[&str]) -> Value {
    let jobs: Vec<Value> = loaded_jobs.iter().map(|j| json!({ "name": j })).collect();
    json!({
        "data": {
            "workspaceOrError": {
                "__typename": "Workspace",
                "locationEntries": [{
                    "name": TEST_LOCATION,
                    "loadStatus": "LOADED",
                    "updatedTimestamp": 1_700_000_000.0,
                    "locationOrLoadError": { "__typename": location_typename }
                }]
            },
            "instance": {
                "daemonHealth": {
                    "allDaemonStatuses": []
                }
            },
            "repositoriesOrError": {
                "__typename": "RepositoryConnection",
                "nodes": [{
                    "name": "__repository__",
                    "jobs": jobs
                }]
            }
        }
    })
}

fn counting_reloader(
    dagster: Arc<DgClient>,
    reload_calls: Arc<AtomicUsize>,
) -> OrchestratorReloader {
    OrchestratorReloader::with_runner(Duration::from_millis(10), move || {
        let dagster = Arc::clone(&dagster);
        let reload_calls = Arc::clone(&reload_calls);
        Box::pin(async move {
            reload_calls.fetch_add(1, Ordering::SeqCst);
            dagster
                .reload_location()
                .await
                .is_ok_and(|out| out.error.is_none())
        })
    })
}

async fn mount_reload_ok(server: &MockServer) {
    Mock::given(method("POST"))
        .and(body_string_contains("reloadRepositoryLocation"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "reloadRepositoryLocation": {
                    "__typename": "WorkspaceLocationEntry",
                    "locationOrLoadError": { "__typename": "RepositoryLocation" }
                }
            }
        })))
        .mount(server)
        .await;
}

#[sqlx::test(migrations = "../../migrations")]
async fn in_sync_runnable_pipelines_trigger_zero_reloads(pool: PgPool) {
    let ready_id = seed_pipeline(&pool, "ready_one", "ready").await;
    let paused_id = seed_pipeline(&pool, "paused_two", "paused").await;
    let _draft_id = seed_pipeline(&pool, "draft_ignored", "draft").await;

    let ready_job = job_name(&ready_id);
    let paused_job = job_name(&paused_id);

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_string_contains("workspaceOrError"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(orchestrator_status_body(
                "RepositoryLocation",
                &["ingest_job", ready_job.as_str(), paused_job.as_str()],
            )),
        )
        .mount(&server)
        .await;
    mount_reload_ok(&server).await;

    let dagster = Arc::new(DgClient::new(format!("{}/graphql", server.uri())));
    let reload_calls = Arc::new(AtomicUsize::new(0));
    let reloader = counting_reloader(Arc::clone(&dagster), Arc::clone(&reload_calls));

    let outcome = reconcile_once(&pool, &dagster, &reloader, Duration::ZERO).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(outcome, ReconcileOutcome::InSync { expected_count: 2 });
    assert_eq!(reload_calls.load(Ordering::SeqCst), 0);
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_expected_jobs_triggers_exactly_one_reload(pool: PgPool) {
    let id_a = seed_pipeline(&pool, "missing_a", "ready").await;
    let id_b = seed_pipeline(&pool, "missing_b", "ready").await;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_string_contains("workspaceOrError"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(orchestrator_status_body(
                "RepositoryLocation",
                &["ingest_job"],
            )),
        )
        .mount(&server)
        .await;
    mount_reload_ok(&server).await;

    let dagster = Arc::new(DgClient::new(format!("{}/graphql", server.uri())));
    let reload_calls = Arc::new(AtomicUsize::new(0));
    let reloader = counting_reloader(Arc::clone(&dagster), Arc::clone(&reload_calls));

    let outcome = reconcile_once(&pool, &dagster, &reloader, Duration::ZERO).await;
    tokio::time::sleep(Duration::from_millis(60)).await;

    let mut expected_missing = vec![job_name(&id_a), job_name(&id_b)];
    expected_missing.sort();
    assert_eq!(
        outcome,
        ReconcileOutcome::ReloadRequested {
            reason: DriftReason::JobSetMismatch {
                missing: expected_missing,
                stale: Vec::new(),
            },
        }
    );
    assert_eq!(reload_calls.load(Ordering::SeqCst), 1);
}

#[sqlx::test(migrations = "../../migrations")]
async fn stale_extra_authored_job_triggers_exactly_one_reload(pool: PgPool) {
    let id_a = seed_pipeline(&pool, "present_a", "ready").await;
    let job_a = job_name(&id_a);

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_string_contains("workspaceOrError"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(orchestrator_status_body(
                "RepositoryLocation",
                &[job_a.as_str(), "authored__pl_stale_deleted"],
            )),
        )
        .mount(&server)
        .await;
    mount_reload_ok(&server).await;

    let dagster = Arc::new(DgClient::new(format!("{}/graphql", server.uri())));
    let reload_calls = Arc::new(AtomicUsize::new(0));
    let reloader = counting_reloader(Arc::clone(&dagster), Arc::clone(&reload_calls));

    let outcome = reconcile_once(&pool, &dagster, &reloader, Duration::ZERO).await;
    tokio::time::sleep(Duration::from_millis(60)).await;

    assert_eq!(
        outcome,
        ReconcileOutcome::ReloadRequested {
            reason: DriftReason::JobSetMismatch {
                missing: Vec::new(),
                stale: vec!["authored__pl_stale_deleted".to_owned()],
            },
        }
    );
    assert_eq!(reload_calls.load(Ordering::SeqCst), 1);
}

#[sqlx::test(migrations = "../../migrations")]
async fn code_location_load_error_with_runnable_pipelines_triggers_exactly_one_reload(
    pool: PgPool,
) {
    let _id = seed_pipeline(&pool, "broken_loc", "ready").await;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_string_contains("workspaceOrError"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(orchestrator_status_body("PythonError", &[])),
        )
        .mount(&server)
        .await;
    mount_reload_ok(&server).await;

    let dagster = Arc::new(DgClient::new(format!("{}/graphql", server.uri())));
    let reload_calls = Arc::new(AtomicUsize::new(0));
    let reloader = counting_reloader(Arc::clone(&dagster), Arc::clone(&reload_calls));

    let outcome = reconcile_once(&pool, &dagster, &reloader, Duration::ZERO).await;
    tokio::time::sleep(Duration::from_millis(60)).await;

    assert_eq!(
        outcome,
        ReconcileOutcome::ReloadRequested {
            reason: DriftReason::LocationLoadError,
        }
    );
    assert_eq!(reload_calls.load(Ordering::SeqCst), 1);
}

#[sqlx::test(migrations = "../../migrations")]
async fn failed_dagster_status_probe_returns_cleanly_with_zero_reloads(pool: PgPool) {
    let _id = seed_pipeline(&pool, "probe_fail", "ready").await;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_string_contains("workspaceOrError"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    mount_reload_ok(&server).await;

    let dagster = Arc::new(DgClient::new(format!("{}/graphql", server.uri())));
    let reload_calls = Arc::new(AtomicUsize::new(0));
    let reloader = counting_reloader(Arc::clone(&dagster), Arc::clone(&reload_calls));

    let outcome = reconcile_once(&pool, &dagster, &reloader, Duration::ZERO).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(outcome, ReconcileOutcome::ProbeFailed);
    assert_eq!(reload_calls.load(Ordering::SeqCst), 0);
}
