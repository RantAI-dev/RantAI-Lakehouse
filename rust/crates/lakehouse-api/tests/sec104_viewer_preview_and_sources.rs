//! `SEC-104` (`LH-BI-58-04`): a Dashboard Viewer (`dashboard:read` only)
//! cannot run an ad-hoc chart preview or read a SQL source's SQL text, while
//! a drill on a saved chart and the source list's names/columns keep working.
//!
//! The test runs the real router over Postgres and a `wiremock` `ClickHouse`
//! stand-in that answers the hierarchy, mart-column, chart and source reads
//! those paths make. The `SEC-104` assertions are:
//!
//! - a viewer's non-drill `POST /api/dashboard/specs/preview` is `403` and
//!   never reaches the engine;
//! - a viewer's drill of a saved chart still answers `200`;
//! - a viewer's `GET /api/dashboard/sources` returns names, columns and
//!   metadata with no `sql` field (the raw SQL text is never in the body),
//!   while a caller holding `dashboard:sql` (or `*:*`) still receives it;
//! - a `dashboard:write` holder still previews ad hoc and an author still
//!   gets `200`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::{
    TestApp, create_principal_with_permissions, session_cookie_for_user, spin_up_with_env,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

/// The tenant that owns the shared catalog (`CATALOG_TENANT_ID`).
const OWNER_TENANT: &str = "11111111-1111-4111-8111-000000000001";
/// The mart every preview reads.
const MART: &str = "mart_x";
/// The saved chart a viewer may drill.
const CHART: &str = "c_drill";
/// The SQL text a viewer must never see.
const SOURCE_SQL: &str = "SELECT kab, visitors FROM serving.mart_x WHERE kab = 'a'";

/// A `ClickHouse` stand-in answering the dashboard reads the preview and the
/// source list make, and recording every statement it receives.
#[derive(Clone)]
struct FakeCh {
    statements: Arc<Mutex<Vec<String>>>,
}

impl FakeCh {
    fn new() -> Self {
        Self {
            statements: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn statements(&self) -> Vec<String> {
        self.statements.lock().expect("the statements lock").clone()
    }

    async fn serve(&self) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(self.clone())
            .mount(&server)
            .await;
        server
    }
}

fn rows(meta: &[&str], data: &[Value]) -> ResponseTemplate {
    let meta: Vec<Value> = meta
        .iter()
        .map(|name| json!({ "name": name, "type": "String" }))
        .collect();
    let count = data.len();
    ResponseTemplate::new(200).set_body_json(json!({
        "meta": meta, "data": data, "rows": count,
    }))
}

/// The saved chart's row: a bar tile over `mart_x`, dimension `kab`, which
/// the fake hierarchy can drill to `province` or `city`.
fn chart_row() -> Value {
    let spec = json!({
        "id": CHART, "title": "Visitors by kab", "kind": "bar", "mart": MART,
        "sql": "SELECT kab, sum(visitors) AS visitors FROM serving.mart_x GROUP BY kab ORDER BY kab",
        "x": "kab", "y": "visitors"
    });
    let def = json!({
        "title": "Visitors by kab", "mart": MART, "kind": "bar",
        "dimension": "kab", "measures": ["visitors"], "aggregate": "sum"
    });
    json!({
        "id": CHART, "board": "default", "created_by": "ui",
        "created_at": "2026-01-01 00:00:00",
        "spec_json": json!({ "spec": spec, "def": def, "hasYear": false }).to_string(),
    })
}

/// One saved SQL source at the root.
fn source_row() -> Value {
    json!({
        "id": "s_view", "title": "Visitors source", "sql": SOURCE_SQL,
        "columns_json": "[{\"name\":\"kab\",\"type\":\"String\"},{\"name\":\"visitors\",\"type\":\"UInt32\"}]",
        "folder_id": "", "created_by": "t", "updated_at": "2026-10-10 00:00:00",
    })
}

impl Respond for FakeCh {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let sql = String::from_utf8_lossy(&request.body).into_owned();
        self.statements
            .lock()
            .expect("the statements lock")
            .push(sql.clone());
        // `ensure_bi_table`'s DDL.
        if sql.starts_with("CREATE") || sql.starts_with("ALTER") || sql.starts_with("DROP") {
            return ResponseTemplate::new(200).set_body_string("Ok.\n");
        }
        // `BI-10` hierarchies: `kab > province > city` over the mart.
        if sql.contains("FROM console.bi_hierarchy") {
            return rows(
                &[
                    "id",
                    "source_kind",
                    "source_id",
                    "name",
                    "levels_json",
                    "created_by",
                    "updated_at",
                ],
                &[json!({
                    "id": "h_geo", "source_kind": "mart", "source_id": MART,
                    "name": "Geo", "levels_json": "[\"kab\",\"province\",\"city\"]",
                    "created_by": "t", "updated_at": "2026-01-01 00:00:00",
                })],
            );
        }
        // The stored chart a drill rebuilds its definition from.
        if sql.contains("FROM console.bi_chart") {
            return rows(
                &["id", "spec_json", "board", "created_by", "created_at"],
                &[chart_row()],
            );
        }
        // The source list (`SEC-104` redacts `sql` in the handler).
        if sql.contains("FROM console.bi_source FINAL") {
            return rows(
                &[
                    "id",
                    "title",
                    "sql",
                    "columns_json",
                    "folder_id",
                    "created_by",
                    "updated_at",
                ],
                &[source_row()],
            );
        }
        if sql.contains("FROM console.bi_board") {
            return rows(&["id", "name"], &[]);
        }
        if sql.contains("FROM system.tables") {
            return rows(&["n"], &[json!({ "n": "1" })]);
        }
        if sql.contains("FROM system.columns") {
            return rows(
                &[
                    "table",
                    "name",
                    "type",
                    "default_kind",
                    "default_expression",
                ],
                &[
                    json!({ "table": MART, "name": "kab", "type": "String",
                            "default_kind": "", "default_expression": "" }),
                    json!({ "table": MART, "name": "province", "type": "String",
                            "default_kind": "", "default_expression": "" }),
                    json!({ "table": MART, "name": "city", "type": "String",
                            "default_kind": "", "default_expression": "" }),
                    json!({ "table": MART, "name": "visitors", "type": "UInt32",
                            "default_kind": "", "default_expression": "" }),
                ],
            );
        }
        if sql.contains("FROM system.parts") {
            return rows(
                &["database", "table", "modified", "row_count"],
                &[json!({
                    "database": "serving", "table": MART,
                    "modified": "2026-01-01 00:00:00", "row_count": "10",
                })],
            );
        }
        if sql.contains("count() AS n") {
            return rows(&["n"], &[json!({ "n": "1" })]);
        }
        // The chart's own query over the mart.
        if sql.contains(&format!("serving.{MART}")) {
            return rows(
                &["kab", "province", "city", "visitors"],
                &[json!({ "kab": "a", "province": "p", "city": "c", "visitors": 1 })],
            );
        }
        rows(&[], &[])
    }
}

