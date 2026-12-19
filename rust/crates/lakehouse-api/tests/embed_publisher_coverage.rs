//! `SEC-90` (`LH-GOV-6-02`): embed publisher coverage guard.
//!
//! Signed embeds read as the fixed `Dashboard Viewer` role by design (`WS7` D1,
//! `BI-26` decision 10). A dashboard manager whose own live view is narrower
//! than `Dashboard Viewer` — through `"Only these"` table restrictions (direct
//! or behind a `ClickHouse` view), column masks, row filters, or narrower
//! tenant reach — must NOT be able to:
//!
//! 1. Mint a 1-hour `Dashboard Viewer` sample token via `GET /api/dashboard/embed-info`
//!    (`sampleToken` is omitted; `supported` is `false` with an honest `reason`
//!    that names no internal policy, table, or column).
//! 2. Enable embedding (`embed: true`) via `PUT /api/dashboard/boards` (403
//!    refusal; disabling `embed: false` remains permitted for any `manage` holder).
//! 3. Enable embedding via the assistant `enable_embed` tool (refused before an
//!    approval row is written, excluded from `another_approver_exists`, and
//!    refused on replay).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::{TestApp, session_cookie_for_user, spin_up_with_env};
use lakehouse_embed::{EmbedResource, EmbedTarget, verify_embed};
use lakehouse_store::dashboard_access::{NewRule, replace_item};
use lakehouse_store::governance::{self, CreatePolicyInput};
use lakehouse_store::identity::{TableGrant, set_role_table_access};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

const SECRET: &str = "test-embed-secret-sec-90";
const BOARD_SALES: &str = "b_sales";
const BOARD_DIRECT_SECRET: &str = "b_direct_secret";
const BOARD_VIEW_SECRET: &str = "b_view_secret";

/// Recording `ClickHouse` stand-in serving boards, charts, embed events, and
/// `system.tables` view definitions.
#[derive(Clone)]
struct FakeCh {
    boards: Arc<Mutex<Vec<Value>>>,
    charts: Arc<Mutex<Vec<Value>>>,
    views: Arc<Mutex<Vec<Value>>>,
    sources: Arc<Mutex<Vec<Value>>>,
    versions: Arc<Mutex<Vec<Value>>>,
    events: Arc<Mutex<Vec<Value>>>,
    writes: Arc<Mutex<Vec<String>>>,
}

impl FakeCh {
    fn new(boards: Vec<Value>, charts: Vec<Value>, views: Vec<Value>) -> Self {
        Self {
            boards: Arc::new(Mutex::new(boards)),
            charts: Arc::new(Mutex::new(charts)),
            views: Arc::new(Mutex::new(views)),
            sources: Arc::new(Mutex::new(Vec::new())),
            versions: Arc::new(Mutex::new(Vec::new())),
            events: Arc::new(Mutex::new(Vec::new())),
            writes: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn with_sources(self, sources: Vec<Value>) -> Self {
        *self.sources.lock().unwrap() = sources;
        self
    }

    fn with_versions(self, versions: Vec<Value>) -> Self {
        *self.versions.lock().unwrap() = versions;
        self
    }

    fn set_embed_enabled(&self, board_id: &str, enabled: bool) {
        for board in self.boards.lock().unwrap().iter_mut() {
            if board["id"] == board_id {
                board["embed_enabled"] = json!(if enabled { "1" } else { "0" });
            }
        }
    }

    fn board_writes(&self) -> Vec<String> {
        self.writes
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.starts_with("INSERT INTO console.bi_board ("))
            .cloned()
            .collect()
    }

    fn chart_writes(&self) -> Vec<String> {
        self.writes
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.starts_with("INSERT INTO console.bi_chart"))
            .cloned()
            .collect()
    }

    fn source_writes(&self) -> Vec<String> {
        self.writes
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.starts_with("INSERT INTO console.bi_source"))
            .cloned()
            .collect()
    }

    fn embed_event_writes(&self) -> Vec<String> {
        self.writes
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.starts_with("INSERT INTO console.bi_board_embed_event"))
            .cloned()
            .collect()
    }
}

fn board_row(id: &str, embed_enabled: bool) -> Value {
    json!({
        "id": id,
        "name": format!("Board {id}"),
        "description": "",
        "created_by": "test",
        "layout_json": "",
        "filters_json": "[]",
        "public_token": format!("p_{id}"),
        "embed_enabled": if embed_enabled { "1" } else { "0" },
        "folder_id": "",
        "owner_id": "",
        "is_deleted": 0,
        "created_at": "2026-10-10 00:00:00",
        "embed_revoked_before": "0",
        "embed_revoked_jti_json": "[]",
        "embed_origins_json": "[]",
    })
}

fn chart_row(id: &str, board: &str, mart: &str, sql: &str) -> Value {
    let spec = json!({
        "id": id,
        "title": id,
        "kind": "bar",
        "mart": mart,
        "sql": sql,
        "x": "region",
        "y": "revenue",
    });
    let def = json!({
        "title": id,
        "mart": mart,
        "kind": "bar",
        "dimension": "region",
        "measures": ["revenue"],
    });
    json!({
        "id": id,
        "board": board,
        "is_deleted": 0,
        "created_by": "ui",
        "created_at": "2026-10-10 00:00:00",
        "spec_json": json!({ "spec": spec, "def": def, "hasYear": false }).to_string(),
    })
}

fn source_backed_chart_row(id: &str, board: &str, source_id: &str, sql: &str) -> Value {
    let spec = json!({
        "id": id,
        "title": id,
        "kind": "bar",
        "mart": "",
        "sqlSource": source_id,
        "sql": sql,
        "x": "region",
        "y": "revenue",
    });
    let def = json!({
        "title": id,
        "mart": "",
        "sqlSource": source_id,
        "kind": "bar",
        "dimension": "region",
        "measures": ["revenue"],
    });
    json!({
        "id": id,
        "board": board,
        "is_deleted": 0,
        "created_by": "ui",
        "created_at": "2026-10-10 00:00:00",
        "spec_json": json!({ "spec": spec, "def": def, "hasYear": false }).to_string(),
    })
}

fn source_row(id: &str, title: &str, sql: &str) -> Value {
    json!({
        "id": id,
        "title": title,
        "sql": sql,
        "columns_json": json!([
            { "name": "region", "type": "String" },
            { "name": "revenue", "type": "Float64" },
        ]).to_string(),
        "folder_id": "",
        "created_by": "test",
        "updated_at": "2026-10-10 00:00:00",
        "is_deleted": 0,
    })
}

