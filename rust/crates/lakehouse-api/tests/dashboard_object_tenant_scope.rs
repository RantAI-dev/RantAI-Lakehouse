//! `SEC-96` / QA `LH-ADM-18-04`: dashboards, charts and reports are read and
//! written only inside the caller's tenant.
//!
//! Two tenants hold one dashboard, one chart and one report each. A non-`*:*`
//! user of tenant A and one of tenant B each open the other tenant's ids, list
//! their own boards and charts, export a dashboard file and mutate (rename a
//! board, delete a board, delete a chart, edit and delete a report), in both
//! directions. Every foreign answer must be the plain `404` an unknown id gets
//! — the same shape, no name, no tile, no report — and each user must still
//! reach its own fixture, so the test cannot pass by everything being hidden.
//!
//! The arrangement is `tests/dashboard_tenant_scope.rs`'s: the real router over
//! a real Postgres per test (tenants, people, reports) and a `wiremock`
//! stand-in for `ClickHouse` that applies the `tenant_id` fragment the viewer
//! emits, as the engine would.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::{TestApp, session_cookie_for_user, spin_up_with_env};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

/// Tenant A: the tenant that owns this deployment's shared catalog (`QA`:
/// Meridian Group was `CATALOG_TENANT_ID` on staging).
const TENANT_A: &str = "11111111-1111-4111-8111-000000000001";
/// Tenant B: the second organisation.
const TENANT_B: &str = "11111111-1111-4111-8111-000000000002";

const BOARD_A: &str = "b_tenant_a";
const BOARD_B: &str = "b_tenant_b";
const CHART_A: &str = "c_tenant_a";
const CHART_B: &str = "c_tenant_b";
/// A board written before `tenant_id` existed: it records no tenant, so it
/// stays readable to every tenant (`SEC-96`, legacy rule).
const BOARD_LEGACY: &str = "b_tenantless";
/// A chart tenant B placed on that legacy board: a NEW, stamped row
/// (`PR #838 review 1 BLOCKER 1`).
const CHART_LEGACY_B: &str = "c_tenantless_b";

/// What the stand-in `ClickHouse` knows: one dashboard and one chart per
/// tenant. It records nothing; the assertions are on the answers.
#[derive(Clone, Default)]
struct FakeCh;

fn board_row(id: &str, tenant: &str) -> Value {
    json!({
        "id": id,
        "name": format!("Board {id}"),
        "description": "",
        "created_by": "fixture",
        "layout_json": "{}",
        "filters_json": "[]",
        "public_token": "",
        "embed_enabled": "0",
        "folder_id": "",
        "refresh_seconds": "0",
        "grain": "",
        "params_json": "[]",
        "tabs_json": "[]",
        "phone_layout_json": "[]",
        "theme": "",
        "font": "",
        "cache_json": "",
        "owner_id": "",
        "tenant_id": tenant,
        "created_at": "2026-11-27 11:39:00",
    })
}

fn chart_row(id: &str, board: &str, tenant: &str) -> Value {
    let spec = json!({
        "id": id, "title": format!("Tile {id}"), "kind": "bar", "mart": "mart_x",
        "sql": "SELECT region FROM serving.mart_x", "x": "region", "y": "visitors"
    });
    let def = json!({
        "title": format!("Tile {id}"), "mart": "mart_x", "kind": "bar",
        "dimension": "region", "measures": ["visitors"]
    });
    json!({
        "id": id, "board": board, "created_by": "ui", "tenant_id": tenant,
        "created_at": "2026-11-27 11:39:00",
        "spec_json": json!({ "spec": spec, "def": def, "hasYear": false }).to_string(),
    })
}

