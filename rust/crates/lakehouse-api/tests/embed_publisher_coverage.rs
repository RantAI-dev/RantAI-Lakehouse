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
    events: Arc<Mutex<Vec<Value>>>,
    writes: Arc<Mutex<Vec<String>>>,
}

impl FakeCh {
    fn new(boards: Vec<Value>, charts: Vec<Value>, views: Vec<Value>) -> Self {
        Self {
            boards: Arc::new(Mutex::new(boards)),
            charts: Arc::new(Mutex::new(charts)),
            views: Arc::new(Mutex::new(views)),
            events: Arc::new(Mutex::new(Vec::new())),
            writes: Arc::new(Mutex::new(Vec::new())),
        }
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
        "created_by": "ui",
        "created_at": "2026-10-10 00:00:00",
        "spec_json": json!({ "spec": spec, "def": def, "hasYear": false }).to_string(),
    })
}

impl Respond for FakeCh {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let sql = String::from_utf8_lossy(&request.body).into_owned();
        let rows = |data: Vec<Value>| {
            let n = data.len();
            ResponseTemplate::new(200).set_body_json(json!({ "meta": [], "data": data, "rows": n }))
        };

        if sql.starts_with("INSERT ") {
            self.writes.lock().unwrap().push(sql.clone());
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
            return ResponseTemplate::new(200).set_body_string("Ok.\n");
        }

        if sql.contains("FROM system.tables") {
            let matching: Vec<Value> = self
                .views
                .lock()
                .unwrap()
                .iter()
                .filter(|v| {
                    let name = v["name"].as_str().unwrap_or_default();
                    sql.contains(name)
                })
                .cloned()
                .collect();
            return rows(matching);
        }

        if sql.contains("FROM console.bi_chart") {
            return rows(self.charts.lock().unwrap().clone());
        }

        if sql.contains("FROM console.bi_board_embed_event") {
            return rows(self.events.lock().unwrap().clone());
        }

        if sql.contains("SELECT is_deleted, owner_id FROM console.bi_board") {
            let wanted = extract_id(&sql);
            let found: Vec<Value> = self
                .boards
                .lock()
                .unwrap()
                .iter()
                .filter(|b| wanted.as_ref().is_none_or(|w| b["id"] == w.as_str()))
                .map(|b| json!({ "is_deleted": b["is_deleted"], "owner_id": b["owner_id"] }))
                .collect();
            return rows(found);
        }

        if sql.contains("SELECT id, folder_id, owner_id FROM console.bi_board") {
            return rows(
                self.boards
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|b| {
                        json!({
                            "id": b["id"],
                            "folder_id": b["folder_id"],
                            "owner_id": b["owner_id"],
                        })
                    })
                    .collect(),
            );
        }

        if sql.contains("FROM console.bi_board") {
            let wanted = extract_id(&sql);
            let found: Vec<Value> = self
                .boards
                .lock()
                .unwrap()
                .iter()
                .filter(|b| wanted.as_ref().is_none_or(|w| b["id"] == w.as_str()))
                .cloned()
                .collect();
            return rows(found);
        }

        rows(Vec::new())
    }
}

fn extract_id(sql: &str) -> Option<String> {
    sql.find("id='").map(|at| {
        let rest = &sql[at + "id='".len()..];
        rest[..rest.find('\'').unwrap_or(rest.len())].to_owned()
    })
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

    // 4. Disabling embedding (`embed: false`) stays permitted.
    fake.set_embed_enabled(BOARD_SALES, true);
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

    // 6. Disabling embedding (`embed: false`) still works for Regional Manager.
    fake.set_embed_enabled(BOARD_SALES, true);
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

    // 4. Disabling embedding (`embed: false`) stays permitted.
    fake.set_embed_enabled(BOARD_SALES, true);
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