/// Spin up the router with the fake `ClickHouse` and a named catalog tenant,
/// as the `SEC-50` dashboard tests do so a statement over `serving.*` is
/// reachable by the test principals.
async fn spin_up_with_clickhouse(ch_uri: &str) -> TestApp {
    let mut overrides = HashMap::new();
    overrides.insert("CH_URL".to_owned(), ch_uri.to_owned());
    overrides.insert("CATALOG_TENANT_ID".to_owned(), OWNER_TENANT.to_owned());
    spin_up_with_env(&overrides).await
}

/// A person holding `permissions` who belongs to the catalog's tenant.
async fn member(pool: &PgPool, permissions: &str) -> Uuid {
    let user = create_principal_with_permissions(pool, permissions).await;
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
        .bind(user)
        .bind(OWNER_TENANT.parse::<Uuid>().expect("a seeded tenant id"))
        .execute(pool)
        .await
        .expect("add the membership");
    user
}

async fn send(
    router: &axum::Router,
    cookie: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", cookie);
    let body = match body {
        Some(value) => {
            request = request.header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let resp = router
        .clone()
        .oneshot(request.body(body).expect("build request"))
        .await
        .expect("router never fails a request outright");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let parsed = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, parsed)
}

/// `SEC-104` (`LH-BI-58-04`): a Dashboard Viewer's ad-hoc preview is refused
/// with `403` before any engine read; a drill of a saved chart still answers
/// `200`; and a viewer cannot smuggle a chart definition into a drill request
/// or drill a chart they cannot see.
#[tokio::test]
async fn a_dashboard_viewer_cannot_preview_ad_hoc_but_can_drill_a_saved_chart() {
    let fake = FakeCh::new();
    let server = fake.serve().await;
    let TestApp { router, pool } = spin_up_with_clickhouse(&server.uri()).await;
    let viewer = member(&pool, "dashboard:read").await;
    let viewer_cookie = session_cookie_for_user(&pool, viewer).await;
    let preview = "/api/dashboard/specs/preview";

    let before = fake.statements().len();
    let (status, body) = send(
        &router,
        &viewer_cookie,
        "POST",
        preview,
        Some(json!({
            "title": "Ad hoc", "kind": "bar", "mart": MART,
            "dimension": "kab", "measures": ["visitors"], "aggregate": "sum",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body["error"], "permission_denied: edit on this dashboard",
        "{body}"
    );
    assert_eq!(
        fake.statements().len(),
        before,
        "a refused ad-hoc preview must not reach ClickHouse"
    );

    // A drill on a saved chart is still the viewer's own read.
    let drill = json!({
        "drillOf": CHART,
        "to": "province",
        "fix": [{ "column": "kab", "value": "a" }],
    });
    let (status, body) = send(&router, &viewer_cookie, "POST", preview, Some(drill)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["spec"]["x"], "province", "{body}");
    assert!(body["result"]["rows"].is_array(), "{body}");

    // A drill request cannot carry its own chart definition.
    let spoof = json!({
        "drillOf": CHART,
        "to": "province",
        "fix": [{ "column": "kab", "value": "a" }],
        "title": "Arbitrary", "kind": "table", "mart": "serving.mart_secret",
    });
    let (status, body) = send(&router, &viewer_cookie, "POST", preview, Some(spoof)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // A chart the viewer cannot see is the unknown-chart answer.
    let (status, body) = send(
        &router,
        &viewer_cookie,
        "POST",
        preview,
        Some(json!({
            "drillOf": "c_missing",
            "to": "province",
            "fix": [{ "column": "kab", "value": "a" }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// `SEC-104` (`LH-BI-58-04`): a caller with the right to author a chart —
/// `dashboard:write` — still previews ad hoc (`200`), and an `*:*` admin does
/// too.
#[tokio::test]
async fn a_dashboard_writer_still_runs_an_ad_hoc_preview() {
    let fake = FakeCh::new();
    let server = fake.serve().await;
    let TestApp { router, pool } = spin_up_with_clickhouse(&server.uri()).await;
    let writer = member(&pool, "dashboard:write").await;
    let writer_cookie = session_cookie_for_user(&pool, writer).await;
    let admin = member(&pool, "*:*").await;
    let admin_cookie = session_cookie_for_user(&pool, admin).await;
    let preview = json!({
        "title": "Ad hoc", "kind": "bar", "mart": MART,
        "dimension": "kab", "measures": ["visitors"], "aggregate": "sum",
    });

    for (who, cookie) in [("dashboard:write", writer_cookie), ("*:*", admin_cookie)] {
        let (status, body) = send(
            &router,
            &cookie,
            "POST",
            "/api/dashboard/specs/preview",
            Some(preview.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{who}: {body}");
        assert_eq!(body["spec"]["x"], "kab", "{who}: {body}");
        assert!(body["result"]["rows"].is_array(), "{who}: {body}");
    }
}

/// `SEC-104` (`LH-BI-58-04`): `GET /api/dashboard/sources` gives a Dashboard
/// Viewer each source's name, columns and metadata without its raw SQL text;
/// a caller holding `dashboard:sql` (or `*:*`) still receives `sql`.
#[tokio::test]
async fn the_source_list_withholds_sql_from_a_viewer_and_gives_it_to_a_sql_author() {
    let fake = FakeCh::new();
    let server = fake.serve().await;
    let TestApp { router, pool } = spin_up_with_clickhouse(&server.uri()).await;
    let viewer = member(&pool, "dashboard:read").await;
    let viewer_cookie = session_cookie_for_user(&pool, viewer).await;
    let sql_author = member(&pool, "dashboard:read, dashboard:sql").await;
    let sql_author_cookie = session_cookie_for_user(&pool, sql_author).await;
    let admin = member(&pool, "*:*").await;
    let admin_cookie = session_cookie_for_user(&pool, admin).await;

    let (status, body) = send(
        &router,
        &viewer_cookie,
        "GET",
        "/api/dashboard/sources",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sources = body["sources"].as_array().expect("a sources array");
    assert_eq!(sources.len(), 1, "{body}");
    let source = &sources[0];
    assert_eq!(source["id"], "s_view", "{body}");
    assert_eq!(source["title"], "Visitors source", "{body}");
    assert_eq!(source["columns"][0]["name"], "kab", "{body}");
    assert_eq!(source["columns"][1]["name"], "visitors", "{body}");
    assert_eq!(source["folderId"], "", "{body}");
    assert!(
        source.get("sql").is_none(),
        "a viewer must not get sql: {body}"
    );
    let text = body.to_string();
    assert!(!text.contains(SOURCE_SQL), "raw SQL leaked: {text}");
    assert!(!text.contains("SELECT"), "raw SQL leaked: {text}");

    for (who, cookie) in [("dashboard:sql", sql_author_cookie), ("*:*", admin_cookie)] {
        let (status, body) = send(&router, &cookie, "GET", "/api/dashboard/sources", None).await;
        assert_eq!(status, StatusCode::OK, "{who}: {body}");
        assert_eq!(body["sources"][0]["sql"], SOURCE_SQL, "{who}: {body}");
        assert_eq!(
            body["sources"][0]["columns"][0]["name"], "kab",
            "{who}: {body}"
        );
    }
}