impl FakeCh {
    fn record_insert(&self, sql: &str) {
        self.writes.lock().unwrap().push(sql.to_owned());
        if sql.starts_with("INSERT INTO console.bi_board (")
            && let Some(pos) = sql.find("VALUES (")
        {
            let rest = &sql[pos + "VALUES (".len()..];
            let values = split_top_level(rest);
            if values.len() >= 8 {
                let id = unquote(&values[0]);
                self.set_embed_enabled(&id, values[7].trim() == "1");
            }
        }
    }

    fn query_boards(&self, sql: &str) -> Vec<Value> {
        let boards = self.boards.lock().unwrap();
        if sql.contains("SELECT is_deleted, owner_id, tenant_id FROM console.bi_board") {
            let wanted = extract_id(sql);
            return boards
                .iter()
                .filter(|b| wanted.as_ref().is_none_or(|w| b["id"] == w.as_str()))
                .map(|b| json!({ "is_deleted": b["is_deleted"], "owner_id": b["owner_id"] }))
                .collect();
        }
        if sql.contains("SELECT id, folder_id, owner_id FROM console.bi_board") {
            return boards
                .iter()
                .map(|b| {
                    json!({
                        "id": b["id"],
                        "folder_id": b["folder_id"],
                        "owner_id": b["owner_id"],
                    })
                })
                .collect();
        }
        let wanted = extract_id(sql);
        boards
            .iter()
            .filter(|b| wanted.as_ref().is_none_or(|w| b["id"] == w.as_str()))
            .cloned()
            .collect()
    }
}

impl Respond for FakeCh {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let sql = String::from_utf8_lossy(&request.body).into_owned();
        let rows = |data: Vec<Value>| {
            let n = data.len();
            ResponseTemplate::new(200).set_body_json(json!({ "meta": [], "data": data, "rows": n }))
        };

        if sql.starts_with("INSERT ") {
            self.record_insert(&sql);
            return ResponseTemplate::new(200).set_body_string("Ok.\n");
        }
        if sql.starts_with("DESCRIBE ") {
            return rows(vec![
                json!({ "name": "region", "type": "String" }),
                json!({ "name": "revenue", "type": "Float64" }),
            ]);
        }
        if sql.contains("FROM system.columns") {
            return rows(vec![
                json!({ "name": "region", "type": "String" }),
                json!({ "name": "revenue", "type": "Float64" }),
                json!({ "name": "email", "type": "String" }),
            ]);
        }
        if sql.contains("SELECT toString(count()) AS n FROM system.tables") {
            return rows(vec![json!({ "n": "1" })]);
        }
        if sql.contains("FROM system.tables") {
            let matching = self
                .views
                .lock()
                .unwrap()
                .iter()
                .filter(|v| sql.contains(v["name"].as_str().unwrap_or_default()))
                .cloned()
                .collect();
            return rows(matching);
        }
        if sql.contains("FROM console.bi_source") {
            let wanted = extract_id(&sql);
            return rows(
                self.sources
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|s| wanted.as_ref().is_none_or(|w| s["id"] == w.as_str()))
                    .cloned()
                    .collect(),
            );
        }
        if sql.contains("FROM console.bi_board_version") {
            return rows(self.versions.lock().unwrap().clone());
        }
        if sql.contains("FROM console.bi_chart") {
            let wanted_id = extract_id(&sql);
            let wanted_board = extract_field(&sql, "board");
            return rows(
                self.charts
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|c| wanted_id.as_ref().is_none_or(|w| c["id"] == w.as_str()))
                    .filter(|c| {
                        wanted_board
                            .as_ref()
                            .is_none_or(|w| c["board"] == w.as_str())
                    })
                    .cloned()
                    .collect(),
            );
        }
        if sql.contains("FROM console.bi_board_embed_event") {
            return rows(self.events.lock().unwrap().clone());
        }
        if sql.contains("FROM console.bi_board") {
            return rows(self.query_boards(&sql));
        }

        rows(Vec::new())
    }
}

fn extract_id(sql: &str) -> Option<String> {
    extract_field(sql, "id")
}

fn extract_field(sql: &str, field: &str) -> Option<String> {
    for sep in ["='", " = '"] {
        let needle = format!("{field}{sep}");
        if let Some(at) = sql.find(&needle) {
            let rest = &sql[at + needle.len()..];
            return Some(rest[..rest.find('\'').unwrap_or(rest.len())].to_owned());
        }
    }
    None
}

fn split_top_level(text: &str) -> Vec<String> {
    let text = text.trim_end().trim_end_matches(')');
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            current.push(c);
            if c == '\\' {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            } else if c == '\'' && chars.peek() == Some(&'\'') {
                current.push(chars.next().unwrap());
            } else if c == '\'' {
                quoted = false;
            }
        } else if c == '\'' {
            quoted = true;
            current.push(c);
        } else if c == ',' {
            parts.push(current.trim().to_owned());
            current.clear();
        } else {
            current.push(c);
        }
    }
    if !current.trim().is_empty() {
        parts.push(current.trim().to_owned());
    }
    parts
}

fn unquote(value: &str) -> String {
    value
        .trim()
        .trim_matches('\'')
        .replace("\\\"", "\"")
        .replace("''", "'")
}

async fn spin_up(ch_fake: FakeCh) -> (TestApp, MockServer) {
    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ch_fake)
        .mount(&ch)
        .await;
    let env = HashMap::from([
        ("CH_URL".to_owned(), ch.uri()),
        ("EMBED_SECRET".to_owned(), SECRET.to_owned()),
        (
            "CATALOG_TENANT_ID".to_owned(),
            common::CATALOG_TENANT.to_owned(),
        ),
    ]);
    (spin_up_with_env(&env).await, ch)
}

