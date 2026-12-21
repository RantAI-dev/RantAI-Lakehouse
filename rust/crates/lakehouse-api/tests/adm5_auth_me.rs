//! `ADM-5` D14: `GET /api/auth/me` reports the switched-off modules (after
//! D6's dashboards → reports/embed expansion) and connector types, empty
//! when nothing is off.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use common::{TestApp, session_cookie_for_seeded_user, spin_up, spin_up_with_env};

async fn me(app: &TestApp, cookie: &str) -> (StatusCode, Value) {
    let response = app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/auth/me")
                .header("cookie", cookie)
                .body(Body::empty())
                .expect("build request"),
        )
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

#[tokio::test]
async fn auth_me_lists_the_switched_off_modules_and_connector_types() {
    let env = HashMap::from([
        (
            "LAKEHOUSE_DISABLED_MODULES".to_owned(),
            "dashboards,pipelines".to_owned(),
        ),
        (
            "LAKEHOUSE_DISABLED_CONNECTOR_TYPES".to_owned(),
            "Kafka, MongoDB".to_owned(),
        ),
    ]);
    let app = spin_up_with_env(&env).await;
    let cookie = session_cookie_for_seeded_user(&app.pool, "fajar@meridian.example").await;
    let (status, body) = me(&app, &cookie).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // D6: dashboards expands to reports and embed, keeping first-seen order.
    assert_eq!(
        body["disabledModules"],
        json!(["dashboards", "pipelines", "reports", "embed"]),
        "{body}"
    );
    assert_eq!(
        body["disabledConnectorTypes"],
        json!(["Kafka", "MongoDB"]),
        "{body}"
    );
}

#[tokio::test]
async fn auth_me_reports_empty_lists_when_nothing_is_switched_off() {
    let app = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&app.pool, "fajar@meridian.example").await;
    let (status, body) = me(&app, &cookie).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["disabledModules"], json!([]), "{body}");
    assert_eq!(body["disabledConnectorTypes"], json!([]), "{body}");
}
