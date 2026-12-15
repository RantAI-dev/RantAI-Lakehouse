//! `SEC-88` (`LH-GOV-6-02`): public dashboard links read data as the live
//! intersection of the publisher (creator) and `Dashboard Viewer`, failing
//! closed (`404 not_found`) on missing/disabled/deleted/revoked/narrowed
//! creators.
//!
//! Regression suite covering:
//! 1. QA repro: narrow creator -> masked values & filtered row count (not raw admin rows).
//! 2. Admin creator + mask on `Dashboard Viewer` -> still masked.
//! 3. Mask added AFTER link creation applies on next request even with warm cache.
//! 4. Creator table access narrowed (or `Dashboard Viewer` narrowed) -> 404 on data, unlock, and map.
//! 5. Creator disabled or deleted -> 404.
//! 6. Creator loses `manage` (restricted mark, ACL removed, `dashboard:write` removed, or `dashboard:read` removed) -> 404.
//! 7. Creator removed from link's tenant -> 404 on data and unlock.
//! 8. Service identity attempts to create link -> 400.
//! 9. Second manager updates link expiry -> link rebinds to them (audited) and reads as them.
//! 10. `__principal_id__` (`{{principal_id}}`) row filter uses creator's id.
//! 11. Two creators' links on same mart get separate cached results.
//! 12. Creator with downloads denied -> 403 at creation, 404 live revocation on existing link.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::{
    CATALOG_TENANT, TestApp, create_principal_with_permissions, in_the_catalog_tenant,
    session_cookie_for_user, spin_up_with_env,
};
use lakehouse_store::dashboard_access::{NewRule, replace_item};
use lakehouse_store::governance::{self, CreatePolicyInput};
use lakehouse_store::public_links as links;
use lakehouse_store::reporting_settings::{self, ReportingSettings};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

const BOARD_A: &str = "b_sec88_a";
const BOARD_B: &str = "b_sec88_b";
const MART: &str = "mart_customers";
const SECRET_MART: &str = "mart_secret";
const OTHER_TENANT: &str = "11111111-1111-4111-8111-000000000002";

fn rows(meta: &[(&str, &str)], data: &[Value]) -> ResponseTemplate {
    let count = data.len();
    let meta: Vec<Value> = meta
        .iter()
        .map(|(name, ty)| json!({ "name": name, "type": ty }))
        .collect();
    ResponseTemplate::new(200).set_body_json(json!({
        "meta": meta,
        "data": data,
        "rows": count,
    }))
}

fn board_row(id: &str) -> Value {
    json!({
        "id": id,
        "name": format!("Board {id}"),
        "description": "",
        "created_by": "test",
        "layout_json": "",
        "filters_json": "",
        "public_token": "",
        "embed_enabled": "0",
        "folder_id": "",
        "owner_id": "",
        "created_at": "2026-10-01 00:00:00",
    })
}

fn chart_row(id: &str, board: &str, mart: &str, map_id: Option<&str>) -> Value {
    let mut def = json!({
        "title": id,
        "kind": "table",
        "mart": mart,
        "dimension": "email",
        "measures": ["visitors"],
    });
    if let Some(mid) = map_id {
        def["mapId"] = json!(mid);
    }
    let spec = json!({
        "id": id,
        "title": id,
        "kind": "table",
        "mart": mart,
        "sql": format!("SELECT email, region, visitors FROM serving.{mart}"),
        "x": "email",
        "y": "visitors",
    });
    json!({
        "id": id,
        "board": board,
        "created_by": "ui",
        "created_at": "2026-10-01 00:00:00",
        "spec_json": json!({ "spec": spec, "def": def, "hasYear": false }).to_string(),
    })
}

/// Recording `ClickHouse` stand-in that serves boards, charts, `system.columns`,
/// `system.tables`, `system.parts` (for live result cache fingerprinting), and
/// evaluates mask/filter presence in tile queries so tests assert on BOTH the
/// rewritten SQL sent to `ClickHouse` and the HTTP JSON rows returned.
#[derive(Clone)]
struct FakeCh {
    boards: Vec<Value>,
    charts: Vec<Value>,
    log: Arc<Mutex<Vec<String>>>,
}