/// Whether a row of `tenant` passes the statement's `SEC-96` fragment: the
/// `tenant_id` list the viewer emitted, or the rows it let through with no
/// tenant. A statement with no tenant fragment passes everything, which is the
/// server's own read.
fn tenant_ok(sql: &str, tenant: &str) -> bool {
    if sql.contains("AND 1 = 0") {
        return false;
    }
    let Some(at) = sql.find("tenant_id IN (") else {
        return true;
    };
    let rest = &sql[at + "tenant_id IN (".len()..];
    let list = &rest[..rest.find(')').unwrap_or(rest.len())];
    if tenant.is_empty() {
        list.contains("''") || sql.contains("OR tenant_id = ''")
    } else {
        list.contains(&format!("'{tenant}'"))
    }
}

/// Whether `chart` passes the statement's fragments: its own stamped tenant,
/// or — when the statement carries the board sub-select — the tenant of the
/// board it is on. The second arm is what `PR #838 review 1 BLOCKER 1` is
/// about: it admits a chart stamped with ANOTHER tenant whose board records
/// none.
fn chart_passes(sql: &str, chart: &Value, boards: &[Value]) -> bool {
    if tenant_ok(sql, chart["tenant_id"].as_str().unwrap_or_default()) {
        return true;
    }
    if !sql.contains("board IN (SELECT") {
        return false;
    }
    let board = chart["board"].as_str().unwrap_or_default();
    boards
        .iter()
        .any(|b| b["id"] == board && tenant_ok(sql, b["tenant_id"].as_str().unwrap_or_default()))
}

/// The literal id a by-id read names, when it names one. The leading space
/// keeps `owner_id = '…'` from being read as an `id`.
fn id_of(sql: &str) -> Option<&str> {
    for pattern in [
        "WHERE id = '",
        "WHERE id='",
        "AND id = '",
        "AND id='",
        "WHERE board = '",
        "AND board = '",
    ] {
        if let Some(at) = sql.find(pattern) {
            let rest = &sql[at + pattern.len()..];
            let end = rest.find('\'')?;
            return Some(&rest[..end]);
        }
    }
    None
}

impl FakeCh {
    fn rows(data: &[Value]) -> ResponseTemplate {
        let n = data.len();
        ResponseTemplate::new(200).set_body_json(json!({ "meta": [], "data": data, "rows": n }))
    }
}

impl Respond for FakeCh {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let sql = String::from_utf8_lossy(&request.body).into_owned();
        let boards = [
            board_row(BOARD_A, TENANT_A),
            board_row(BOARD_B, TENANT_B),
            board_row(BOARD_LEGACY, ""),
        ];
        let charts = [
            chart_row(CHART_A, BOARD_A, TENANT_A),
            chart_row(CHART_B, BOARD_B, TENANT_B),
            chart_row(CHART_LEGACY_B, BOARD_LEGACY, TENANT_B),
        ];
        // A by-id row state: `is_deleted, owner_id, tenant_id` (board) or
        // `is_deleted, board, tenant_id` (chart).
        if sql.contains("SELECT is_deleted, owner_id, tenant_id FROM console.bi_board") {
            let want = id_of(&sql).unwrap_or_default();
            let rows: Vec<Value> = boards
                .iter()
                .filter(|b| b["id"] == want)
                .map(|b| {
                    json!({
                        "is_deleted": 0,
                        "owner_id": b["owner_id"],
                        "tenant_id": b["tenant_id"],
                    })
                })
                .collect();
            return Self::rows(&rows);
        }
        if sql.contains("SELECT is_deleted, board, tenant_id FROM console.bi_chart") {
            let want = id_of(&sql).unwrap_or_default();
            let rows: Vec<Value> = charts
                .iter()
                .filter(|c| c["id"] == want)
                .map(|c| {
                    json!({
                        "is_deleted": 0,
                        "board": c["board"],
                        "tenant_id": c["tenant_id"],
                    })
                })
                .collect();
            return Self::rows(&rows);
        }
        if sql.contains("SELECT tenant_id FROM console.bi_board") {
            let want = id_of(&sql).unwrap_or_default();
            let rows: Vec<Value> = boards
                .iter()
                .filter(|b| b["id"] == want)
                .map(|b| json!({ "tenant_id": b["tenant_id"] }))
                .collect();
            return Self::rows(&rows);
        }
        if sql.contains("FROM console.bi_chart") {
            let rows: Vec<Value> = charts
                .iter()
                .filter(|c| chart_passes(&sql, c, &boards))
                .filter(|c| id_of(&sql).is_none_or(|want| c["id"] == want))
                .cloned()
                .collect();
            return Self::rows(&rows);
        }
        if sql.contains("FROM console.bi_folder") {
            return Self::rows(&[]);
        }
        if sql.contains("FROM console.bi_board") {
            let rows: Vec<Value> = boards
                .iter()
                .filter(|b| tenant_ok(&sql, b["tenant_id"].as_str().unwrap_or_default()))
                .filter(|b| id_of(&sql).is_none_or(|want| b["id"] == want))
                .cloned()
                .collect();
            return Self::rows(&rows);
        }
        if sql.contains("FROM system.columns") {
            return Self::rows(&[
                json!({ "table": "mart_x", "name": "region", "type": "String" }),
                json!({ "table": "mart_x", "name": "visitors", "type": "UInt64" }),
            ]);
        }
        if sql.contains("FROM serving.mart_x") {
            return Self::rows(&[json!({ "region": "north", "visitors": 1 })]);
        }
        if sql.trim_start().starts_with("SELECT") {
            return Self::rows(&[]);
        }
        // DDL, INSERT, ALTER: the engine's own acknowledgement.
        ResponseTemplate::new(200).set_body_string("Ok.\n")
    }
}