/// Create a user with a named role and given permissions, optionally placed in
/// the catalog tenant.
async fn create_user_with_role(
    pool: &PgPool,
    role_name: &str,
    permissions: &str,
    in_catalog_tenant: bool,
) -> (Uuid, Uuid, String) {
    let role_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO role (id, name, permissions, description) VALUES ($1, $2, $3, 'sec-90 test role')",
    )
    .bind(role_id)
    .bind(role_name)
    .bind(permissions)
    .execute(pool)
    .await
    .unwrap();

    let user_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO app_user (id, name, username, email, status) VALUES ($1, $2, $3, $4, 'active')",
    )
    .bind(user_id)
    .bind(role_name)
    .bind(format!("sec90-{user_id}"))
    .bind(format!("sec90-{user_id}@test.invalid"))
    .execute(pool)
    .await
    .unwrap();

    sqlx::query("INSERT INTO app_user_role (user_id, role_id) VALUES ($1, $2)")
        .bind(user_id)
        .bind(role_id)
        .execute(pool)
        .await
        .unwrap();

    if in_catalog_tenant {
        common::in_the_catalog_tenant(pool, user_id).await;
    }

    let cookie = session_cookie_for_user(pool, user_id).await;
    (user_id, role_id, cookie)
}

fn manage_rule(user_id: Uuid) -> NewRule {
    NewRule {
        user_id: Some(user_id),
        role_id: None,
        level: "manage".to_owned(),
    }
}

