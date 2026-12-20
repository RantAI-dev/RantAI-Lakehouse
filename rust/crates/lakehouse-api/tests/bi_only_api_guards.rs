//! `BI-44` slice 4 / QA `LH-BI-44-03`: a `bi-only` installation refuses the
//! warehouse-only API surfaces with a fixed `503` before dialing a service
//! it did not deploy.
//!
//! The harness points every upstream at a `wiremock` stand-in; a refused
//! request that reached any of them would leave a request in the log. The
//! tests assert the response is the API's own `bi-only` sentence and that
//! nothing was dialed or written.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::{
    TestApp, create_principal_with_permissions, session_cookie_for_user, spin_up_with_env,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::MockServer;

/// The fixed sentence every warehouse-only route answers in `bi-only` mode.
const BI_ONLY_REFUSAL: &str = "This installation is in bi-only mode; warehouse ingestion, pipelines and Gold export are not available.";

fn bi_only_env(extra: &[(&str, String)]) -> HashMap<String, String> {
    let mut env = HashMap::from([
        ("LAKEHOUSE_INSTALL_MODE".to_owned(), "bi-only".to_owned()),
        ("LAKEHOUSE_QUERY_ENGINE".to_owned(), "clickhouse".to_owned()),
    ]);
    for (key, value) in extra {
        env.insert((*key).to_owned(), value.clone());
    }
    env
}

async fn cookie_for(pool: &sqlx::PgPool, permissions: &str) -> String {
    let user = create_principal_with_permissions(pool, permissions).await;
    session_cookie_for_user(pool, user).await
}