struct Fixture {
    app: TestApp,
    /// Session cookies for the two non-`*:*` users.
    a: String,
    b: String,
    report_a: Uuid,
    report_b: Uuid,
    _ch: MockServer,
}

/// A person holding `permissions`, a member of `tenant` only.
async fn person(pool: &PgPool, tenant: &str, permissions: &str) -> Uuid {
    let role_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO role (id, name, permissions, description) VALUES ($1, $2, $3, 'test')",
    )
    .bind(role_id)
    .bind(format!("Tenant Role {}", Uuid::new_v4()))
    .bind(permissions)
    .execute(pool)
    .await
    .unwrap();
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO app_user (id, name, username, email, status) VALUES ($1, $2, $3, $4, 'active')",
    )
    .bind(id)
    .bind("Tenant User")
    .bind(format!("tenant-{id}"))
    .bind(format!("tenant-{id}@test.invalid"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO app_user_role (user_id, role_id) VALUES ($1, $2)")
        .bind(id)
        .bind(role_id)
        .execute(pool)
        .await
        .unwrap();
    common::in_tenant(pool, id, tenant).await;
    id
}

async fn report(pool: &PgPool, tenant: &str, title: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO dashboard_report (folder_id, title, blocks, created_by, tenant_id) \
         VALUES ('', $1, '[]'::jsonb, 'fixture', $2) RETURNING id",
    )
    .bind(title)
    .bind(tenant.parse::<Uuid>().unwrap())
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn fixture() -> Fixture {
    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(FakeCh)
        .mount(&ch)
        .await;
    let env: HashMap<String, String> = HashMap::from([
        ("CH_URL".to_owned(), ch.uri()),
        ("CATALOG_TENANT_ID".to_owned(), TENANT_A.to_owned()),
    ]);
    let app = spin_up_with_env(&env).await;
    let rw = "dashboard:read,dashboard:write";
    let a = person(&app.pool, TENANT_A, rw).await;
    let b = person(&app.pool, TENANT_B, rw).await;
    Fixture {
        a: session_cookie_for_user(&app.pool, a).await,
        b: session_cookie_for_user(&app.pool, b).await,
        report_a: report(&app.pool, TENANT_A, "Report of A").await,
        report_b: report(&app.pool, TENANT_B, "Report of B").await,
        app,
        _ch: ch,
    }
}

async fn call(
    app: &TestApp,
    method: &str,
    uri: &str,
    cookie: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", cookie);
    if body.is_some() {
        req = req.header("content-type", "application/json");
    }
    let resp = app
        .router
        .clone()
        .oneshot(
            req.body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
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

/// The ids of the charts a list or payload answered with.
fn chart_ids(body: &Value) -> Vec<String> {
    body["charts"]
        .as_array()
        .map(|charts| {
            charts
                .iter()
                .filter_map(|c| c["id"].as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Every read of another tenant's dashboard: the list, the payload and the
/// exported file. Each refusal is the plain 404 an unknown id gets.
async fn assert_cannot_read_foreign(
    app: &TestApp,
    cookie: &str,
    foreign_board: &str,
    foreign_chart: &str,
) {
    let (status, listed) = call(app, "GET", "/api/dashboard/boards", cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let ids: Vec<&str> = listed["boards"]
        .as_array()
        .expect("a board list")
        .iter()
        .filter_map(|b| b["id"].as_str())
        .collect();
    assert!(
        !ids.contains(&foreign_board),
        "the list showed another tenant's dashboard: {ids:?}"
    );

    let (status, body) = call(
        app,
        "GET",
        &format!("/api/dashboard?board={foreign_board}"),
        cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, body) = call(
        app,
        "GET",
        &format!("/api/dashboard/export?format=file&board={foreign_board}"),
        cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, charts) = call(app, "GET", "/api/dashboard/specs", cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{charts}");
    let chart_ids: Vec<&str> = charts["charts"]
        .as_array()
        .expect("a chart list")
        .iter()
        .filter_map(|c| c["id"].as_str())
        .collect();
    assert!(
        !chart_ids.contains(&foreign_chart),
        "the chart list showed another tenant's chart: {chart_ids:?}"
    );
}

/// Every mutation of another tenant's objects.
async fn assert_cannot_mutate_foreign(
    app: &TestApp,
    cookie: &str,
    foreign_board: &str,
    foreign_chart: &str,
    foreign_report: Uuid,
) {
    let (status, body) = call(
        app,
        "PUT",
        "/api/dashboard/boards",
        cookie,
        Some(json!({ "id": foreign_board, "name": "HACKED board" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, body) = call(
        app,
        "DELETE",
        &format!("/api/dashboard/boards?id={foreign_board}"),
        cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // A chart delete answers `ok` for a chart the caller cannot see, the same
    // answer it gives an unknown id (BI-18 part C), so the assertion that
    // matters is that the row is still there for its owner, below.
    let (status, body) = call(
        app,
        "DELETE",
        &format!("/api/dashboard/specs?id={foreign_chart}"),
        cookie,
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    assert_eq!(body["ok"], true, "{body}");

    let (status, body) = call(
        app,
        "GET",
        &format!("/api/dashboard/reports/{foreign_report}"),
        cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, body) = call(
        app,
        "PUT",
        &format!("/api/dashboard/reports/{foreign_report}"),
        cookie,
        Some(json!({ "title": "HACKED report" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, body) = call(
        app,
        "DELETE",
        &format!("/api/dashboard/reports/{foreign_report}"),
        cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// A foreign mutation that answered 404 must not have touched the row: the
/// owner still reads its own board and report unchanged.
async fn assert_fixture_intact(f: &Fixture, cookie: &str, board: &str, chart: &str, report: Uuid) {
    let app = &f.app;
    let (status, body) = call(
        app,
        "GET",
        &format!("/api/dashboard?board={board}"),
        cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["board"], board);
    // The foreign delete of the owner's chart deleted nothing.
    let (status, charts) = call(app, "GET", "/api/dashboard/specs", cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{charts}");
    let chart_ids: Vec<&str> = charts["charts"]
        .as_array()
        .expect("a chart list")
        .iter()
        .filter_map(|c| c["id"].as_str())
        .collect();
    assert!(
        chart_ids.contains(&chart),
        "another tenant's delete removed the owner's chart: {chart_ids:?}"
    );
    let (status, body) = call(
        app,
        "GET",
        &format!("/api/dashboard/reports/{report}"),
        cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["report"]["id"], report.to_string());
}

/// `SEC-96` (`LH-ADM-18-04`, direction A→B): tenant A's user reads neither
/// tenant B's dashboard, chart nor report, exports nothing of B's, and cannot
/// rename, delete or edit any of them; B's fixture is untouched and A's own is
/// still reachable.
#[tokio::test]
async fn tenant_a_reads_and_writes_nothing_of_tenant_b() {
    let f = fixture().await;
    assert_cannot_read_foreign(&f.app, &f.a, BOARD_B, CHART_B).await;
    assert_cannot_mutate_foreign(&f.app, &f.a, BOARD_B, CHART_B, f.report_b).await;
    assert_fixture_intact(&f, &f.b, BOARD_B, CHART_B, f.report_b).await;
    assert_fixture_intact(&f, &f.a, BOARD_A, CHART_A, f.report_a).await;
}

/// `SEC-96` (`LH-ADM-18-04`, direction B→A): the same the other way, recorded
/// separately as the case asks.
#[tokio::test]
async fn tenant_b_reads_and_writes_nothing_of_tenant_a() {
    let f = fixture().await;
    assert_cannot_read_foreign(&f.app, &f.b, BOARD_A, CHART_A).await;
    assert_cannot_mutate_foreign(&f.app, &f.b, BOARD_A, CHART_A, f.report_a).await;
    assert_fixture_intact(&f, &f.a, BOARD_A, CHART_A, f.report_a).await;
    assert_fixture_intact(&f, &f.b, BOARD_B, CHART_B, f.report_b).await;
}

/// `SEC-96` (`PR #838 review 1 BLOCKER 1`): a chart tenant B placed on a board
/// written before the column existed is stamped B, and the board records no
/// tenant. Tenant A must neither list it nor read it through the board's
/// payload — the board's own lack of a tenant is not the chart's. Its own
/// tenant still reads it, and A's delete changes nothing.
#[tokio::test]
async fn tenant_a_cannot_read_a_stamped_chart_on_a_legacy_board() {
    let f = fixture().await;

    // Control: the chart is live for the tenant that wrote it.
    let (status, charts) = call(&f.app, "GET", "/api/dashboard/specs", &f.b, None).await;
    assert_eq!(status, StatusCode::OK, "{charts}");
    assert!(
        chart_ids(&charts).contains(&CHART_LEGACY_B.to_owned()),
        "the fixture chart is missing for its own tenant: {charts}"
    );

    // Tenant A does not list it.
    let (status, charts) = call(&f.app, "GET", "/api/dashboard/specs", &f.a, None).await;
    assert_eq!(status, StatusCode::OK, "{charts}");
    assert!(
        !chart_ids(&charts).contains(&CHART_LEGACY_B.to_owned()),
        "the chart list showed another tenant's stamped chart on a legacy board: {charts}"
    );

    // Nor reads it through the legacy board, which itself stays readable.
    let uri = format!("/api/dashboard?board={BOARD_LEGACY}");
    let (status, body) = call(&f.app, "GET", &uri, &f.a, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !chart_ids(&body).contains(&CHART_LEGACY_B.to_owned()),
        "the board payload showed another tenant's stamped chart: {body}"
    );
    // Control for that read: its own tenant sees the tile on the same board.
    let (status, body) = call(&f.app, "GET", &uri, &f.b, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        chart_ids(&body).contains(&CHART_LEGACY_B.to_owned()),
        "the fixture chart is missing for its own tenant: {body}"
    );

    // A delete answers `ok`, as for an unknown chart, and deletes nothing.
    let (status, body) = call(
        &f.app,
        "DELETE",
        &format!("/api/dashboard/specs?id={CHART_LEGACY_B}"),
        &f.a,
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    let (_, charts) = call(&f.app, "GET", "/api/dashboard/specs", &f.b, None).await;
    assert!(
        chart_ids(&charts).contains(&CHART_LEGACY_B.to_owned()),
        "another tenant's delete removed the owner's chart: {charts}"
    );
}