impl FakeCh {
    fn new(boards: Vec<Value>, charts: Vec<Value>) -> Self {
        Self {
            boards,
            charts,
            log: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn tile_queries(&self, mart: &str) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|sql| {
                sql.contains(&format!("serving.{mart}"))
                    && !sql.contains("FROM system.")
                    && !sql.contains("FROM console.")
            })
            .cloned()
            .collect()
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

impl FakeCh {
    fn system_columns_response() -> ResponseTemplate {
        let mut cols = Vec::new();
        for tbl in [MART, SECRET_MART] {
            for (name, ty) in [
                ("email", "String"),
                ("region", "String"),
                ("owner_id", "String"),
                ("visitors", "UInt32"),
            ] {
                cols.push(json!({
                    "table": tbl,
                    "name": name,
                    "type": ty,
                    "default_kind": "",
                    "default_expression": "",
                }));
            }
        }
        rows(
            &[
                ("table", "String"),
                ("name", "String"),
                ("type", "String"),
                ("default_kind", "String"),
                ("default_expression", "String"),
            ],
            &cols,
        )
    }

    fn mart_rows_response(sql: &str) -> ResponseTemplate {
        let masked = sql.contains("'***'") || sql.contains("AS email");
        let email = if masked {
            "***"
        } else {
            "alice@secret.example"
        };
        let data = if sql.contains("'Bali'") {
            vec![json!({ "email": email, "region": "Bali", "visitors": 10 })]
        } else if sql.contains("'Java'") {
            vec![json!({ "email": email, "region": "Java", "visitors": 20 })]
        } else {
            vec![
                json!({ "email": email, "region": "Bali", "visitors": 10 }),
                json!({ "email": email, "region": "Java", "visitors": 20 }),
                json!({ "email": email, "region": "Sumatra", "visitors": 30 }),
            ]
        };
        rows(
            &[
                ("email", "String"),
                ("region", "String"),
                ("visitors", "UInt32"),
            ],
            &data,
        )
    }
}

impl Respond for FakeCh {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let sql = String::from_utf8_lossy(&request.body).into_owned();
        self.log.lock().unwrap().push(sql.clone());

        if sql.contains("FROM console.bi_chart") {
            return rows(
                &[
                    ("id", "String"),
                    ("board", "String"),
                    ("created_by", "String"),
                    ("created_at", "String"),
                    ("spec_json", "String"),
                ],
                &self.charts,
            );
        }
        if sql.contains("FROM console.bi_board") {
            let filtered: Vec<Value> = if let Some(at) = sql.find("id='") {
                let rest = &sql[at + "id='".len()..];
                let wanted = &rest[..rest.find('\'').unwrap_or(rest.len())];
                self.boards
                    .iter()
                    .filter(|b| b["id"] == wanted)
                    .cloned()
                    .collect()
            } else {
                self.boards.clone()
            };
            return rows(&[], &filtered);
        }
        if sql.contains("FROM system.columns") {
            return Self::system_columns_response();
        }
        if sql.contains("FROM system.tables") {
            return rows(
                &[
                    ("database", "String"),
                    ("name", "String"),
                    ("engine", "String"),
                    ("create_table_query", "String"),
                ],
                &[],
            );
        }
        if sql.contains("FROM system.parts") {
            return rows(
                &[
                    ("database", "String"),
                    ("table", "String"),
                    ("modified", "String"),
                    ("row_count", "String"),
                ],
                &[
                    json!({
                        "database": "serving",
                        "table": MART,
                        "modified": "2026-10-01 00:00:00",
                        "row_count": "3",
                    }),
                    json!({
                        "database": "serving",
                        "table": SECRET_MART,
                        "modified": "2026-10-01 00:00:00",
                        "row_count": "2",
                    }),
                ],
            );
        }
        if sql.contains("count() AS n") {
            let n = if sql.contains("'Bali'") || sql.contains("'Java'") {
                1
            } else {
                3
            };
            return rows(&[("n", "UInt64")], &[json!({ "n": n })]);
        }
        if sql.contains(&format!("serving.{MART}"))
            || sql.contains(&format!("serving.{SECRET_MART}"))
        {
            return Self::mart_rows_response(&sql);
        }
        rows(&[], &[])
    }
}

struct Harness {
    app: TestApp,
    fake: FakeCh,
    _ch: MockServer,
}

async fn harness(boards: Vec<Value>, charts: Vec<Value>) -> Harness {
    let fake = FakeCh::new(boards, charts);
    let ch = fake.serve().await;
    let mut env = HashMap::new();
    env.insert("CH_URL".to_owned(), ch.uri());
    env.insert("CATALOG_TENANT_ID".to_owned(), CATALOG_TENANT.to_owned());
    let app = spin_up_with_env(&env).await;
    Harness { app, fake, _ch: ch }
}

struct User {
    id: Uuid,
    role_id: Uuid,
    role_name: String,
    cookie: String,
}

async fn create_user(pool: &PgPool, permissions: &str, tenant: &str) -> User {
    let id = create_principal_with_permissions(pool, permissions).await;
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
        .bind(id)
        .bind(tenant.parse::<Uuid>().unwrap())
        .execute(pool)
        .await
        .unwrap();
    let (role_id, role_name): (Uuid, String) = sqlx::query_as(
        "SELECT r.id, r.name FROM role r \
         JOIN app_user_role ur ON ur.role_id = r.id \
         WHERE ur.user_id = $1 LIMIT 1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    let cookie = session_cookie_for_user(pool, id).await;
    User {
        id,
        role_id,
        role_name,
        cookie,
    }
}

async fn add_policy(
    pool: &PgPool,
    name: &str,
    role_name: &str,
    table: &str,
    mask: &[&str],
    row_filter: Option<&str>,
) {
    let mut cond = json!({
        "roles": [role_name],
        "table": table,
    });
    if !mask.is_empty() {
        cond["mask"] = json!(mask);
    }
    if let Some(rf) = row_filter {
        cond["rowFilter"] = json!(rf);
    }
    governance::create_policy(
        pool,
        &CreatePolicyInput {
            name: name.to_owned(),
            kind: "Row filter".to_owned(),
            subjects: role_name.to_owned(),
            resources: table.to_owned(),
            effect: "Permit with obligation".to_owned(),
            conditions: Some(cond.to_string()),
            activate: true,
            owner: None,
        },
    )
    .await
    .expect("seed governance policy");
}

async fn narrow_role_id(pool: &PgPool, role_id: Uuid, grants: &[(&str, &str)]) {
    sqlx::query("UPDATE role SET read_scope = 'listed' WHERE id = $1")
        .bind(role_id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM role_read_grant WHERE role_id = $1")
        .bind(role_id)
        .execute(pool)
        .await
        .unwrap();
    for (schema, table) in grants {
        sqlx::query(
            "INSERT INTO role_read_grant (role_id, schema_name, table_name) VALUES ($1, $2, $3)",
        )
        .bind(role_id)
        .bind(schema)
        .bind(table)
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn narrow_role_by_name(pool: &PgPool, role_name: &str, grants: &[(&str, &str)]) {
    let role_id: Uuid = sqlx::query_scalar("SELECT id FROM role WHERE name = $1")
        .bind(role_name)
        .fetch_one(pool)
        .await
        .unwrap();
    narrow_role_id(pool, role_id, grants).await;
}

fn in_days(days: i64) -> String {
    (OffsetDateTime::now_utc() + Duration::days(days))
        .format(&Rfc3339)
        .unwrap()
}

async fn put_link(h: &Harness, cookie: &str, body: Value) -> (StatusCode, Value) {
    let resp = h
        .app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/dashboard/public-link")
                .header("cookie", cookie)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

async fn open_link(h: &Harness, token: &str, ticket: Option<&str>) -> (StatusCode, Value) {
    let mut req = Request::builder().uri(format!("/api/public/dashboard/{token}"));
    if let Some(t) = ticket {
        req = req.header("x-public-link-ticket", t);
    }
    let resp = h
        .app
        .router
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

async fn unlock_link(h: &Harness, token: &str, password: &str) -> (StatusCode, Value) {
    let resp = h
        .app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/public/dashboard/{token}/unlock"))
                .header("content-type", "application/json")
                .body(Body::from(json!({ "password": password }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

async fn open_map(h: &Harness, token: &str, map_id: &str) -> StatusCode {
    let resp = h
        .app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/public/dashboard/{token}/maps/{map_id}/geojson"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    resp.status()
}

// ── 1. QA repro: narrow creator -> masked values & filtered row count ────────

#[tokio::test]
async fn sec88_narrow_creator_applies_masks_and_row_filter_on_public_link() {
    let h = harness(
        vec![board_row(BOARD_A)],
        vec![chart_row("c1", BOARD_A, MART, None)],
    )
    .await;
    let creator = create_user(
        &h.app.pool,
        "dashboard:read,dashboard:write",
        CATALOG_TENANT,
    )
    .await;
    add_policy(
        &h.app.pool,
        "sec88-narrow-creator",
        &creator.role_name,
        &format!("serving.{MART}"),
        &["email"],
        Some("region = 'Bali'"),
    )
    .await;

    let (status, made) = put_link(
        &h,
        &creator.cookie,
        json!({ "board": BOARD_A, "expiresAt": in_days(7) }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let token = made["link"]["token"].as_str().unwrap();

    let (status, body) = open_link(&h, token, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let tile_rows = body["results"]["c1"]["rows"].as_array().expect("tile rows");
    assert_eq!(
        tile_rows.len(),
        1,
        "filtered row count, not raw 3 rows: {body}"
    );
    assert_eq!(tile_rows[0]["email"], "***", "email must be masked: {body}");
    assert_eq!(tile_rows[0]["region"], "Bali", "{body}");

    let queries = h.fake.tile_queries(MART);
    assert!(!queries.is_empty(), "tile query must run");
    assert!(
        queries
            .iter()
            .all(|q| q.contains("'***'") && q.contains("region = 'Bali'")),
        "every tile query must carry the creator's mask and row filter: {queries:?}"
    );
}

// ── 2. Admin creator + mask on Dashboard Viewer -> still masked ──────────────

#[tokio::test]
async fn sec88_admin_creator_still_honors_dashboard_viewer_mask() {
    let h = harness(
        vec![board_row(BOARD_A)],
        vec![chart_row("c1", BOARD_A, MART, None)],
    )
    .await;
    let admin = create_user(&h.app.pool, "*:*", CATALOG_TENANT).await;
    add_policy(
        &h.app.pool,
        "sec88-dv-mask",
        "Dashboard Viewer",
        &format!("serving.{MART}"),
        &["email"],
        None,
    )
    .await;

    let (status, made) = put_link(
        &h,
        &admin.cookie,
        json!({ "board": BOARD_A, "expiresAt": in_days(7) }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let token = made["link"]["token"].as_str().unwrap();

    let (status, body) = open_link(&h, token, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"]["c1"]["rows"][0]["email"], "***", "{body}");
    let queries = h.fake.tile_queries(MART);
    assert!(
        queries.iter().any(|q| q.contains("'***'")),
        "Dashboard Viewer mask must apply even when publisher is admin: {queries:?}"
    );
}

// ── 3. Mask added AFTER link creation applies even with warm cache ───────────

#[tokio::test]
async fn sec88_mask_added_after_link_creation_applies_despite_warm_cache() {
    let h = harness(
        vec![board_row(BOARD_A)],
        vec![chart_row("c1", BOARD_A, MART, None)],
    )
    .await;
    let creator = create_user(
        &h.app.pool,
        "dashboard:read,dashboard:write",
        CATALOG_TENANT,
    )
    .await;
    let (status, made) = put_link(
        &h,
        &creator.cookie,
        json!({ "board": BOARD_A, "expiresAt": in_days(7) }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let token = made["link"]["token"].as_str().unwrap();

    // First open: warms the result cache with unmasked rows.
    let (status, first) = open_link(&h, token, None).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(
        first["results"]["c1"]["rows"][0]["email"],
        "alice@secret.example"
    );
    let count_after_first = h.fake.tile_queries(MART).len();

    // Second open: proves the cache is actually warm (no new tile query).
    let (status, second) = open_link(&h, token, None).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(
        h.fake.tile_queries(MART).len(),
        count_after_first,
        "result cache should be warm on the second open"
    );

    // Add a mask on the creator's role AFTER link creation and cache warm-up.
    add_policy(
        &h.app.pool,
        "sec88-post-create-mask",
        &creator.role_name,
        &format!("serving.{MART}"),
        &["email"],
        None,
    )
    .await;

    // Next request must miss the old unmasked cache entry and serve masked data.
    let (status, third) = open_link(&h, token, None).await;
    assert_eq!(status, StatusCode::OK, "{third}");
    assert_eq!(
        third["results"]["c1"]["rows"][0]["email"], "***",
        "newly added mask must apply immediately even with warm cache: {third}"
    );
    assert!(
        h.fake.tile_queries(MART).len() > count_after_first,
        "new rewritten SQL must trigger a fresh query"
    );
}

// ── 4. Creator (or Dashboard Viewer) table access narrowed -> 404 everywhere ─

#[tokio::test]
async fn sec88_narrowed_creator_table_access_returns_404_on_data_unlock_and_map() {
    let map_id = "m_sec88_test_map";
    let h = harness(
        vec![board_row(BOARD_A)],
        vec![chart_row("c1", BOARD_A, SECRET_MART, Some(map_id))],
    )
    .await;
    let creator = create_user(
        &h.app.pool,
        "dashboard:read,dashboard:write",
        CATALOG_TENANT,
    )
    .await;

    // Create a password-protected link while creator can still read SECRET_MART.
    let (status, made) = put_link(
        &h,
        &creator.cookie,
        json!({
            "board": BOARD_A,
            "expiresAt": in_days(7),
            "password": "correct horse battery",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let token = made["link"]["token"].as_str().unwrap().to_owned();

    // Verify unlock works before narrowing.
    let (status, unlocked) = unlock_link(&h, &token, "correct horse battery").await;
    assert_eq!(status, StatusCode::OK, "{unlocked}");
    let ticket = unlocked["ticket"].as_str().unwrap().to_owned();
    let (status, _) = open_link(&h, &token, Some(&ticket)).await;
    assert_eq!(status, StatusCode::OK);

    // Narrow the creator's role to ONLY `serving.mart_customers` (NOT `mart_secret`),
    // while `Dashboard Viewer` remains unrestricted (`read_scope = 'all'`).
    narrow_role_id(&h.app.pool, creator.role_id, &[("serving", MART)]).await;

    let before_queries = h.fake.tile_queries(SECRET_MART).len();
    let (data_status, data_body) = open_link(&h, &token, Some(&ticket)).await;
    assert_eq!(data_status, StatusCode::NOT_FOUND, "{data_body}");
    assert_eq!(data_body, json!({ "error": "not_found" }));

    let (unlock_status, unlock_body) = unlock_link(&h, &token, "correct horse battery").await;
    assert_eq!(unlock_status, StatusCode::NOT_FOUND, "{unlock_body}");
    assert_eq!(unlock_body, json!({ "error": "not_found" }));

    let map_status = open_map(&h, &token, map_id).await;
    assert_eq!(map_status, StatusCode::NOT_FOUND);

    assert_eq!(
        h.fake.tile_queries(SECRET_MART).len(),
        before_queries,
        "no data SQL may be dispatched when creator cannot read the table"
    );
}

#[tokio::test]
async fn sec88_narrowed_dashboard_viewer_table_access_also_returns_404() {
    let map_id = "m_sec88_dv_map";
    let h = harness(
        vec![board_row(BOARD_A)],
        vec![chart_row("c1", BOARD_A, SECRET_MART, Some(map_id))],
    )
    .await;
    let admin = create_user(&h.app.pool, "*:*", CATALOG_TENANT).await;
    let (status, made) = put_link(
        &h,
        &admin.cookie,
        json!({
            "board": BOARD_A,
            "expiresAt": in_days(7),
            "password": "correct horse battery",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let token = made["link"]["token"].as_str().unwrap();

    // Admin has unrestricted table access, but Dashboard Viewer is narrowed off SECRET_MART.
    narrow_role_by_name(&h.app.pool, "Dashboard Viewer", &[("serving", MART)]).await;

    let (data_status, data_body) = open_link(&h, token, None).await;
    assert_eq!(data_status, StatusCode::NOT_FOUND, "{data_body}");
    let (unlock_status, _) = unlock_link(&h, token, "correct horse battery").await;
    assert_eq!(unlock_status, StatusCode::NOT_FOUND);
    assert_eq!(open_map(&h, token, map_id).await, StatusCode::NOT_FOUND);
}

// ── 5. Creator disabled or deleted -> 404 ────────────────────────────────────

#[tokio::test]
async fn sec88_disabled_or_deleted_creator_returns_404() {
    let h = harness(
        vec![board_row(BOARD_A), board_row(BOARD_B)],
        vec![
            chart_row("c1", BOARD_A, MART, None),
            chart_row("c2", BOARD_B, MART, None),
        ],
    )
    .await;

    // Case A: disabled creator.
    let creator_a = create_user(
        &h.app.pool,
        "dashboard:read,dashboard:write",
        CATALOG_TENANT,
    )
    .await;
    let (status, made_a) = put_link(
        &h,
        &creator_a.cookie,
        json!({
            "board": BOARD_A,
            "expiresAt": in_days(7),
            "password": "secret passphrase",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made_a}");
    let token_a = made_a["link"]["token"].as_str().unwrap();

    sqlx::query("UPDATE app_user SET status = 'inactive' WHERE id = $1")
        .bind(creator_a.id)
        .execute(&h.app.pool)
        .await
        .unwrap();

    let (status, body) = open_link(&h, token_a, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (unlock_status, _) = unlock_link(&h, token_a, "secret passphrase").await;
    assert_eq!(unlock_status, StatusCode::NOT_FOUND);

    // Case B: deleted creator (FK on dashboard_public_link.created_by sets NULL or removes user row).
    let creator_b = create_user(
        &h.app.pool,
        "dashboard:read,dashboard:write",
        CATALOG_TENANT,
    )
    .await;
    let (status, made_b) = put_link(
        &h,
        &creator_b.cookie,
        json!({ "board": BOARD_B, "expiresAt": in_days(7) }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made_b}");
    let token_b = made_b["link"]["token"].as_str().unwrap();

    // Remove the user row (cascades memberships/sessions, sets created_by NULL).
    sqlx::query("DELETE FROM app_user WHERE id = $1")
        .bind(creator_b.id)
        .execute(&h.app.pool)
        .await
        .unwrap();

    let (status, body) = open_link(&h, token_b, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

// ── 6. Creator loses manage (restricted mark, ACL removed, dashboard:write/read removed) ─

#[tokio::test]
async fn sec88_creator_losing_manage_or_read_returns_404() {
    let h = harness(
        vec![board_row(BOARD_A)],
        vec![chart_row("c1", BOARD_A, MART, None)],
    )
    .await;
    let creator = create_user(
        &h.app.pool,
        "dashboard:read,dashboard:write",
        CATALOG_TENANT,
    )
    .await;
    let (status, made) = put_link(
        &h,
        &creator.cookie,
        json!({ "board": BOARD_A, "expiresAt": in_days(7) }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let token = made["link"]["token"].as_str().unwrap();

    // Baseline: works while creator manages the board.
    let (status, _) = open_link(&h, token, None).await;
    assert_eq!(status, StatusCode::OK);

    // Sub-case A: board marked restricted ("only the people listed") without listing creator.
    replace_item(&h.app.pool, "board", BOARD_A, &[], true, Some(creator.id))
        .await
        .unwrap();
    let (status, body) = open_link(&h, token, None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "restricted board without creator in ACL must 404: {body}"
    );

    // Sub-case B: grant explicit ACL manage -> works again; downgrade/remove ACL -> 404.
    replace_item(
        &h.app.pool,
        "board",
        BOARD_A,
        &[NewRule {
            user_id: Some(creator.id),
            role_id: None,
            level: "manage".to_owned(),
        }],
        true,
        Some(creator.id),
    )
    .await
    .unwrap();
    let (status, _) = open_link(&h, token, None).await;
    assert_eq!(status, StatusCode::OK);

    // Downgrade ACL from manage to edit -> 404.
    replace_item(
        &h.app.pool,
        "board",
        BOARD_A,
        &[NewRule {
            user_id: Some(creator.id),
            role_id: None,
            level: "edit".to_owned(),
        }],
        true,
        Some(creator.id),
    )
    .await
    .unwrap();
    let (status, body) = open_link(&h, token, None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "downgraded ACL (edit instead of manage) must 404: {body}"
    );

    // Lift restriction so creator manages via `dashboard:write` again.
    replace_item(&h.app.pool, "board", BOARD_A, &[], false, Some(creator.id))
        .await
        .unwrap();
    let (status, _) = open_link(&h, token, None).await;
    assert_eq!(status, StatusCode::OK);

    // Sub-case C: remove `dashboard:write` from creator's role (leaving only `dashboard:read`) -> 404.
    sqlx::query("UPDATE role SET permissions = 'dashboard:read' WHERE id = $1")
        .bind(creator.role_id)
        .execute(&h.app.pool)
        .await
        .unwrap();
    let (status, body) = open_link(&h, token, None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "removing dashboard:write must 404: {body}"
    );

    // Sub-case D: give back `dashboard:write` but remove `dashboard:read` -> 404.
    sqlx::query("UPDATE role SET permissions = 'dashboard:write' WHERE id = $1")
        .bind(creator.role_id)
        .execute(&h.app.pool)
        .await
        .unwrap();
    let (status, body) = open_link(&h, token, None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "removing dashboard:read must 404: {body}"
    );
}

// ── 7. Creator removed from link's tenant -> 404 on data & unlock ────────────

#[tokio::test]
async fn sec88_creator_removed_from_link_tenant_returns_404_on_data_and_unlock() {
    let h = harness(
        vec![board_row(BOARD_A)],
        vec![chart_row("c1", BOARD_A, MART, None)],
    )
    .await;
    let creator = create_user(&h.app.pool, "dashboard:read,dashboard:write", OTHER_TENANT).await;
    let (status, made) = put_link(
        &h,
        &creator.cookie,
        json!({
            "board": BOARD_A,
            "expiresAt": in_days(7),
            "password": "tenant secret pass",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let token = made["link"]["token"].as_str().unwrap();

    sqlx::query("DELETE FROM app_user_tenant WHERE user_id = $1")
        .bind(creator.id)
        .execute(&h.app.pool)
        .await
        .unwrap();

    let (status, body) = open_link(&h, token, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (unlock_status, unlock_body) = unlock_link(&h, token, "tenant secret pass").await;
    assert_eq!(unlock_status, StatusCode::NOT_FOUND, "{unlock_body}");
}

// ── 9. Service identity attempts to create link -> 400 ───────────────────────

#[tokio::test]
async fn sec88_service_identity_cannot_create_public_link() {
    const SVC_TOKEN: &str = "svc-sec88-public-link-refused-token";
    let h = harness(
        vec![board_row(BOARD_A)],
        vec![chart_row("c1", BOARD_A, MART, None)],
    )
    .await;
    let identity = lakehouse_store::identity::create_service_identity(
        &h.app.pool,
        &lakehouse_store::identity::CreateServiceIdentityInput {
            name: "sec88-svc".to_owned(),
            scopes: vec!["dashboard:read".to_owned(), "dashboard:write".to_owned()],
            environment: "test".to_owned(),
        },
    )
    .await
    .unwrap();
    lakehouse_auth::service_token::ensure_service_credential(
        &h.app.pool,
        identity.id.parse().unwrap(),
        &lakehouse_auth::Secret::new(SVC_TOKEN.to_owned()),
    )
    .await
    .unwrap();

    let resp = h
        .app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/dashboard/public-link")
                .header("authorization", format!("Bearer {SVC_TOKEN}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "board": BOARD_A, "expiresAt": in_days(7) }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("signed-in user"),
        "{body}"
    );
    assert!(
        links::get_for_board(&h.app.pool, BOARD_A)
            .await
            .unwrap()
            .is_none(),
        "no link row may be created by a service identity"
    );
}

// ── 10. Second manager updates link expiry -> rebinds (audited) & reads as them ─

#[tokio::test]
async fn sec88_second_manager_updating_expiry_rebinds_creator_audits_and_reads_as_them() {
    let h = harness(
        vec![board_row(BOARD_A)],
        vec![chart_row("c1", BOARD_A, MART, None)],
    )
    .await;
    let mgr_a = create_user(
        &h.app.pool,
        "dashboard:read,dashboard:write",
        CATALOG_TENANT,
    )
    .await;
    let mgr_b = create_user(
        &h.app.pool,
        "dashboard:read,dashboard:write",
        CATALOG_TENANT,
    )
    .await;

    // Manager A has an email mask + Bali filter; Manager B has a Java filter and no mask.
    add_policy(
        &h.app.pool,
        "sec88-mgr-a",
        &mgr_a.role_name,
        &format!("serving.{MART}"),
        &["email"],
        Some("region = 'Bali'"),
    )
    .await;
    add_policy(
        &h.app.pool,
        "sec88-mgr-b",
        &mgr_b.role_name,
        &format!("serving.{MART}"),
        &[],
        Some("region = 'Java'"),
    )
    .await;

    // Manager A creates the link.
    let (status, made) = put_link(
        &h,
        &mgr_a.cookie,
        json!({ "board": BOARD_A, "expiresAt": in_days(7) }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let token = made["link"]["token"].as_str().unwrap().to_owned();

    // Opening reads as Manager A (masked, Bali).
    let (status, body_a) = open_link(&h, &token, None).await;
    assert_eq!(status, StatusCode::OK, "{body_a}");
    assert_eq!(body_a["results"]["c1"]["rows"][0]["email"], "***");
    assert_eq!(body_a["results"]["c1"]["rows"][0]["region"], "Bali");

    // Manager B updates only the expiry (keeping the same token).
    let (status, updated) = put_link(
        &h,
        &mgr_b.cookie,
        json!({ "board": BOARD_A, "expiresAt": in_days(14) }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["link"]["token"].as_str(), Some(token.as_str()));

    // Verify Postgres link rebound to Manager B.
    let stored = links::get_for_board(&h.app.pool, BOARD_A)
        .await
        .unwrap()
        .expect("live link");
    assert_eq!(stored.created_by, Some(mgr_b.id));

    // Verify audit event `dashboard.public_link_rebind` recorded the ownership change.
    let (rebind_args,): (Value,) = sqlx::query_as(
        "SELECT args FROM audit_event \
         WHERE action = 'dashboard.public_link_rebind' AND resource_id = $1 \
         ORDER BY at DESC LIMIT 1",
    )
    .bind(BOARD_A)
    .fetch_one(&h.app.pool)
    .await
    .expect("dashboard.public_link_rebind audit event must exist");
    assert_eq!(
        rebind_args["previousCreatedBy"].as_str(),
        Some(mgr_a.id.to_string().as_str()),
        "{rebind_args}"
    );
    assert_eq!(
        rebind_args["createdBy"].as_str(),
        Some(mgr_b.id.to_string().as_str()),
        "{rebind_args}"
    );

    // Opening now reads as Manager B (unmasked, Java).
    let (status, body_b) = open_link(&h, &token, None).await;
    assert_eq!(status, StatusCode::OK, "{body_b}");
    assert_eq!(
        body_b["results"]["c1"]["rows"][0]["email"], "alice@secret.example",
        "{body_b}"
    );
    assert_eq!(
        body_b["results"]["c1"]["rows"][0]["region"], "Java",
        "{body_b}"
    );
}

// ── 11. {{principal_id}} (__principal_id__) row filter uses creator's id ─────

#[tokio::test]
async fn sec88_principal_id_placeholder_expands_to_creators_id() {
    let h = harness(
        vec![board_row(BOARD_A)],
        vec![chart_row("c1", BOARD_A, MART, None)],
    )
    .await;
    let creator = create_user(
        &h.app.pool,
        "dashboard:read,dashboard:write",
        CATALOG_TENANT,
    )
    .await;
    add_policy(
        &h.app.pool,
        "sec88-principal-id",
        &creator.role_name,
        &format!("serving.{MART}"),
        &[],
        Some("owner_id = __principal_id__"),
    )
    .await;

    let (status, made) = put_link(
        &h,
        &creator.cookie,
        json!({ "board": BOARD_A, "expiresAt": in_days(7) }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let token = made["link"]["token"].as_str().unwrap();

    let (status, body) = open_link(&h, token, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let expected_literal = format!("'{}'", creator.id);
    let queries = h.fake.tile_queries(MART);
    assert!(!queries.is_empty(), "tile query must run");
    assert!(
        queries
            .iter()
            .all(|q| q.contains(&expected_literal) && !q.contains("__principal_id__")),
        "row filter must expand __principal_id__ to creator id {expected_literal}: {queries:?}"
    );
}

// ── 12. Two creators' links on same mart get separate cached results ─────────

#[tokio::test]
async fn sec88_two_creators_links_on_same_mart_never_share_cached_results() {
    let h = harness(
        vec![board_row(BOARD_A), board_row(BOARD_B)],
        vec![
            chart_row("c_a", BOARD_A, MART, None),
            chart_row("c_b", BOARD_B, MART, None),
        ],
    )
    .await;
    let creator_a = create_user(
        &h.app.pool,
        "dashboard:read,dashboard:write",
        CATALOG_TENANT,
    )
    .await;
    let creator_b = create_user(
        &h.app.pool,
        "dashboard:read,dashboard:write",
        CATALOG_TENANT,
    )
    .await;

    add_policy(
        &h.app.pool,
        "sec88-cache-a",
        &creator_a.role_name,
        &format!("serving.{MART}"),
        &[],
        Some("region = 'Bali'"),
    )
    .await;
    add_policy(
        &h.app.pool,
        "sec88-cache-b",
        &creator_b.role_name,
        &format!("serving.{MART}"),
        &[],
        Some("region = 'Java'"),
    )
    .await;

    let (s1, made_a) = put_link(
        &h,
        &creator_a.cookie,
        json!({ "board": BOARD_A, "expiresAt": in_days(7) }),
    )
    .await;
    assert_eq!(s1, StatusCode::OK, "{made_a}");
    let token_a = made_a["link"]["token"].as_str().unwrap().to_owned();

    let (s2, made_b) = put_link(
        &h,
        &creator_b.cookie,
        json!({ "board": BOARD_B, "expiresAt": in_days(7) }),
    )
    .await;
    assert_eq!(s2, StatusCode::OK, "{made_b}");
    let token_b = made_b["link"]["token"].as_str().unwrap().to_owned();

    // Open A (warms A's cache entry) and open A again (cache hit).
    let (status, bali_first) = open_link(&h, &token_a, None).await;
    assert_eq!(status, StatusCode::OK, "{bali_first}");
    assert_eq!(bali_first["results"]["c_a"]["rows"][0]["region"], "Bali");
    let queries_after_bali = h.fake.tile_queries(MART).len();

    let (status, bali_second) = open_link(&h, &token_a, None).await;
    assert_eq!(status, StatusCode::OK, "{bali_second}");
    assert_eq!(bali_second["results"]["c_a"]["rows"][0]["region"], "Bali");
    assert_eq!(
        h.fake.tile_queries(MART).len(),
        queries_after_bali,
        "second open of A must be a cache hit"
    );

    // Open B (must NOT reuse A's cached Bali rows; must run Java query and cache separately).
    let (status, java_first) = open_link(&h, &token_b, None).await;
    assert_eq!(status, StatusCode::OK, "{java_first}");
    assert_eq!(
        java_first["results"]["c_b"]["rows"][0]["region"], "Java",
        "creator B must see Java, never creator A's cached Bali rows: {java_first}"
    );
    let queries_after_java = h.fake.tile_queries(MART).len();
    assert!(
        queries_after_java > queries_after_bali,
        "creator B must miss A's cache entry"
    );

    // Open B again (cache hit) and A again (still Bali, cache hit).
    let (status, java_second) = open_link(&h, &token_b, None).await;
    assert_eq!(status, StatusCode::OK, "{java_second}");
    assert_eq!(java_second["results"]["c_b"]["rows"][0]["region"], "Java");
    let (status, bali_third) = open_link(&h, &token_a, None).await;
    assert_eq!(status, StatusCode::OK, "{bali_third}");
    assert_eq!(bali_third["results"]["c_a"]["rows"][0]["region"], "Bali");
    assert_eq!(
        h.fake.tile_queries(MART).len(),
        queries_after_java,
        "both A and B should now serve their own separate cached entries"
    );
}

// ── 14. Creator with downloads denied -> enforced on public link ─────────────

#[tokio::test]
async fn sec88_downloads_denied_blocks_public_link_creation_and_live_reads() {
    let h = harness(
        vec![board_row(BOARD_A)],
        vec![chart_row("c1", BOARD_A, MART, None)],
    )
    .await;
    let creator = create_user(
        &h.app.pool,
        "dashboard:read,dashboard:write",
        CATALOG_TENANT,
    )
    .await;
    in_the_catalog_tenant(&h.app.pool, creator.id).await;

    // Create a link while downloads are allowed.
    let (status, made) = put_link(
        &h,
        &creator.cookie,
        json!({
            "board": BOARD_A,
            "expiresAt": in_days(7),
            "password": "download check pass",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let token = made["link"]["token"].as_str().unwrap().to_owned();

    // Baseline: unlock works.
    let (status, _) = unlock_link(&h, &token, "download check pass").await;
    assert_eq!(status, StatusCode::OK);

    // Administrator adds the creator's role to `download_denied_roles`.
    let denied_settings = ReportingSettings {
        time_zone: "UTC".to_owned(),
        week_start: "monday".to_owned(),
        number_locale: "en-US".to_owned(),
        company_palette: Vec::new(),
        fonts: Vec::new(),
        content_sites: Vec::new(),
        download_denied_roles: vec![creator.role_name.clone()],
        report_allowed_domains: Vec::new(),
        public_links_enabled: true,
        result_cache_mode: "default".to_owned(),
        result_cache_minutes: None,
    };
    reporting_settings::upsert(&h.app.pool, &denied_settings, "admin")
        .await
        .unwrap();

    // Live link immediately fails closed with 404 on both data and unlock.
    let (data_status, data_body) = open_link(&h, &token, None).await;
    assert_eq!(data_status, StatusCode::NOT_FOUND, "{data_body}");
    let (unlock_status, unlock_body) = unlock_link(&h, &token, "download check pass").await;
    assert_eq!(unlock_status, StatusCode::NOT_FOUND, "{unlock_body}");

    // Creator is also refused (403) when trying to create/update a public link.
    let (put_status, put_body) = put_link(
        &h,
        &creator.cookie,
        json!({ "board": BOARD_A, "expiresAt": in_days(14) }),
    )
    .await;
    assert_eq!(put_status, StatusCode::FORBIDDEN, "{put_body}");
}
