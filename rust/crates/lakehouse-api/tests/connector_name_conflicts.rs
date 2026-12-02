//! Connector names are unique ignoring case (`AI-16`): creating or renaming
//! into a name that differs from an existing connector's only in case is a
//! 409 carrying one fixed sentence, answered by the database's
//! `connector_name_lower_unique` index — the routes add no pre-check of
//! their own, and upstream error text never reaches the response (SEC-11).
//!
//! Runs against the real, isolated Postgres `common::spin_up` provisions —
//! never a mock. The create bodies use an `env`-sourced credential, so no
//! secret value is written and no `CONNECTOR_SECRETS_DIR` is needed.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use lakehouse_store::connectors::{
    CreateConnectorInput, CredentialKind, CredentialSource, CredentialSpec, assign_tenant,
    create_connector, get_connector,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use common::{TestApp, session_cookie_for_seeded_user, spin_up};

const MERIDIAN_GROUP: &str = "11111111-1111-4111-8111-000000000001";

/// The refusal both doors answer, byte-for-byte — the console shows one
/// sentence whichever way a case-variant duplicate arrives.
const NAME_IGNORES_CASE_REFUSAL: &str =
    "A connector with that name already exists (names ignore case).";

/// The seeded `conn-pg-lakehouse` name (`0022_prune_connector_seed.sql`),
/// spelled with different cases: the case-variant duplicate every test here
/// tries to get past the index.
const CASE_VARIANT_OF_SEED: &str = "LAKEHOUSE OLTP (POSTGRES)";

struct Fixture {
    app: TestApp,
    cookie: String,
}

async fn fixture() -> Fixture {
    let app = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&app.pool, "bayu@meridian.example").await;
    Fixture { app, cookie }
}

async fn send(fx: &Fixture, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("cookie", &fx.cookie);
    let body = match body {
        Some(body) => {
            builder = builder.header("content-type", "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let response = fx
        .app
        .router
        .clone()
        .oneshot(builder.body(body).expect("build request"))
        .await
        .expect("router never fails a request outright");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A create body that is valid: the shape the console sends, with an
/// `env` credential (no values to store) and the seeded tenant's id.
fn create_body(name: &str) -> Value {
    json!({
        "name": name, "type": "PostgreSQL", "direction": "source", "host": "h",
        "credential": {"source": "env", "primary": "password"},
        "environment": "production", "tenant": "g6", "tenantId": MERIDIAN_GROUP,
        "residency": "", "capabilities": []
    })
}

async fn count(fx: &Fixture, name: &str) -> i64 {
    let (rows,): (i64,) = sqlx::query_as("SELECT count(*) FROM connector WHERE name = $1")
        .bind(name)
        .fetch_one(&fx.app.pool)
        .await
        .unwrap();
    rows
}

/// A connector of Bayu's, created straight through the store — the rename
/// test needs a row the per-connector tenant layer lets Bayu PATCH.
async fn connector_in_bayus_tenant(pool: &PgPool, name: &str) -> String {
    let (created, _names) = create_connector(
        pool,
        &CreateConnectorInput {
            name: name.to_owned(),
            kind: "REST API".to_owned(),
            direction: "source".to_owned(),
            host: "h".to_owned(),
            credential: CredentialSpec {
                source: CredentialSource::Env,
                primary: CredentialKind::Password,
                secondary: None,
            },
            environment: "staging".to_owned(),
            tenant: "Meridian Group".to_owned(),
            residency: String::new(),
            capabilities: vec![],
            owner: None,
        },
    )
    .await
    .expect("create connector");
    let meridian_group = uuid::Uuid::parse_str(MERIDIAN_GROUP).expect("seeded tenant id");
    assign_tenant(pool, &created.id, meridian_group)
        .await
        .expect("assign tenant");
    created.id
}

/// A create whose name differs from the seeded connector's only in case is
/// refused 409 with the one sentence, and nothing is written.
#[tokio::test]
async fn creating_a_name_that_differs_only_in_case_is_refused_with_the_one_sentence() {
    let fx = fixture().await;
    let (status, answer) = send(
        &fx,
        "POST",
        "/api/connectors",
        Some(create_body(CASE_VARIANT_OF_SEED)),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(
        answer["error"],
        json!(NAME_IGNORES_CASE_REFUSAL),
        "{answer}"
    );
    assert_eq!(count(&fx, CASE_VARIANT_OF_SEED).await, 0);
}

/// The exact-case duplicate is still a 409, now carrying the same sentence:
/// the route's explicit Conflict arm replaced the store's generic
/// "a record with that value already exists".
#[tokio::test]
async fn an_exact_case_duplicate_create_still_answers_409_with_the_new_sentence() {
    let fx = fixture().await;
    let (status, answer) = send(
        &fx,
        "POST",
        "/api/connectors",
        Some(create_body("Lakehouse OLTP (Postgres)")),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(
        answer["error"],
        json!(NAME_IGNORES_CASE_REFUSAL),
        "{answer}"
    );
    assert!(
        !answer.to_string().contains("record with that value"),
        "{answer}"
    );
}

/// A rename into another connector's name, ignoring case, answers the same
/// 409 + sentence, and the row keeps its old name; a distinct name still
/// goes through.
#[tokio::test]
async fn renaming_to_a_case_variant_of_another_name_is_refused_and_the_row_keeps_its_name() {
    let fx = fixture().await;
    let id = connector_in_bayus_tenant(&fx.app.pool, "rename case mine").await;

    let (status, answer) = send(
        &fx,
        "PATCH",
        &format!("/api/connectors/{id}"),
        Some(json!({ "name": CASE_VARIANT_OF_SEED })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(
        answer["error"],
        json!(NAME_IGNORES_CASE_REFUSAL),
        "{answer}"
    );
    let stored = get_connector(&fx.app.pool, &id).await.unwrap().unwrap();
    assert_eq!(stored.connector.name, "rename case mine");

    let (status, answer) = send(
        &fx,
        "PATCH",
        &format!("/api/connectors/{id}"),
        Some(json!({ "name": "rename case mine (now fresh)" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let stored = get_connector(&fx.app.pool, &id).await.unwrap().unwrap();
    assert_eq!(stored.connector.name, "rename case mine (now fresh)");
}
