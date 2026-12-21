//! `ADM-5` D12 connector-type switch tests at the HTTP boundary.
//!
//! One `connector_type` name switched off drops from `/api/connectors/types`,
//! marks existing connectors `switchedOff: true` in the list, drops them from
//! `/api/connectors/ingestible`, refuses create/update/Run now with D12's
//! fixed 400 message, and still lets another type work. The start-up name
//! check (`validate_disabled_connector_types`, D8) is asserted here too.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use common::{TestApp, session_cookie_for_seeded_user, spin_up_with_env};

const GROUP_TENANT: &str = "11111111-1111-4111-8111-000000000001";
const SWITCHED_OFF_MESSAGE: &str = "This connector type is switched off on this installation.";

async fn send(
    app: &TestApp,
    method: &str,
    path: &str,
    cookie: &str,
    tenant: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("cookie", cookie);
    if let Some(tenant) = tenant {
        builder = builder.header("x-tenant", tenant);
    }
    let body = match body {
        Some(body) => {
            builder = builder.header("content-type", "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let response = app
        .router
        .clone()
        .oneshot(builder.body(body).expect("build request"))
        .await
        .expect("router never fails a request outright");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn seed_connector(
    pool: &sqlx::PgPool,
    id: &str,
    kind: &str,
    adapter: Option<&str>,
    ingest_mode: Option<&str>,
    dial: Option<Value>,
) {
    sqlx::query(
        "INSERT INTO connector (id, tenant_id, name, type, direction, host, secret_ref, \
         environment, tenant, adapter, ingest_mode, dial) VALUES \
         ($1, $2::uuid, $3, $4, 'source', 'unused.invalid', 'env:CONNECTOR_PG_PASSWORD', \
         'production', 'Meridian Group', $5, $6, $7)",
    )
    .bind(id)
    .bind(GROUP_TENANT)
    .bind(format!("adm5 test {id}"))
    .bind(kind)
    .bind(adapter)
    .bind(ingest_mode)
    .bind(dial.unwrap_or_else(|| json!({})))
    .execute(pool)
    .await
    .expect("seed connector fixture");
}

fn create_body(name: &str, kind: &str) -> Value {
    json!({
        "name": name,
        "type": kind,
        "direction": "source",
        "host": "db.invalid",
        "credential": {"source": "env", "primary": "password"},
        "environment": "production",
        "tenant": "Meridian Group",
        "tenantId": GROUP_TENANT,
    })
}

async fn disabled_kafka_app() -> (TestApp, String, tempfile::TempDir) {
    let secrets = tempfile::tempdir().expect("temp secrets dir");
    let env = HashMap::from([
        (
            "LAKEHOUSE_DISABLED_CONNECTOR_TYPES".to_owned(),
            "Kafka".to_owned(),
        ),
        (
            "CONNECTOR_SECRETS_DIR".to_owned(),
            secrets.path().to_string_lossy().into_owned(),
        ),
    ]);
    let app = spin_up_with_env(&env).await;
    let cookie = session_cookie_for_seeded_user(&app.pool, "fajar@meridian.example").await;
    (app, cookie, secrets)
}

/// `GET /api/connectors/types` drops Kafka and keeps the other types.
#[tokio::test]
async fn list_types_drops_a_switched_off_type() {
    let (app, cookie, _secrets) = disabled_kafka_app().await;
    let (status, body) = send(&app, "GET", "/api/connectors/types", &cookie, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let names: Vec<&str> = body
        .as_array()
        .expect("type list")
        .iter()
        .filter_map(|row| row["name"].as_str())
        .collect();
    assert!(!names.contains(&"Kafka"), "{names:?}");
    assert!(names.contains(&"PostgreSQL"), "{names:?}");
    assert!(names.contains(&"Object storage"), "{names:?}");
}

/// `GET /api/connectors` keeps a switched-off type listed with
/// `switchedOff: true`, and marks other connectors `switchedOff: false`.
#[tokio::test]
async fn connector_list_marks_switched_off_connectors() {
    let (app, cookie, _secrets) = disabled_kafka_app().await;
    seed_connector(&app.pool, "adm5-kafka-list", "Kafka", None, None, None).await;

    let (status, body) = send(
        &app,
        "GET",
        "/api/connectors",
        &cookie,
        Some(GROUP_TENANT),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body.as_array().expect("connector list");
    let kafka = rows
        .iter()
        .find(|row| row["id"] == "adm5-kafka-list")
        .expect("seeded Kafka connector stays listed");
    assert_eq!(kafka["switchedOff"], json!(true), "{kafka}");
    let pg = rows
        .iter()
        .find(|row| row["id"] == "conn-pg-lakehouse")
        .expect("seeded PostgreSQL connector");
    assert_eq!(pg["switchedOff"], json!(false), "{pg}");
}

/// `POST /api/connectors` refuses a switched-off type with D12's fixed 400
/// message, and still creates a connector of another type.
#[tokio::test]
async fn create_refuses_a_switched_off_type_and_keeps_other_types_working() {
    let (app, cookie, _secrets) = disabled_kafka_app().await;
    let (status, body) = send(
        &app,
        "POST",
        "/api/connectors",
        &cookie,
        Some(GROUP_TENANT),
        Some(create_body("adm5-kafka-create", "Kafka")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], json!(SWITCHED_OFF_MESSAGE), "{body}");
    let (rows,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM connector WHERE name = 'adm5-kafka-create'")
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(rows, 0);

    let (status, body) = send(
        &app,
        "POST",
        "/api/connectors",
        &cookie,
        Some(GROUP_TENANT),
        Some(create_body("adm5-pg-create", "PostgreSQL")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// `PATCH /api/connectors/{id}` and Run now both refuse an existing
/// connector of the switched-off type with the fixed 400 message.
#[tokio::test]
async fn update_and_run_now_refuse_a_switched_off_connector() {
    let (app, cookie, _secrets) = disabled_kafka_app().await;
    seed_connector(
        &app.pool,
        "adm5-kafka-existing",
        "Kafka",
        Some("kafka"),
        Some("stream"),
        Some(json!({
            "bootstrapServers": ["kafka.invalid:9092"],
            "topic": "events",
            "auth": {"type": "none"},
            "groupId": "lakehouse",
            "microBatchSeconds": 30
        })),
    )
    .await;

    let (status, body) = send(
        &app,
        "PATCH",
        "/api/connectors/adm5-kafka-existing",
        &cookie,
        Some(GROUP_TENANT),
        Some(json!({"name": "adm5-renamed"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], json!(SWITCHED_OFF_MESSAGE), "{body}");

    let (status, body) = send(
        &app,
        "POST",
        "/api/connectors/adm5-kafka-existing/ingest/run",
        &cookie,
        Some(GROUP_TENANT),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], json!(SWITCHED_OFF_MESSAGE), "{body}");

    // A connector of a type that stays on still updates.
    let (status, body) = send(
        &app,
        "PATCH",
        "/api/connectors/conn-pg-lakehouse",
        &cookie,
        Some(GROUP_TENANT),
        Some(json!({"name": "Lakehouse OLTP renamed"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// `ADM-5 Opus review fix (S5)`: the remaining connector mutations — saving
/// an ingest spec, resuming a paused connector and restarting change
/// capture — all refuse a switched-off connector type with the fixed 400.
#[tokio::test]
async fn ingest_spec_resume_and_restart_refuse_a_switched_off_connector() {
    let (app, cookie, _secrets) = disabled_kafka_app().await;
    let dial = json!({
        "bootstrapServers": ["kafka.invalid:9092"],
        "topic": "events",
        "auth": {"type": "none"},
        "groupId": "lakehouse",
        "microBatchSeconds": 30
    });
    seed_connector(
        &app.pool,
        "adm5-kafka-mutations",
        "Kafka",
        Some("kafka"),
        Some("stream"),
        Some(dial.clone()),
    )
    .await;

    let (status, body) = send(
        &app,
        "PUT",
        "/api/connectors/adm5-kafka-mutations/ingest-spec",
        &cookie,
        Some(GROUP_TENANT),
        Some(json!({
            "adapter": "kafka",
            "ingestMode": "stream",
            "dial": dial,
            "sourceObjects": []
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], json!(SWITCHED_OFF_MESSAGE), "{body}");

    let (status, body) = send(
        &app,
        "POST",
        "/api/connectors/adm5-kafka-mutations/resume",
        &cookie,
        Some(GROUP_TENANT),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], json!(SWITCHED_OFF_MESSAGE), "{body}");

    let (status, body) = send(
        &app,
        "POST",
        "/api/connectors/adm5-kafka-mutations/change-capture/restart",
        &cookie,
        Some(GROUP_TENANT),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], json!(SWITCHED_OFF_MESSAGE), "{body}");
}

/// `GET /api/connectors/ingestible` drops connectors of the switched-off
/// type, so the orchestrator's sensor and replication metrics never load them.
#[tokio::test]
async fn list_ingestible_drops_a_switched_off_type() {
    let (app, cookie, _secrets) = disabled_kafka_app().await;
    seed_connector(
        &app.pool,
        "adm5-kafka-ingestible",
        "Kafka",
        Some("kafka"),
        Some("stream"),
        Some(json!({
            "bootstrapServers": ["kafka.invalid:9092"],
            "topic": "events",
            "auth": {"type": "none"},
            "groupId": "lakehouse",
            "microBatchSeconds": 30
        })),
    )
    .await;
    seed_connector(
        &app.pool,
        "adm5-pg-ingestible",
        "PostgreSQL",
        Some("sql"),
        Some("batch"),
        Some(json!({
            "driver": "postgres", "host": "pg.invalid", "port": 5432,
            "database": "d", "user": "u"
        })),
    )
    .await;

    let (status, body) = send(
        &app,
        "GET",
        "/api/connectors/ingestible",
        &cookie,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ids: Vec<&str> = body
        .as_array()
        .expect("ingestible list")
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert!(!ids.contains(&"adm5-kafka-ingestible"), "{ids:?}");
    assert!(ids.contains(&"adm5-pg-ingestible"), "{ids:?}");
}

/// D8: the start-up check accepts known connector type names and refuses an
/// unknown one, naming both the wrong value and the valid names.
#[tokio::test]
async fn startup_check_refuses_an_unknown_connector_type_name() {
    let env = HashMap::from([(
        "LAKEHOUSE_DISABLED_CONNECTOR_TYPES".to_owned(),
        "Kafka,NotAType".to_owned(),
    )]);
    let (state, _pool) = common::spin_up_state(&env).await;
    let err = lakehouse_api::validate_disabled_connector_types(&state)
        .await
        .expect_err("an unknown connector type must stop startup");
    let message = err.to_string();
    assert!(message.contains("NotAType"), "{message}");
    assert!(message.contains("PostgreSQL"), "{message}");
    assert!(message.contains("Kafka"), "{message}");

    let env = HashMap::from([(
        "LAKEHOUSE_DISABLED_CONNECTOR_TYPES".to_owned(),
        "Kafka,MongoDB".to_owned(),
    )]);
    let (state, _pool) = common::spin_up_state(&env).await;
    lakehouse_api::validate_disabled_connector_types(&state)
        .await
        .expect("known connector types pass the start-up check");
}