async fn send(
    router: &axum::Router,
    method: &str,
    path: &str,
    cookie: &str,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("cookie", cookie);
    if let Some(content_type) = content_type {
        builder = builder.header("content-type", content_type);
    }
    let response = router
        .clone()
        .oneshot(builder.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn assert_bi_only_refusal(status: StatusCode, body: &Value, context: &str) {
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{context}: {body}");
    assert_eq!(body["error"], json!(BI_ONLY_REFUSAL), "{context}: {body}");
}

/// `LH-BI-44-03`: `POST /api/pipelines` used to return `201` and write a
/// pipeline row in `bi-only` mode, and `GET /api/pipelines` dialed the
/// uninstalled `Dagster` upstream. Both answer the fixed `503` now, and
/// neither touches `Dagster` or `pipeline_definition`.
#[tokio::test]
async fn bi_only_refuses_pipeline_create_and_list_without_dialing_dagster() {
    let dagster = MockServer::start().await;
    let env = bi_only_env(&[("DAGSTER_URL", format!("{}/graphql", dagster.uri()))]);
    let TestApp { router, pool } = spin_up_with_env(&env).await;
    let cookie = cookie_for(&pool, "pipeline:write, pipeline:read").await;

    let create = json!({
        "name": "bi-only-refused",
        "kind": "batch",
        "sourceZone": "silver",
        "sourceTable": "orders",
        "transforms": ["dedupe(id)", "select(id)"],
        "targetZone": "silver",
        "targetTable": "bi_only_refused_out",
        "schedule": "manual",
    });
    let (status, body) = send(
        &router,
        "POST",
        "/api/pipelines",
        &cookie,
        Some("application/json"),
        create.to_string().into_bytes(),
    )
    .await;
    assert_bi_only_refusal(status, &body, "POST /api/pipelines");

    let (status, body) = send(&router, "GET", "/api/pipelines", &cookie, None, Vec::new()).await;
    assert_bi_only_refusal(status, &body, "GET /api/pipelines");

    let stored: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pipeline_definition WHERE name = $1")
            .bind("bi-only-refused")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, 0, "no pipeline row may be written in bi-only mode");
    let requests = dagster.received_requests().await.unwrap();
    assert!(
        requests.is_empty(),
        "no Dagster request may be sent: {requests:?}"
    );
}

/// `LH-BI-44-03`: the Gold/Silver export, history, consumer and publication
/// routes used to fail with a raw `500` and record a failed
/// `gold_export_run` row (or dial `ClickHouse`). Every one now answers the
/// fixed `503` before touching either upstream.
#[tokio::test]
async fn bi_only_refuses_gold_export_routes_without_dialing_clickhouse_or_lakekeeper() {
    let clickhouse = MockServer::start().await;
    let lakekeeper = MockServer::start().await;
    let token_file = tempfile::NamedTempFile::new().expect("a temporary token file");
    std::fs::write(token_file.path(), "test-token").expect("write the token file");
    let env = bi_only_env(&[
        ("CH_URL", clickhouse.uri()),
        ("LAKEKEEPER_CATALOG_URI", lakekeeper.uri()),
        (
            "LAKEKEEPER_GOLD_EXPORT_TOKEN_FILE",
            token_file.path().display().to_string(),
        ),
        (
            "CATALOG_TENANT_ID",
            "11111111-1111-4111-8111-000000000001".to_owned(),
        ),
    ]);
    let TestApp { router, pool } = spin_up_with_env(&env).await;
    let cookie = cookie_for(&pool, "gold:export, gold:read").await;

    let cases: [(&str, &str); 8] = [
        ("POST", "/api/gold/export/bi_only_mart"),
        ("GET", "/api/gold/export/bi_only_mart"),
        ("POST", "/api/gold/export/bi_only_mart/after-write"),
        ("GET", "/api/gold/exports?mart=bi_only_mart"),
        ("GET", "/api/gold/export/bi_only_mart/consumers"),
        ("GET", "/api/gold/publications"),
        ("GET", "/api/gold/sync-due"),
        ("GET", "/api/gold/export/bi_only_mart/publication"),
    ];
    for (method, path) in cases {
        let (status, body) = send(&router, method, path, &cookie, None, Vec::new()).await;
        assert_bi_only_refusal(status, &body, path);
    }
    let (status, body) = send(
        &router,
        "PUT",
        "/api/gold/export/bi_only_mart/publication",
        &cookie,
        Some("application/json"),
        json!({ "enabled": true }).to_string().into_bytes(),
    )
    .await;
    assert_bi_only_refusal(status, &body, "PUT /api/gold/export/{mart}/publication");

    let ch_requests = clickhouse.received_requests().await.unwrap();
    assert!(
        ch_requests.is_empty(),
        "no ClickHouse request may be sent: {ch_requests:?}"
    );
    let lk_requests = lakekeeper.received_requests().await.unwrap();
    assert!(
        lk_requests.is_empty(),
        "no Lakekeeper request may be sent: {lk_requests:?}"
    );
}

/// `LH-BI-44-03`: upload routes used to dial object storage before failing;
/// in `bi-only` mode they refuse with the fixed `503` before the storage
/// client is built, the tenant lookup runs, or a row is stored.
#[tokio::test]
async fn bi_only_refuses_uploads_before_dialing_storage() {
    let storage = MockServer::start().await;
    let env = bi_only_env(&[
        ("RUSTFS_S3_ENDPOINT", storage.uri()),
        (
            "RUSTFS_ACCESS_KEY_SECRET_REF",
            "env:CARGO_PKG_NAME".to_owned(),
        ),
        (
            "RUSTFS_SECRET_KEY_SECRET_REF",
            "env:CARGO_PKG_VERSION".to_owned(),
        ),
    ]);
    let TestApp { router, pool } = spin_up_with_env(&env).await;
    let cookie = cookie_for(&pool, "connector:manage").await;

    let multipart = "--BOUNDARY\r\n\
        Content-Disposition: form-data; name=\"file\"; filename=\"orders.csv\"\r\n\
        Content-Type: text/csv\r\n\r\n\
        id\n1\n\r\n\
        --BOUNDARY--\r\n";
    let (status, body) = send(
        &router,
        "POST",
        "/api/uploads",
        &cookie,
        Some("multipart/form-data; boundary=BOUNDARY"),
        multipart.as_bytes().to_vec(),
    )
    .await;
    assert_bi_only_refusal(status, &body, "POST /api/uploads");

    let (status, body) = send(&router, "GET", "/api/uploads", &cookie, None, Vec::new()).await;
    assert_bi_only_refusal(status, &body, "GET /api/uploads");

    let (status, body) = send(
        &router,
        "POST",
        "/api/uploads/sessions",
        &cookie,
        Some("application/json"),
        json!({ "filename": "orders.csv", "sizeBytes": 3 })
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_bi_only_refusal(status, &body, "POST /api/uploads/sessions");

    let (status, body) = send(
        &router,
        "GET",
        "/api/uploads/folders",
        &cookie,
        None,
        Vec::new(),
    )
    .await;
    assert_bi_only_refusal(status, &body, "GET /api/uploads/folders");

    let (status, body) = send(
        &router,
        "POST",
        "/api/uploads/up-1/ingest",
        &cookie,
        Some("application/json"),
        b"{}".to_vec(),
    )
    .await;
    assert_bi_only_refusal(status, &body, "POST /api/uploads/{id}/ingest");

    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM file_upload")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, 0, "no upload row may be written in bi-only mode");
    let requests = storage.received_requests().await.unwrap();
    assert!(
        requests.is_empty(),
        "no object storage request may be sent: {requests:?}"
    );
}