async fn get_embed_info(app: &TestApp, cookie: &str, board: &str) -> (StatusCode, Value) {
    let resp = app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/dashboard/embed-info?board={board}"))
                .header("cookie", cookie)
                .body(Body::empty())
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

async fn put_board_embed(
    app: &TestApp,
    cookie: &str,
    board: &str,
    embed: bool,
) -> (StatusCode, Value) {
    let resp = app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/dashboard/boards")
                .header("content-type", "application/json")
                .header("cookie", cookie)
                .body(Body::from(
                    json!({ "id": board, "embed": embed }).to_string(),
                ))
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

async fn put_board_origins(
    app: &TestApp,
    cookie: &str,
    board: &str,
    origins: &[&str],
) -> (StatusCode, Value) {
    let resp = app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/dashboard/boards")
                .header("content-type", "application/json")
                .header("cookie", cookie)
                .body(Body::from(
                    json!({ "id": board, "embedOrigins": origins }).to_string(),
                ))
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

async fn call_enable_embed(app: &TestApp, cookie: &str, board: &str) -> Value {
    let resp = app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ai/tool")
                .header("content-type", "application/json")
                .header("cookie", cookie)
                .body(Body::from(
                    json!({
                        "tool": "enable_embed",
                        "args": { "board": board, "sites": ["https://app.example"] },
                        "mode": "build",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    body.get("result").cloned().unwrap_or(body)
}

async fn approve(app: &TestApp, cookie: &str, id: &str) -> (StatusCode, Value) {
    let resp = app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/agents/approvals/{id}/decide"))
                .header("content-type", "application/json")
                .header("cookie", cookie)
                .body(Body::from(json!({ "decision": "approved" }).to_string()))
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

async fn approvals_count(app: &TestApp) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM approval_item WHERE action = 'enable_embed'")
        .fetch_one(&app.pool)
        .await
        .unwrap()
}

/// Asserts that all three SEC-90 embed-publishing surfaces refuse cleanly
/// without minting a `sampleToken`, writing to `ClickHouse`, creating an
/// approval row, or leaking any internal identifier in `forbidden_substrings`.
async fn assert_embed_refused(
    app: &TestApp,
    fake: &FakeCh,
    cookie: &str,
    board_id: &str,
    forbidden_substrings: &[&str],
) {
    let (status, body) = get_embed_info(app, cookie, board_id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["supported"], json!(false), "{body}");
    assert!(
        body.get("sampleToken").is_none() || body["sampleToken"].is_null(),
        "must not mint sampleToken: {body}"
    );
    let reason = body["reason"].as_str().expect("refusal reason");
    assert_ne!(reason, "");
    for secret in forbidden_substrings {
        assert!(!reason.contains(secret), "reason leaked {secret}: {reason}");
    }

    let (status, body) = put_board_embed(app, cookie, board_id, true).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let err_text = body["error"].as_str().unwrap_or_default();
    for secret in forbidden_substrings {
        assert!(
            !err_text.contains(secret),
            "403 body leaked {secret}: {err_text}"
        );
    }
    assert_eq!(fake.board_writes(), Vec::<String>::new());

    let reply = call_enable_embed(app, cookie, board_id).await;
    assert_eq!(reply["supported"], json!(false), "{reply}");
    assert!(reply.get("error").is_some(), "{reply}");
    assert_eq!(approvals_count(app).await, 0);
}

/// `SEC-90`: a manager restricted with `"Only these"` tables cannot mint a
/// `Dashboard Viewer` sample token or turn embedding on — neither for a board
/// whose chart reads a denied table directly (GOV-17 404), nor for a board
/// reading a `ClickHouse` view over a denied underlying table (SEC-90 guard).
/// Turning embedding OFF remains permitted for any `manage` holder.
#[tokio::test]
async fn narrow_manager_with_only_these_table_restriction_cannot_publish_embed() {
    let fake = FakeCh::new(
        vec![
            board_row(BOARD_DIRECT_SECRET, false),
            board_row(BOARD_VIEW_SECRET, false),
        ],
        vec![
            chart_row(
                "c_secret",
                BOARD_DIRECT_SECRET,
                "secret_mart",
                "SELECT region, sum(revenue) AS revenue FROM serving.secret_mart GROUP BY region",
            ),
            chart_row(
                "c_view",
                BOARD_VIEW_SECRET,
                "v_sales",
                "SELECT region, sum(revenue) AS revenue FROM serving.v_sales GROUP BY region",
            ),
        ],
        vec![json!({
            "database": "serving",
            "name": "v_sales",
            "engine": "View",
            "create_table_query": "CREATE VIEW serving.v_sales (`region` String, `revenue` UInt64) AS SELECT region, revenue FROM serving.secret_mart",
        })],
    );
    let (app, _ch) = spin_up(fake.clone()).await;

    let (narrow_id, narrow_role, narrow_cookie) = create_user_with_role(
        &app.pool,
        "Narrow Table Manager",
        "dashboard:read, dashboard:write, assistant:use",
        true,
    )
    .await;
    let (admin_id, _admin_role, _admin_cookie) =
        create_user_with_role(&app.pool, "Full Admin Peer", "*:*", true).await;

    // Allow only `serving.v_sales` — NOT `serving.secret_mart`.
    set_role_table_access(
        &app.pool,
        &narrow_role.to_string(),
        "listed",
        &[TableGrant {
            schema: "serving".to_owned(),
            table: "v_sales".to_owned(),
        }],
        None,
    )
    .await
    .unwrap();

    for board in [BOARD_DIRECT_SECRET, BOARD_VIEW_SECRET] {
        replace_item(
            &app.pool,
            "board",
            board,
            &[manage_rule(narrow_id), manage_rule(admin_id)],
            false,
            None,
        )
        .await
        .unwrap();
    }

    // 1. Direct denied table: GOV-17 hides the board (404), no sample token, no write, no approval.
    let (status, body) = get_embed_info(&app, &narrow_cookie, BOARD_DIRECT_SECRET).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(body.get("sampleToken").is_none(), "{body}");

    let (status, body) = put_board_embed(&app, &narrow_cookie, BOARD_DIRECT_SECRET, true).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(fake.board_writes(), Vec::<String>::new());

    let reply = call_enable_embed(&app, &narrow_cookie, BOARD_DIRECT_SECRET).await;
    assert!(reply.get("error").is_some(), "{reply}");
    assert_eq!(approvals_count(&app).await, 0);

    // 2. View over denied table: board is visible, but SEC-90 blocks all 3 embed-publishing surfaces.
    assert_embed_refused(
        &app,
        &fake,
        &narrow_cookie,
        BOARD_VIEW_SECRET,
        &["secret_mart"],
    )
    .await;

    // 3. Disabling embedding (`embed: false`) stays permitted for the narrow manager.
    fake.set_embed_enabled(BOARD_VIEW_SECRET, true);
    let (status, body) = put_board_embed(&app, &narrow_cookie, BOARD_VIEW_SECRET, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fake.board_writes().len(), 1);
}

/// `SEC-90`: a manager whose role has a column mask on a board table cannot
/// mint a `Dashboard Viewer` sample token or turn embedding on via HTTP or
/// the assistant, and disabling embedding remains permitted.
#[tokio::test]
async fn narrow_manager_with_column_mask_cannot_mint_sample_token_or_enable_embed() {
    let fake = FakeCh::new(
        vec![board_row(BOARD_SALES, false)],
        vec![chart_row(
            "c_sales",
            BOARD_SALES,
            "sales_mart",
            "SELECT region, sum(revenue) AS revenue FROM serving.sales_mart GROUP BY region",
        )],
        Vec::new(),
    );
    let (app, _ch) = spin_up(fake.clone()).await;

    let (masked_id, _masked_role, masked_cookie) = create_user_with_role(
        &app.pool,
        "Masked Manager",
        "dashboard:read, dashboard:write, assistant:use",
        true,
    )
    .await;
    let (admin_id, _admin_role, _admin_cookie) =
        create_user_with_role(&app.pool, "Unrestricted Peer", "*:*", true).await;

    replace_item(
        &app.pool,
        "board",
        BOARD_SALES,
        &[manage_rule(masked_id), manage_rule(admin_id)],
        false,
        None,
    )
    .await
    .unwrap();

    seed_policy(
        &app.pool,
        "internal-email-mask-policy",
        "Column mask",
        "Masked Manager",
        json!({
            "roles": ["Masked Manager"],
            "table": "serving.sales_mart",
            "mask": ["customer_email_secret"],
        }),
    )
    .await;

    // 1–3. All 3 embed-publishing surfaces refuse without minting, writing, or leaking internals.
    assert_embed_refused(
        &app,
        &fake,
        &masked_cookie,
        BOARD_SALES,
        &[
            "customer_email_secret",
            "internal-email-mask-policy",
            "sales_mart",
        ],
    )
    .await;

    // 4. Editing the allowed sites of an already-enabled board is another
    // publication path: refused with the same fixed sentence and no write.
    fake.set_embed_enabled(BOARD_SALES, true);
    let (status, body) =
        put_board_origins(&app, &masked_cookie, BOARD_SALES, &["https://app.example"]).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body["error"],
        json!(
            "permission_denied: Signed embeds read as the Dashboard Viewer role, which does not apply your account's column masks or row filters on this dashboard."
        ),
        "{body}"
    );
    assert_no_leak(
        body["error"].as_str().unwrap_or_default(),
        &[
            "customer_email_secret",
            "internal-email-mask-policy",
            "sales_mart",
        ],
    );
    assert!(
        fake.embed_event_writes().is_empty(),
        "refused origin edit must not persist: {:?}",
        fake.embed_event_writes()
    );

    // 5. Disabling embedding (`embed: false`) stays permitted.
    let (status, body) = put_board_embed(&app, &masked_cookie, BOARD_SALES, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fake.board_writes().len(), 1);
}

async fn seed_policy(
    pool: &sqlx::PgPool,
    name: &str,
    kind: &str,
    subject: &str,
    conditions: Value,
) {
    governance::create_policy(
        pool,
        &CreatePolicyInput {
            name: name.to_owned(),
            kind: kind.to_owned(),
            subjects: subject.to_owned(),
            resources: "serving.sales_mart".to_owned(),
            effect: "Permit with obligation".to_owned(),
            conditions: Some(conditions.to_string()),
            activate: true,
            owner: None,
        },
    )
    .await
    .unwrap();
}

fn sales_board_fake() -> FakeCh {
    FakeCh::new(
        vec![board_row(BOARD_SALES, false)],
        vec![chart_row(
            "c_sales",
            BOARD_SALES,
            "sales_mart",
            "SELECT region, sum(revenue) AS revenue FROM serving.sales_mart GROUP BY region",
        )],
        Vec::new(),
    )
}

/// `SEC-90`: a manager whose role has a row filter on a board table cannot
/// mint a `Dashboard Viewer` sample token, cannot turn embedding on via HTTP
/// or the assistant, and cannot approve another manager's `enable_embed`
/// request to bypass the coverage guard.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one sequential SEC-111 coverage scenario over the same fixture; splitting it would duplicate the setup"
)]
async fn narrow_manager_with_row_filter_cannot_publish_or_approve_embed() {
    let fake = sales_board_fake();
    let (app, _ch) = spin_up(fake.clone()).await;

    let (filtered_id, _filtered_role, filtered_cookie) = create_user_with_role(
        &app.pool,
        "Regional Manager",
        "dashboard:read, dashboard:write, assistant:use, agent:approve",
        true,
    )
    .await;
    let (unrestricted_id, _unrestricted_role, unrestricted_cookie) = create_user_with_role(
        &app.pool,
        "Global Manager",
        "dashboard:read, dashboard:write, assistant:use",
        true,
    )
    .await;

    replace_item(
        &app.pool,
        "board",
        BOARD_SALES,
        &[manage_rule(filtered_id), manage_rule(unrestricted_id)],
        false,
        None,
    )
    .await
    .unwrap();

    seed_policy(
        &app.pool,
        "regional-row-filter-policy",
        "Row filter",
        "Regional Manager",
        json!({
            "roles": ["Regional Manager"],
            "table": "serving.sales_mart",
            "rowFilter": "region = 'Bali'",
        }),
    )
    .await;

    // 1–3. All 3 embed-publishing surfaces refuse without minting, writing, or leaking internals.
    assert_embed_refused(
        &app,
        &fake,
        &filtered_cookie,
        BOARD_SALES,
        &["Bali", "regional-row-filter-policy", "sales_mart"],
    )
    .await;

    // 4. When Regional Manager is the ONLY other active manager on the board
    //    (deactivating the seeded Platform Admin, just like `ai_embed_tools.rs`),
    //    `another_approver_exists` excludes them so Global Manager's assistant
    //    request does not create an un-approvable pending item.
    sqlx::query("UPDATE app_user SET status = 'inactive' WHERE id NOT IN ($1, $2)")
        .bind(filtered_id)
        .bind(unrestricted_id)
        .execute(&app.pool)
        .await
        .unwrap();

    let reply = call_enable_embed(&app, &unrestricted_cookie, BOARD_SALES).await;
    assert!(
        reply["error"]
            .as_str()
            .unwrap_or_default()
            .contains("Only another manager"),
        "narrow peer must not count as a valid approver: {reply}"
    );
    assert_eq!(approvals_count(&app).await, 0);

    // 5. Even if a third unrestricted manager exists so an approval IS created,
    //    having the Regional Manager approve it must fail at replay and NOT
    //    enable embedding.
    let (peer_id, _peer_role, _peer_cookie) = create_user_with_role(
        &app.pool,
        "Second Global Manager",
        "dashboard:read, dashboard:write, assistant:use, agent:approve",
        true,
    )
    .await;
    replace_item(
        &app.pool,
        "board",
        BOARD_SALES,
        &[
            manage_rule(filtered_id),
            manage_rule(unrestricted_id),
            manage_rule(peer_id),
        ],
        false,
        None,
    )
    .await
    .unwrap();

    let queued = call_enable_embed(&app, &unrestricted_cookie, BOARD_SALES).await;
    let approval_id = queued["approval_id"]
        .as_str()
        .expect("approval created when another unrestricted manager exists");
    let (_status, decided) = approve(&app, &filtered_cookie, approval_id).await;
    assert_eq!(
        fake.board_writes(),
        Vec::<String>::new(),
        "narrow approver replay must not enable embed: {decided}"
    );

    // 6. Editing the allowed sites of an already-enabled board is refused for
    // the row-filtered manager too, with the fixed non-leaking sentence.
    fake.set_embed_enabled(BOARD_SALES, true);
    let (status, body) = put_board_origins(
        &app,
        &filtered_cookie,
        BOARD_SALES,
        &["https://app.example"],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body["error"],
        json!(
            "permission_denied: Signed embeds read as the Dashboard Viewer role, which does not apply your account's column masks or row filters on this dashboard."
        ),
        "{body}"
    );
    assert_no_leak(
        body["error"].as_str().unwrap_or_default(),
        &["Bali", "regional-row-filter-policy", "sales_mart"],
    );
    assert!(
        fake.embed_event_writes().is_empty(),
        "refused origin edit must not persist: {:?}",
        fake.embed_event_writes()
    );

    // 7. Disabling embedding (`embed: false`) still works for Regional Manager.
    let (status, body) = put_board_embed(&app, &filtered_cookie, BOARD_SALES, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fake.board_writes().len(), 1);
}

/// `SEC-90`: a manager outside the board's tenant reach (no membership in the
/// catalog tenant) cannot mint a `Dashboard Viewer` sample token or turn
/// embedding on, and disabling embedding remains permitted.
#[tokio::test]
async fn narrow_manager_outside_catalog_tenant_cannot_publish_embed() {
    let fake = FakeCh::new(
        vec![board_row(BOARD_SALES, false)],
        vec![chart_row(
            "c_sales",
            BOARD_SALES,
            "sales_mart",
            "SELECT region, sum(revenue) AS revenue FROM serving.sales_mart GROUP BY region",
        )],
        Vec::new(),
    );
    let (app, _ch) = spin_up(fake.clone()).await;

    // Create a second tenant and place the manager ONLY in that tenant (NOT
    // `CATALOG_TENANT`, which owns `serving.sales_mart`).
    let other_tenant = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO tenant (id, name, slug, plan, residency) VALUES ($1, 'Other Tenant', $2, 'standard', 'id')",
    )
    .bind(other_tenant)
    .bind(format!("other-{other_tenant}"))
    .execute(&app.pool)
    .await
    .unwrap();

    let (other_id, _other_role, other_cookie) = create_user_with_role(
        &app.pool,
        "Other Tenant Manager",
        "dashboard:read, dashboard:write, assistant:use",
        false,
    )
    .await;
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
        .bind(other_id)
        .bind(other_tenant)
        .execute(&app.pool)
        .await
        .unwrap();

    let (admin_id, _admin_role, _admin_cookie) =
        create_user_with_role(&app.pool, "Catalog Admin", "*:*", true).await;

    replace_item(
        &app.pool,
        "board",
        BOARD_SALES,
        &[manage_rule(other_id), manage_rule(admin_id)],
        false,
        None,
    )
    .await
    .unwrap();

    // 1–3. All 3 embed-publishing surfaces refuse cleanly without minting or writing.
    assert_embed_refused(&app, &fake, &other_cookie, BOARD_SALES, &["sales_mart"]).await;

    // 4. Editing the allowed sites of an already-enabled board is also
    // refused for a manager outside the board's tenant reach.
    fake.set_embed_enabled(BOARD_SALES, true);
    let (status, body) =
        put_board_origins(&app, &other_cookie, BOARD_SALES, &["https://app.example"]).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body["error"],
        json!(
            "permission_denied: Signed embeds read data outside your organisation's reach on this dashboard."
        ),
        "{body}"
    );
    assert_no_leak(body["error"].as_str().unwrap_or_default(), &["sales_mart"]);
    assert!(
        fake.embed_event_writes().is_empty(),
        "refused origin edit must not persist: {:?}",
        fake.embed_event_writes()
    );

    // 5. Disabling embedding (`embed: false`) stays permitted.
    let (status, body) = put_board_embed(&app, &other_cookie, BOARD_SALES, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fake.board_writes().len(), 1);
}

/// `SEC-90`: unrestricted managers and `*:*` admins remain completely
/// unaffected — even when active column masks / row filters exist for OTHER
/// roles on the same board table.
#[tokio::test]
async fn unrestricted_manager_and_admin_can_mint_sample_token_and_enable_embed() {
    let fake = FakeCh::new(
        vec![board_row(BOARD_SALES, false)],
        vec![chart_row(
            "c_sales",
            BOARD_SALES,
            "sales_mart",
            "SELECT region, sum(revenue) AS revenue FROM serving.sales_mart GROUP BY region",
        )],
        Vec::new(),
    );
    let (app, _ch) = spin_up(fake.clone()).await;

    let (manager_id, _manager_role, manager_cookie) = create_user_with_role(
        &app.pool,
        "Unrestricted Manager",
        "dashboard:read, dashboard:write, assistant:use",
        true,
    )
    .await;
    let (admin_id, _admin_role, admin_cookie) =
        create_user_with_role(&app.pool, "Full Admin", "*:*", true).await;

    replace_item(
        &app.pool,
        "board",
        BOARD_SALES,
        &[manage_rule(manager_id), manage_rule(admin_id)],
        false,
        None,
    )
    .await
    .unwrap();

    // Seed an active mask + row filter targeting an UNRELATED role to confirm
    // obligations on other roles do not block unrestricted publishers.
    governance::create_policy(
        &app.pool,
        &CreatePolicyInput {
            name: "other-role-policy".to_owned(),
            kind: "Row filter".to_owned(),
            subjects: "Other Narrow Role".to_owned(),
            resources: "serving.sales_mart".to_owned(),
            effect: "Permit with obligation".to_owned(),
            conditions: Some(
                json!({
                    "roles": ["Other Narrow Role"],
                    "table": "serving.sales_mart",
                    "mask": ["email"],
                    "rowFilter": "region = 'Java'",
                })
                .to_string(),
            ),
            activate: true,
            owner: None,
        },
    )
    .await
    .unwrap();

    // Both unrestricted manager and admin get a valid sample token from embed-info.
    for (label, cookie) in [("manager", &manager_cookie), ("admin", &admin_cookie)] {
        let (status, body) = get_embed_info(&app, cookie, BOARD_SALES).await;
        assert_eq!(status, StatusCode::OK, "{label}: {body}");
        assert_eq!(body["supported"], json!(true), "{label}: {body}");
        let token = body["sampleToken"]
            .as_str()
            .expect("unrestricted publisher receives sampleToken");
        let claims = verify_embed(token, SECRET, 86_400, lakehouse_embed::unix_now())
            .expect("minted sampleToken verifies");
        assert_eq!(
            claims.resource.as_ref().and_then(EmbedResource::target),
            Some(EmbedTarget::Dashboard(BOARD_SALES))
        );
    }

    // Enabling embedding via PUT /api/dashboard/boards succeeds for unrestricted manager.
    let (status, body) = put_board_embed(&app, &manager_cookie, BOARD_SALES, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fake.board_writes().len(), 1);

    // A covering manager can still edit the allowed sites of the enabled board.
    let (status, body) =
        put_board_origins(&app, &manager_cookie, BOARD_SALES, &["https://app.example"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["embedOrigins"],
        json!(["https://app.example"]),
        "{body}"
    );
    assert_eq!(fake.embed_event_writes().len(), 1);

    // Assistant enable_embed queues an approval and succeeds when admin approves.
    fake.set_embed_enabled(BOARD_SALES, false);
    let queued = call_enable_embed(&app, &manager_cookie, BOARD_SALES).await;
    let approval_id = queued["approval_id"]
        .as_str()
        .expect("unrestricted manager creates enable_embed approval");
    let (status, decided) = approve(&app, &admin_cookie, approval_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(decided["result"]["enabled"], json!(true), "{decided}");
    assert_eq!(fake.board_writes().len(), 2);
}

fn edit_rule(user_id: Uuid) -> NewRule {
    NewRule {
        user_id: Some(user_id),
        role_id: None,
        level: "edit".to_owned(),
    }
}

async fn send_json(
    app: &TestApp,
    method: &str,
    uri: &str,
    cookie: &str,
    payload: &Value,
) -> (StatusCode, Value) {
    let resp = app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .header("cookie", cookie)
                .body(Body::from(payload.to_string()))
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

async fn post_spec(app: &TestApp, cookie: &str, payload: &Value) -> (StatusCode, Value) {
    send_json(app, "POST", "/api/dashboard/specs", cookie, payload).await
}

async fn put_spec(app: &TestApp, cookie: &str, payload: &Value) -> (StatusCode, Value) {
    send_json(app, "PUT", "/api/dashboard/specs", cookie, payload).await
}

async fn put_source(app: &TestApp, cookie: &str, payload: &Value) -> (StatusCode, Value) {
    send_json(app, "PUT", "/api/dashboard/sources", cookie, payload).await
}

async fn post_revert(
    app: &TestApp,
    cookie: &str,
    board: &str,
    version: u32,
) -> (StatusCode, Value) {
    send_json(
        app,
        "POST",
        "/api/dashboard/versions/revert",
        cookie,
        &json!({ "board": board, "version": version }),
    )
    .await
}

async fn call_ai_tool(app: &TestApp, cookie: &str, tool: &str, args: Value) -> (StatusCode, Value) {
    send_json(
        app,
        "POST",
        "/api/ai/tool",
        cookie,
        &json!({ "tool": tool, "args": args, "mode": "build" }),
    )
    .await
}

fn assert_no_leak(text: &str, forbidden_substrings: &[&str]) {
    assert!(!text.is_empty(), "refusal message must be non-empty");
    for secret in forbidden_substrings {
        assert!(!text.contains(secret), "message leaked {secret}: {text}");
    }
}

async fn seed_mask_policy(pool: &PgPool, policy_name: &str, role_name: &str, table: &str) {
    governance::create_policy(
        pool,
        &CreatePolicyInput {
            name: policy_name.to_owned(),
            kind: "Masking".to_owned(),
            subjects: role_name.to_owned(),
            resources: table.to_owned(),
            effect: "Permit with obligation".to_owned(),
            conditions: Some(
                json!({ "roles": [role_name], "table": table, "mask": ["email"] }).to_string(),
            ),
            activate: true,
            owner: None,
        },
    )
    .await
    .unwrap();
}

async fn assert_ai_create_chart_refused(
    app: &TestApp,
    fake: &FakeCh,
    cookie: &str,
    board: &str,
    forbidden: &[&str],
) {
    for confirmed in [false, true] {
        let (_status, reply) = call_ai_tool(
            app,
            cookie,
            "create_chart",
            json!({
                "board": board,
                "title": "AI Secret Chart",
                "mart": "secret_mart",
                "kind": "bar",
                "dimension": "region",
                "measures": ["revenue"],
                "confirmed": confirmed,
            }),
        )
        .await;
        let result = reply.get("result").unwrap_or(&reply);
        let msg = result["error"]
            .as_str()
            .or_else(|| reply["error"].as_str())
            .unwrap_or_default();
        assert_no_leak(msg, forbidden);
        assert!(
            fake.chart_writes().is_empty(),
            "refused assistant create_chart (confirmed={confirmed}) must not write chart: {reply}"
        );
    }
}

fn secret_snapshot_state_json(board_name: &str) -> String {
    json!({
        "v": 1,
        "name": board_name,
        "charts": [{
            "id": "c_rev",
            "title": "Old Secret",
            "createdBy": "ui",
            "spec": {
                "spec": {
                    "id": "c_rev",
                    "title": "Old Secret",
                    "kind": "bar",
                    "mart": "secret_mart",
                    "sql": "SELECT region, sum(revenue) AS revenue FROM serving.secret_mart GROUP BY region",
                    "x": "region",
                    "y": "revenue",
                },
                "def": {
                    "title": "Old Secret",
                    "mart": "secret_mart",
                    "kind": "bar",
                    "dimension": "region",
                    "measures": ["revenue"],
                },
                "hasYear": false,
            },
        }],
    })
    .to_string()
}

/// `SEC-90` Opus R1 review fix (BLOCKER 1 — Test A):
/// A restricted user cannot escalate by enabling embedding on an empty board,
/// minting a sample token, and then adding or moving a chart reading a
/// restricted/masked table onto that embed-enabled board via:
/// - `POST /api/dashboard/specs` (as `manage` OR `edit`-only caller),
/// - `PUT /api/dashboard/specs` (moving an existing chart onto the board), or
/// - assistant `create_chart` (draft and confirmed).
#[tokio::test]
async fn restricted_user_cannot_escalate_by_enabling_embed_on_empty_board_then_adding_or_moving_chart()
 {
    const BOARD_EMPTY: &str = "b_empty";
    const BOARD_DRAFT: &str = "b_draft";

    let fake = FakeCh::new(
        vec![board_row(BOARD_EMPTY, false), board_row(BOARD_DRAFT, false)],
        vec![chart_row(
            "c_draft_secret",
            BOARD_DRAFT,
            "secret_mart",
            "SELECT region, sum(revenue) AS revenue FROM serving.secret_mart GROUP BY region",
        )],
        Vec::new(),
    );
    let (app, _ch) = spin_up(fake.clone()).await;

    let (restricted_mgr_id, _, restricted_mgr_cookie) = create_user_with_role(
        &app.pool,
        "Masked Embed Manager",
        "dashboard:read, dashboard:write, assistant:use",
        true,
    )
    .await;
    let (restricted_editor_id, _, restricted_editor_cookie) = create_user_with_role(
        &app.pool,
        "Masked Embed Editor",
        "dashboard:read, dashboard:write, assistant:use",
        true,
    )
    .await;
    let (admin_id, _, admin_cookie) =
        create_user_with_role(&app.pool, "Full Admin", "*:*", true).await;

    seed_mask_policy(
        &app.pool,
        "sec90-r1-mgr-mask",
        "Masked Embed Manager",
        "serving.secret_mart",
    )
    .await;
    seed_mask_policy(
        &app.pool,
        "sec90-r1-ed-mask",
        "Masked Embed Editor",
        "serving.secret_mart",
    )
    .await;

    let rules = [
        manage_rule(restricted_mgr_id),
        edit_rule(restricted_editor_id),
        manage_rule(admin_id),
    ];
    for board in [BOARD_EMPTY, BOARD_DRAFT] {
        replace_item(&app.pool, "board", board, &rules, false, None)
            .await
            .unwrap();
    }

    // Step 1–2: Restricted manager enables embed on the empty board and mints a
    // sample token (safe because the board reads no tables yet).
    let (status, body) = put_board_embed(&app, &restricted_mgr_cookie, BOARD_EMPTY, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, info) = get_embed_info(&app, &restricted_mgr_cookie, BOARD_EMPTY).await;
    assert_eq!(status, StatusCode::OK, "{info}");
    assert_eq!(info["supported"], json!(true), "{info}");
    assert!(info["sampleToken"].as_str().is_some(), "{info}");

    let forbidden = [
        "secret_mart",
        "email",
        "sec90-r1-mgr-mask",
        "sec90-r1-ed-mask",
    ];
    let add_payload = json!({
        "board": BOARD_EMPTY,
        "title": "Secret Revenue",
        "mart": "secret_mart",
        "kind": "bar",
        "dimension": "region",
        "measures": ["revenue"],
    });

    // Step 3: POST /api/dashboard/specs adding a masked-table chart to b_empty -> 403.
    let (status, body) = post_spec(&app, &restricted_mgr_cookie, &add_payload).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_no_leak(body["error"].as_str().unwrap_or_default(), &forbidden);
    assert_eq!(fake.chart_writes(), Vec::<String>::new());

    // Step 4: PUT /api/dashboard/specs moving c_draft_secret onto b_empty -> 403.
    let mut move_payload = add_payload.clone();
    move_payload["id"] = json!("c_draft_secret");
    let (status, body) = put_spec(&app, &restricted_mgr_cookie, &move_payload).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_no_leak(body["error"].as_str().unwrap_or_default(), &forbidden);
    assert_eq!(fake.chart_writes(), Vec::<String>::new());

    // Step 5: Assistant create_chart onto b_empty (draft and confirmed) -> refused.
    assert_ai_create_chart_refused(&app, &fake, &restricted_mgr_cookie, BOARD_EMPTY, &forbidden)
        .await;

    // Step 6: An `edit`-only (non-`manage`) restricted user cannot add a
    // restricted chart onto someone else's embed-enabled board either.
    let (status, body) = post_spec(&app, &restricted_editor_cookie, &add_payload).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_no_leak(body["error"].as_str().unwrap_or_default(), &forbidden);
    assert_eq!(fake.chart_writes(), Vec::<String>::new());

    // Control: unrestricted admin CAN add the chart to b_empty.
    let (status, body) = post_spec(&app, &admin_cookie, &add_payload).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fake.chart_writes().len(), 1);
}

/// `SEC-90` Opus R1 review fix (BLOCKER 1 — Test B):
/// An embed-enabled board has a chart backed by a safe SQL source. A restricted
/// user (via column mask OR `"Only these"` table restriction) cannot rewrite
/// that source via `PUT /api/dashboard/sources` to read a restricted/masked
/// table.
#[tokio::test]
async fn restricted_user_cannot_rewrite_sql_source_used_by_embed_enabled_board() {
    const BOARD_SRC: &str = "b_src";
    const SRC_SAFE: &str = "src_safe";

    let fake = FakeCh::new(
        vec![board_row(BOARD_SRC, true)],
        vec![source_backed_chart_row(
            "c_src_chart",
            BOARD_SRC,
            SRC_SAFE,
            "SELECT region, sum(revenue) AS revenue FROM (SELECT region, revenue FROM serving.safe_mart) GROUP BY region",
        )],
        Vec::new(),
    )
    .with_sources(vec![source_row(
        SRC_SAFE,
        "Safe Sales Source",
        "SELECT region, revenue FROM serving.safe_mart",
    )]);
    let (app, _ch) = spin_up(fake.clone()).await;

    let (masked_id, _, masked_cookie) = create_user_with_role(
        &app.pool,
        "Masked SQL Author",
        "dashboard:read, dashboard:write, dashboard:sql",
        true,
    )
    .await;
    let (narrow_id, narrow_role, narrow_cookie) = create_user_with_role(
        &app.pool,
        "Narrow SQL Author",
        "dashboard:read, dashboard:write, dashboard:sql",
        true,
    )
    .await;
    let (admin_id, _, admin_cookie) =
        create_user_with_role(&app.pool, "Full Admin", "*:*", true).await;

    seed_mask_policy(
        &app.pool,
        "sec90-r1-src-mask",
        "Masked SQL Author",
        "serving.secret_mart",
    )
    .await;
    set_role_table_access(
        &app.pool,
        &narrow_role.to_string(),
        "listed",
        &[TableGrant {
            schema: "serving".to_owned(),
            table: "safe_mart".to_owned(),
        }],
        None,
    )
    .await
    .unwrap();
    replace_item(
        &app.pool,
        "board",
        BOARD_SRC,
        &[
            manage_rule(masked_id),
            manage_rule(narrow_id),
            manage_rule(admin_id),
        ],
        false,
        None,
    )
    .await
    .unwrap();

    let rewrite_payload = json!({
        "id": SRC_SAFE,
        "title": "Safe Sales Source",
        "sql": "SELECT region, revenue FROM serving.secret_mart",
    });
    let forbidden = ["secret_mart", "email", "sec90-r1-src-mask"];

    for (label, cookie) in [("masked", &masked_cookie), ("narrow", &narrow_cookie)] {
        let (status, body) = put_source(&app, cookie, &rewrite_payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{label}: {body}");
        assert_no_leak(body["error"].as_str().unwrap_or_default(), &forbidden);
        assert!(fake.source_writes().is_empty(), "{label} must not persist");
    }

    // Control: unrestricted admin CAN rewrite the source.
    let (status, body) = put_source(&app, &admin_cookie, &rewrite_payload).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fake.source_writes().len(), 1);
}

/// `SEC-90` Opus R1 review fix (BLOCKER 1 — Test C):
/// An embed-enabled board cannot be reverted via
/// `POST /api/dashboard/versions/revert` by a restricted user to a historical
/// snapshot whose chart reads a restricted/masked table.
#[tokio::test]
async fn restricted_user_cannot_revert_embed_enabled_board_to_restricted_snapshot() {
    const BOARD_REV: &str = "b_rev";

    let fake = FakeCh::new(
        vec![board_row(BOARD_REV, true)],
        vec![chart_row(
            "c_rev",
            BOARD_REV,
            "safe_mart",
            "SELECT region, sum(revenue) AS revenue FROM serving.safe_mart GROUP BY region",
        )],
        Vec::new(),
    )
    .with_versions(vec![
        json!({ "state_json": secret_snapshot_state_json("Board b_rev") }),
    ]);
    let (app, _ch) = spin_up(fake.clone()).await;

    let (masked_id, _, masked_cookie) = create_user_with_role(
        &app.pool,
        "Masked Reverter",
        "dashboard:read, dashboard:write",
        true,
    )
    .await;
    let (admin_id, _, admin_cookie) =
        create_user_with_role(&app.pool, "Full Admin", "*:*", true).await;

    seed_mask_policy(
        &app.pool,
        "sec90-r1-revert-mask",
        "Masked Reverter",
        "serving.secret_mart",
    )
    .await;
    replace_item(
        &app.pool,
        "board",
        BOARD_REV,
        &[manage_rule(masked_id), manage_rule(admin_id)],
        false,
        None,
    )
    .await
    .unwrap();

    let forbidden = ["secret_mart", "email", "sec90-r1-revert-mask"];

    // Restricted user cannot revert the embed-enabled board to v1 -> 403, no writes.
    let (status, body) = post_revert(&app, &masked_cookie, BOARD_REV, 1).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_no_leak(body["error"].as_str().unwrap_or_default(), &forbidden);
    assert_eq!(fake.chart_writes(), Vec::<String>::new());
    assert_eq!(fake.board_writes(), Vec::<String>::new());

    // Control: unrestricted admin CAN revert b_rev to v1.
    let (status, body) = post_revert(&app, &admin_cookie, BOARD_REV, 1).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_ne!(fake.chart_writes(), Vec::<String>::new());
}
