//! `SRC-41` D11/D12 (QA `LH-SRC-3-11`): the connection settings a console
//! create sends are checked **before** the connector exists, and the refusal
//! names the field.
//!
//! Before this, the wizard created the row (`POST /api/connectors`) and then
//! saved the settings (`PUT .../ingest-spec`), where they were checked only: a
//! refused dial left a connector with no settings. `POST` now takes an optional
//! `connection` and runs the same three checks first.
//!
//! The refusal is the validator's own fixed sentence — one of
//! `ingest_spec.rs`'s, or serde's field text about the caller's own dial — never
//! `dial for adapter …` and never the adapter's name. Nothing is dialled at that
//! point, so it holds no source's text and no resolved address.
//!
//! `CONNECTOR_SECRETS_DIR` is a temporary directory (`/run/secrets` does not
//! exist outside Docker), and the internal-host block is turned on only for the
//! test that needs a loopback dial to be allowed.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use common::{TestApp, session_cookie_for_seeded_user, spin_up_with_env};

const MERIDIAN_GROUP: &str = "11111111-1111-4111-8111-000000000001";

struct Fixture {
    app: TestApp,
    cookie: String,
    _secrets: tempfile::TempDir,
}

async fn fixture(allow_internal: bool) -> Fixture {
    let secrets = tempfile::tempdir().unwrap();
    let mut env = HashMap::from([(
        "CONNECTOR_SECRETS_DIR".to_owned(),
        secrets.path().to_string_lossy().into_owned(),
    )]);
    if allow_internal {
        env.insert(
            "CONNECTOR_PROBE_ALLOW_INTERNAL_HOSTS".to_owned(),
            "true".to_owned(),
        );
    }
    let app = spin_up_with_env(&env).await;
    let cookie = session_cookie_for_seeded_user(&app.pool, "bayu@meridian.example").await;
    Fixture {
        app,
        cookie,
        _secrets: secrets,
    }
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

/// A create body that is valid without `connection`: the shape the console
/// sends, with the seeded tenant's id.
fn create_body(name: &str, kind: &str) -> Value {
    json!({
        "name": name, "type": kind, "direction": "source", "host": "h",
        "credential": {"source": "managed", "primary": "password", "values": {"primary": "pw"}},
        "environment": "production", "tenant": "g6", "tenantId": MERIDIAN_GROUP,
        "residency": "", "capabilities": []
    })
}

/// The `saas` connection the vendor's form refuses: `127.0.0.1` is not an
/// account `Dynamics 365` can have.
fn refused_saas_connection() -> Value {
    json!({
        "adapter": "saas",
        "dial": {
            "vendor": "dynamics365", "account": "127.0.0.1",
            "auth": {"type": "oauth2_authorization_code", "clientId": "app"}
        }
    })
}

/// The `sql` connection at an internal address.
fn internal_sql_connection() -> Value {
    json!({
        "adapter": "sql",
        "dial": {"driver": "postgres", "host": "127.0.0.1", "port": 5432, "database": "d", "user": "u"}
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

#[tokio::test]
async fn a_business_app_account_that_is_refused_creates_nothing_and_the_refusal_names_the_field() {
    let fx = fixture(false).await;
    let mut body = create_body("da-business-app", "Dynamics 365");
    body["connection"] = refused_saas_connection();

    let (status, answer) = send(&fx, "POST", "/api/connectors", Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(
        answer["error"],
        json!("The connection settings are not valid: account is not in the form this vendor uses"),
        "{answer}"
    );
    let text = answer.to_string();
    assert!(!text.contains("dial for adapter"), "{text}");
    assert!(!text.contains("saas"), "{text}");
    assert!(!text.contains("127.0.0.1"), "{text}");
    assert_eq!(count(&fx, "da-business-app").await, 0);
}

#[tokio::test]
async fn a_database_at_an_internal_address_creates_nothing() {
    let fx = fixture(false).await;
    let mut body = create_body("da-internal", "PostgreSQL");
    body["connection"] = internal_sql_connection();

    let (status, answer) = send(&fx, "POST", "/api/connectors", Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    let error = answer["error"].as_str().expect("an error sentence");
    assert_eq!(
        error,
        lakehouse_api::connector_probe::INTERNAL_ADDRESS_REFUSED,
        "{error}"
    );
    assert_eq!(count(&fx, "da-internal").await, 0);
}

#[tokio::test]
async fn good_connection_settings_create_the_connector() {
    let fx = fixture(true).await;
    let mut body = create_body("da-good", "PostgreSQL");
    body["connection"] = internal_sql_connection();

    let (status, answer) = send(&fx, "POST", "/api/connectors", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert_eq!(count(&fx, "da-good").await, 1);
}

/// The assistant's path (`create_connector` offers no `connection`) still
/// creates the row: the new field is optional.
#[tokio::test]
async fn a_create_without_connection_settings_still_creates_the_connector() {
    let fx = fixture(false).await;
    let (status, answer) = send(
        &fx,
        "POST",
        "/api/connectors",
        Some(create_body("da-plain", "PostgreSQL")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert_eq!(count(&fx, "da-plain").await, 1);
}

/// The save that stores the settings answers the same sentence for the same
/// dial: one refusal, whichever call runs the check.
#[tokio::test]
async fn saving_refused_connection_settings_answers_the_same_sentence() {
    let fx = fixture(true).await;
    let (status, answer) = send(
        &fx,
        "POST",
        "/api/connectors",
        Some(create_body("da-save", "PostgreSQL")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    let id = answer["id"].as_str().expect("the created id").to_owned();

    let put = json!({
        "adapter": "saas",
        "ingestMode": "batch",
        "dial": refused_saas_connection()["dial"],
        "sourceObjects": []
    });
    let (status, answer) = send(
        &fx,
        "PUT",
        &format!("/api/connectors/{id}/ingest-spec"),
        Some(put),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(
        answer["error"],
        json!("The connection settings are not valid: account is not in the form this vendor uses"),
        "{answer}"
    );
}

/// `SRC-64` (QA `SN-F3`, `SN-N5`): "Add by name" saved any text as a
/// `ServiceNow` table, and the first run failed. A name of the wrong shape is
/// refused at the save with the rule, and the text is not echoed.
#[tokio::test]
async fn saving_a_servicenow_table_name_of_the_wrong_shape_is_refused() {
    let fx = fixture(false).await;
    let (status, answer) = send(
        &fx,
        "POST",
        "/api/connectors",
        Some(create_body("da-snow", "ServiceNow")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    let id = answer["id"].as_str().expect("the created id").to_owned();

    for name in ["incident; drop", "../sys_user"] {
        let put = json!({
            "adapter": "saas",
            "ingestMode": "batch",
            "dial": {
                "vendor": "servicenow", "account": "acme",
                "auth": {"type": "oauth2_authorization_code", "clientId": "app"}
            },
            "sourceObjects": [{"name": name, "target": "snow_table"}]
        });
        let (status, answer) = send(
            &fx,
            "PUT",
            &format!("/api/connectors/{id}/ingest-spec"),
            Some(put),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        assert_eq!(
            answer["error"],
            json!(lakehouse_store::ingest_spec::SERVICENOW_TABLE_RULE),
            "{answer}"
        );
        assert!(!answer.to_string().contains(name), "{answer}");
    }
}

/// `SRC-44` (QA `LH-SRC-6-41`): a Kafka connector saved as a batch, or a
/// stream on another adapter, is refused at the save with a fixed sentence
/// that does not echo the body. The accepted pairing (`kafka` + `stream`) is
/// exercised by `connector_repoint.rs`, whose Kafka specs are saved as a stream.
#[tokio::test]
async fn saving_a_kafka_connector_as_a_batch_or_a_stream_on_another_adapter_is_refused() {
    let fx = fixture(false).await;
    let (status, answer) = send(
        &fx,
        "POST",
        "/api/connectors",
        Some(create_body("da-mode", "Kafka")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    let id = answer["id"].as_str().expect("the created id").to_owned();

    for (adapter, mode, sentence) in [
        (
            "kafka",
            "batch",
            "a Kafka connector runs as a stream: its ingestMode must be stream",
        ),
        (
            "sql",
            "stream",
            "ingestMode stream is only for a Kafka connector",
        ),
    ] {
        let put = json!({
            "adapter": adapter,
            "ingestMode": mode,
            "dial": { "marker": "must-not-be-echoed" },
            "sourceObjects": []
        });
        let (status, answer) = send(
            &fx,
            "PUT",
            &format!("/api/connectors/{id}/ingest-spec"),
            Some(put),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{adapter}/{mode}: {answer}"
        );
        assert_eq!(answer["error"], json!(sentence), "{answer}");
        assert!(
            !answer.to_string().contains("must-not-be-echoed"),
            "{answer}"
        );
    }
}

/// `SRC-45` (QA `LH-SRC-6-41`): the console saves a Kafka connector with its
/// topic in the dial and no source object; the server gives the spec the
/// topic's default Bronze target, and a target an API caller chose stands.
#[tokio::test]
async fn saving_a_kafka_spec_with_no_source_object_stores_the_default_target_of_its_topic() {
    let fx = fixture(true).await;
    let (status, answer) = send(
        &fx,
        "POST",
        "/api/connectors",
        Some(create_body("da-kafka", "Kafka")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    let id = answer["id"].as_str().expect("the created id").to_owned();

    let put = |source_objects: Value| {
        json!({
            "adapter": "kafka",
            "ingestMode": "stream",
            "dial": {
                "bootstrapServers": ["203.0.113.10:9092"],
                "topic": "events",
                "auth": { "type": "none" },
                "groupId": "lakehouse",
                "microBatchSeconds": 30
            },
            "sourceObjects": source_objects
        })
    };
    let path = format!("/api/connectors/{id}/ingest-spec");
    let target = lakehouse_store::ingest_spec::default_bronze_target("da-kafka", "events");

    let (status, answer) = send(&fx, "PUT", &path, Some(put(json!([])))).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (status, answer) = send(&fx, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        answer["sourceObjects"],
        json!([{ "name": "events", "target": target }]),
        "{answer}"
    );

    let chosen = json!([{ "name": "events", "target": "my_events" }]);
    let (status, answer) = send(&fx, "PUT", &path, Some(put(chosen.clone()))).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["sourceObjects"], chosen, "{answer}");
}

/// A Kafka create with internal bootstrap addresses — host name, IPv4,
/// bracketed IPv6, bare IPv6, decimal IPv4 and a comma-separated list — is
/// refused by the internal-address guard and creates nothing (`SEC-108`,
/// QA `LH-SEC-15-07`).
#[tokio::test]
async fn a_kafka_connection_with_an_internal_bootstrap_address_creates_nothing() {
    let fx = fixture(false).await;
    for (index, servers) in [
        json!(["localhost:9092"]),
        json!(["10.0.0.1:9092"]),
        json!(["[::1]:9092"]),
        json!(["::1"]),
        json!(["2130706433:9092"]),
        json!(["10.0.0.1:9092,localhost:9092"]),
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("da-kafka-internal-{index}");
        let mut body = create_body(&name, "Kafka");
        body["connection"] = json!({
            "adapter": "kafka",
            "dial": {
                "bootstrapServers": servers,
                "topic": "events",
                "auth": { "type": "none" },
                "groupId": "lakehouse",
                "microBatchSeconds": 30
            }
        });
        let (status, answer) = send(&fx, "POST", "/api/connectors", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{servers}: {answer}");
        assert_eq!(
            answer["error"],
            json!(lakehouse_api::connector_probe::INTERNAL_ADDRESS_REFUSED),
            "{servers}: {answer}"
        );
        assert!(
            !answer.to_string().contains("could not resolve host"),
            "{servers}: {answer}"
        );
        assert_eq!(count(&fx, &name).await, 0, "{servers}: nothing created");
    }
}

/// Saving a Kafka ingest spec whose bootstrap server resolves internally
/// answers the standard internal-address refusal and stores nothing
/// (`SEC-108`, QA `LH-SEC-15-07`).
#[tokio::test]
async fn saving_a_kafka_internal_bootstrap_address_is_refused_and_not_persisted() {
    let fx = fixture(false).await;
    let (status, answer) = send(
        &fx,
        "POST",
        "/api/connectors",
        Some(create_body("da-kafka-save-internal", "Kafka")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    let id = answer["id"].as_str().expect("the created id").to_owned();
    let path = format!("/api/connectors/{id}/ingest-spec");

    for servers in [
        json!(["localhost:9092"]),
        json!(["10.0.0.1:9092"]),
        json!(["[::1]:9092"]),
        json!(["::1"]),
        json!(["2130706433:9092"]),
        json!(["10.0.0.1:9092,localhost:9092"]),
    ] {
        let put = json!({
            "adapter": "kafka",
            "ingestMode": "stream",
            "dial": {
                "bootstrapServers": servers,
                "topic": "events",
                "auth": { "type": "none" },
                "groupId": "lakehouse",
                "microBatchSeconds": 30
            },
            "sourceObjects": []
        });
        let (status, answer) = send(&fx, "PUT", &path, Some(put)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{servers}: {answer}");
        assert_eq!(
            answer["error"],
            json!(lakehouse_api::connector_probe::INTERNAL_ADDRESS_REFUSED),
            "{servers}: {answer}"
        );
        assert!(
            !answer.to_string().contains("could not resolve host"),
            "{servers}: {answer}"
        );
        // `dial` is `NOT NULL DEFAULT '{}'::jsonb` (`0033_connector_ingest_spec.sql`),
        // so a connector that never saved a spec carries `{}`, not NULL. What
        // must hold is that the refused servers were never written.
        let stored: Value = sqlx::query_scalar("SELECT dial FROM connector WHERE id = $1")
            .bind(&id)
            .fetch_one(&fx.app.pool)
            .await
            .expect("read the connector dial");
        assert_eq!(
            stored,
            json!({}),
            "{servers}: the refused dial must not be stored: {stored:?}"
        );
    }
}

/// A Kafka connector stored with an internal bootstrap address (for example
/// by a direct database edit or before the save-time check existed) is
/// re-checked before a load launches and refused with the same fixed
/// sentence — before Dagster is asked to run anything (`SEC-108`).
#[tokio::test]
async fn a_kafka_load_refuses_a_stored_internal_bootstrap_before_launch() {
    let fx = fixture(false).await;
    let (status, answer) = send(
        &fx,
        "POST",
        "/api/connectors",
        Some(create_body("da-kafka-stored-internal", "Kafka")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    let id = answer["id"].as_str().expect("the created id").to_owned();
    sqlx::query(
        "UPDATE connector SET adapter = 'kafka', ingest_mode = 'stream', dial = $2 WHERE id = $1",
    )
    .bind(&id)
    .bind(json!({
        "bootstrapServers": ["[::1]:9092"],
        "topic": "events",
        "auth": { "type": "none" },
        "groupId": "lakehouse",
        "microBatchSeconds": 30
    }))
    .execute(&fx.app.pool)
    .await
    .expect("store a Kafka spec that bypassed the save-time check");

    let (status, answer) = send(
        &fx,
        "POST",
        &format!("/api/connectors/{id}/ingest/run"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(
        answer["error"],
        json!(lakehouse_api::connector_probe::INTERNAL_ADDRESS_REFUSED),
        "{answer}"
    );
}
