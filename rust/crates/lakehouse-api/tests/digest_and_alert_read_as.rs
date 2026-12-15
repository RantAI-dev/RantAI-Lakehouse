//! `SEC-89` (`LH-GOV-6-02` sibling): scheduled digests and mart/metric alert
//! rules read as `live owner ∩ Dashboard Viewer`, and ownerless SQL rules or
//! digests stop with a recorded reason instead of falling back to
//! `Dashboard Viewer`.
//!
//! End-to-end regression suite covering:
//! 1. Narrow owner's digest is masked & row-filtered (including `{{principal_id}}`).
//! 2. Admin owner's digest and mart alert still honor `Dashboard Viewer` masks/filters.
//! 3. Legacy ownerless digest (`owner_id: None`) stops with `NO_OWNER`, records
//!    `stopped` in `alert_rule_state`, and sends nothing (board name never emitted).
//! 4. Legacy ownerless mart and metric alert rules stop with `NO_OWNER`, record
//!    `stopped`, and never evaluate as `Dashboard Viewer`.
//! 5. Owner disabled, deleted, missing `alert:write`, or missing `dashboard:read`
//!    stops the digest with a recorded reason and sends nothing.
//! 6. Board ACL restriction, personal space, `GOV-17` hidden table under owner
//!    OR `Dashboard Viewer`, or tenant reach mismatch stops the digest with a
//!    recorded reason and never emits the board name.
//! 7. Saving a digest via HTTP `POST`/`PUT /api/alerts` and assistant
//!    `create_alert_rule`/`update_alert_rule` records `owner_id`; service
//!    identities fail closed with `400` and cannot save a digest.
//! 8. `POST /api/alerts/test` on a digest enforces the exact same `ReadAs`,
//!    owner, and board-visibility checks.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::{
    CATALOG_TENANT, TestApp, create_principal_with_permissions, session_cookie_for_user,
    spin_up_with_env,
};
use lakehouse_alerts::{
    DIGEST_BOARD_RESTRICTED, DIGEST_BOARD_UNAVAILABLE, NO_OWNER, OWNER_GONE, OWNER_NO_PERMISSION,
};
use lakehouse_store::dashboard_access::{NewRule, replace_item};
use lakehouse_store::governance::{self, CreatePolicyInput};
use lakehouse_store::overview::{FiredRule, insert_from_fired_rule, silence_alert};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

const BOARD: &str = "b_sec89_board";
const BOARD_NAME: &str = "Confidential Revenue Board SEC89";
const PERSONAL_BOARD: &str = "b_sec89_personal";
const MART: &str = "mart_customers";
const METRIC: &str = "m_sec89_revenue";
const RUN_TOKEN: &str = "sec89-run-token-not-real";
const OTHER_TENANT: &str = "11111111-1111-4111-8111-000000000002";
const DIGEST_EMAIL: &str = "digest@meridian.example";

const RULE_DIGEST: &str = "al_sec89_digest";
const RULE_MART: &str = "al_sec89_mart";
const RULE_METRIC: &str = "al_sec89_metric";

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

fn board_row(id: &str, name: &str, owner_id: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "description": "",
        "created_by": "test",
        "layout_json": "",
        "filters_json": "",
        "public_token": "",
        "embed_enabled": "0",
        "folder_id": "",
        "owner_id": owner_id,
        "created_at": "2026-10-01 00:00:00",
        "tabs_json": "",
        "embed_revoked_before": "0",
        "embed_revoked_jti_json": "[]",
        "embed_origins_json": "[]"
    })
}

fn kpi_chart_row(id: &str, board: &str, title: &str, mart: &str) -> Value {
    let spec = json!({
        "id": id,
        "title": title,
        "kind": "kpi",
        "mart": mart,
        "sql": format!("SELECT sum(visitors) AS v FROM serving.{mart}"),
        "x": "",
        "y": "v",
    });
    let def = json!({
        "title": title,
        "kind": "kpi",
        "mart": mart,
        "measures": ["visitors"],
        "aggregate": "sum",
    });
    json!({
        "id": id,
        "board": board,
        "created_by": "ui",
        "created_at": "2026-10-01 00:00:00",
        "spec_json": json!({ "spec": spec, "def": def, "hasYear": false }).to_string(),
    })
}

fn digest_rule_row(id: &str, board: &str, owner_id: &str, target: &str) -> Value {
    json!({
        "id": id,
        "name": "Executive Digest",
        "type": "digest",
        "mart": "",
        "measure": "",
        "agg": "sum",
        "op": ">",
        "threshold": "0",
        "board": board,
        "channel": "email",
        "target": target,
        "enabled": "1",
        "created_at": "2026-10-01 00:00:00",
        "severity": "",
        "pipeline": "",
        "metric": "",
        "connector": "",
        "asset": "",
        "chart": "",
        "series": "",
        "filters_json": "[]",
        "condition": "",
        "owner_id": owner_id,
        "schedule": r#"{"kind":"daily","hour":8,"minute":0}"#,
        "time_zone": "UTC",
    })
}

fn mart_rule_row(id: &str, owner_id: &str, target: &str) -> Value {
    json!({
        "id": id,
        "name": "Visitors Alert",
        "type": "alert",
        "mart": MART,
        "measure": "visitors",
        "agg": "sum",
        "op": ">",
        "threshold": "5",
        "board": "",
        "channel": "email",
        "target": target,
        "enabled": "1",
        "created_at": "2026-10-01 00:00:00",
        "severity": "",
        "pipeline": "",
        "metric": "",
        "connector": "",
        "asset": "",
        "chart": "",
        "series": "",
        "filters_json": "[]",
        "condition": "",
        "owner_id": owner_id,
        "schedule": "",
        "time_zone": "",
    })
}

fn metric_rule_row(id: &str, owner_id: &str, target: &str) -> Value {
    json!({
        "id": id,
        "name": "Metric Alert",
        "type": "alert",
        "mart": "",
        "measure": "",
        "agg": "sum",
        "op": ">",
        "threshold": "5",
        "board": "",
        "channel": "email",
        "target": target,
        "enabled": "1",
        "created_at": "2026-10-01 00:00:00",
        "severity": "",
        "pipeline": "",
        "metric": METRIC,
        "connector": "",
        "asset": "",
        "chart": "",
        "series": "",
        "filters_json": "[]",
        "condition": "",
        "owner_id": owner_id,
        "schedule": "",
        "time_zone": "",
    })
}

fn metric_row() -> Value {
    json!({
        "id": "m_sec89_revenue",
        "name": METRIC,
        "label": "Revenue Metric",
        "description": "",
        "source_kind": "mart",
        "source_id": MART,
        "formula": "sum(visitors)",
        "filters_json": "[]",
        "time_column": "",
        "grain": "",
        "format": "number",
        "created_by": "test",
        "updated_at": "2026-10-01 00:00:00",
    })
}

/// Extract a named column's literal value from `INSERT INTO console.alert_rule (...) VALUES (...)`.
fn inserted_column(sql: &str, col: &str) -> Option<String> {
    let (head, values) = sql.split_once(") VALUES (")?;
    let columns = head.split_once('(')?.1;
    let at = columns.split(',').position(|c| c.trim() == col)?;
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = values.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' if quoted && chars.peek() == Some(&'\'') => {
                chars.next();
                current.push('\'');
            }
            '\'' => quoted = !quoted,
            ',' if !quoted => fields.push(std::mem::take(&mut current)),
            ')' if !quoted => break,
            _ => current.push(c),
        }
    }
    fields.push(current);
    fields.get(at).cloned()
}

/// Apply the viewer SQL clause used by `console.bi_board` / `console.bi_chart`.
fn clause_hides_board(sql: &str, board_id: &str) -> bool {
    if sql.contains("AND 1 = 0") {
        return true;
    }
    let quoted = format!("'{board_id}'");
    let mut rest = sql;
    let mut consumed = 0;
    while let Some(at) = rest.find(" IN (") {
        let before = &sql[..consumed + at];
        let after = &rest[at + 5..];
        let Some(end) = after.find(')') else { break };
        let list = &after[..end];
        // SEC-96 / `PR #838 review 2 BLOCKER`: a `tenant_id IN (...)` list is
        // the tenant clause, not a board or permission list. Its ids are never
        // a board id, so reading it here hid every fixture board from its own
        // owner. The engine judges it by the row's own tenant; the fixture
        // boards record none (they are pre-column rows), which the product
        // reads as every tenant's.
        if before.ends_with("tenant_id") {
            consumed += at + 5 + end;
            rest = &sql[consumed..];
            continue;
        }
        if !list.starts_with("SELECT") {
            let negated = before.ends_with(" NOT");
            if list.contains(&quoted) == negated {
                return true;
            }
        }
        consumed += at + 5 + end;
        rest = &sql[consumed..];
    }
    false
}

#[derive(Clone)]
struct FakeCh {
    boards: Arc<Mutex<Vec<Value>>>,
    charts: Arc<Mutex<Vec<Value>>>,
    rules: Arc<Mutex<Vec<Value>>>,
    log: Arc<Mutex<Vec<String>>>,
}

impl FakeCh {
    fn new(boards: Vec<Value>, charts: Vec<Value>, rules: Vec<Value>) -> Self {
        Self {
            boards: Arc::new(Mutex::new(boards)),
            charts: Arc::new(Mutex::new(charts)),
            rules: Arc::new(Mutex::new(rules)),
            log: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn mart_queries(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|sql| {
                sql.contains(&format!("serving.{MART}"))
                    && !sql.contains("FROM system.")
                    && !sql.contains("FROM console.")
            })
            .cloned()
            .collect()
    }

    fn alert_rule_inserts(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|sql| sql.contains("INSERT INTO console.alert_rule"))
            .cloned()
            .collect()
    }

    fn clear_log(&self) {
        self.log.lock().unwrap().clear();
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
    fn record_alert_rule_insert(&self, sql: &str) {
        let Some(id) = inserted_column(sql, "id") else {
            return;
        };
        let kind = inserted_column(sql, "type").unwrap_or_else(|| "alert".to_owned());
        let name = inserted_column(sql, "name").unwrap_or_default();
        let board = inserted_column(sql, "board").unwrap_or_default();
        let owner_id = inserted_column(sql, "owner_id").unwrap_or_default();
        let target = inserted_column(sql, "target").unwrap_or_default();
        let channel = inserted_column(sql, "channel").unwrap_or_else(|| "webhook".to_owned());
        let schedule = inserted_column(sql, "schedule").unwrap_or_default();
        let time_zone = inserted_column(sql, "time_zone").unwrap_or_default();
        let mut row = digest_rule_row(&id, &board, &owner_id, &target);
        row["name"] = json!(name);
        row["type"] = json!(kind);
        row["channel"] = json!(channel);
        row["schedule"] = json!(schedule);
        row["time_zone"] = json!(time_zone);
        let mut rules = self.rules.lock().unwrap();
        rules.retain(|r| r["id"] != id);
        rules.push(row);
    }

    fn system_columns_response() -> ResponseTemplate {
        let cols: Vec<Value> = [
            ("email", "String"),
            ("region", "String"),
            ("owner_id", "String"),
            ("visitors", "UInt32"),
        ]
        .iter()
        .map(|(name, ty)| {
            json!({
                "table": MART,
                "name": name,
                "type": ty,
                "default_kind": "",
                "default_expression": "",
            })
        })
        .collect();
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
}

impl Respond for FakeCh {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let sql = String::from_utf8_lossy(&request.body).into_owned();
        self.log.lock().unwrap().push(sql.clone());

        if sql.contains("INSERT INTO console.alert_rule") {
            self.record_alert_rule_insert(&sql);
            return ResponseTemplate::new(200).set_body_string("Ok.\n");
        }
        if sql.contains("FROM console.alert_rule") {
            let all = self.rules.lock().unwrap().clone();
            let filtered: Vec<Value> = if let Some(at) = sql.find("id='") {
                let rest = &sql[at + "id='".len()..];
                let wanted = &rest[..rest.find('\'').unwrap_or(rest.len())];
                all.into_iter().filter(|r| r["id"] == wanted).collect()
            } else {
                all
            };
            return rows(&[], &filtered);
        }
        if sql.contains("FROM console.bi_chart") {
            let all = self.charts.lock().unwrap().clone();
            let filtered: Vec<Value> = all
                .into_iter()
                .filter(|c| !clause_hides_board(&sql, c["board"].as_str().unwrap_or("")))
                .collect();
            return rows(
                &[
                    ("id", "String"),
                    ("board", "String"),
                    ("created_by", "String"),
                    ("created_at", "String"),
                    ("spec_json", "String"),
                ],
                &filtered,
            );
        }
        if sql.contains("FROM console.bi_board") {
            let all = self.boards.lock().unwrap().clone();
            let filtered: Vec<Value> = all
                .into_iter()
                .filter(|b| {
                    let id = b["id"].as_str().unwrap_or("");
                    if clause_hides_board(&sql, id) {
                        return false;
                    }
                    if let Some(at) = sql.find("id='") {
                        let rest = &sql[at + "id='".len()..];
                        let wanted = &rest[..rest.find('\'').unwrap_or(rest.len())];
                        return id == wanted;
                    }
                    true
                })
                .collect();
            return rows(&[], &filtered);
        }
        if sql.contains("FROM console.bi_metric") {
            return rows(&[], &[metric_row()]);
        }
        if sql.contains("FROM console.bi_folder")
            || sql.contains("FROM console.bi_sql_source")
            || sql.contains("FROM console.bi_field")
        {
            return rows(&[], &[]);
        }
        if sql.contains("FROM system.tables") {
            return rows(&[("n", "String")], &[json!({ "n": "1" })]);
        }
        if sql.contains("FROM system.columns") {
            return Self::system_columns_response();
        }
        if sql.contains(&format!("serving.{MART}")) {
            let v = if sql.contains("'***'") && sql.contains("'Bali'") {
                42.0
            } else if sql.contains("'***'") && sql.contains("'Java'") {
                77.0
            } else if sql.contains("'***'") {
                55.0
            } else {
                999.0
            };
            return rows(&[("v", "Float64")], &[json!({ "v": v })]);
        }
        ResponseTemplate::new(200).set_body_string("Ok.\n")
    }
}

struct Harness {
    app: TestApp,
    fake: FakeCh,
    scheduler_token: String,
    _ch: MockServer,
}

async fn harness(boards: Vec<Value>, charts: Vec<Value>, rules: Vec<Value>) -> Harness {
    let fake = FakeCh::new(boards, charts, rules);
    let ch = fake.serve().await;
    let env = HashMap::from([
        ("CH_URL".to_owned(), ch.uri()),
        ("CATALOG_TENANT_ID".to_owned(), CATALOG_TENANT.to_owned()),
        ("ALERTS_RUN_TOKEN".to_owned(), RUN_TOKEN.to_owned()),
    ]);
    let app = spin_up_with_env(&env).await;
    let scheduler_token = format!("svc-sec89-scheduler-{}", Uuid::new_v4());
    let svc = lakehouse_store::identity::create_service_identity(
        &app.pool,
        &lakehouse_store::identity::CreateServiceIdentityInput {
            name: format!("sec89-scheduler-{}", Uuid::new_v4()),
            scopes: vec!["alert:read".to_owned()],
            environment: "test".to_owned(),
        },
    )
    .await
    .unwrap();
    lakehouse_auth::service_token::ensure_service_credential(
        &app.pool,
        svc.id.parse().unwrap(),
        &lakehouse_auth::Secret::new(scheduler_token.clone()),
    )
    .await
    .unwrap();
    Harness {
        app,
        fake,
        scheduler_token,
        _ch: ch,
    }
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

async fn run_rule_via_scheduler(h: &Harness, rule_id: &str) -> (StatusCode, Value) {
    let resp = h
        .app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/alerts/run?id={rule_id}"))
                .header("authorization", format!("Bearer {}", h.scheduler_token))
                .header("x-run-token", RUN_TOKEN)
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

async fn test_rule(h: &Harness, cookie: &str, rule_id: &str) -> (StatusCode, Value) {
    let resp = h
        .app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/alerts/test?id={rule_id}"))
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

async fn state_of(pool: &PgPool, rule_id: &str) -> Option<(String, Option<String>)> {
    sqlx::query_as("SELECT state, reason FROM alert_rule_state WHERE rule_id = $1")
        .bind(rule_id)
        .fetch_optional(pool)
        .await
        .unwrap()
}

/// Silence `rule_id` so an allowed digest or alert settles cleanly to `ok`
/// without requiring an external TLS SMTP relay (same pattern as
/// `tests/chart_alerts.rs`).
async fn silence_rule(pool: &PgPool, rule_id: &str) {
    let now = OffsetDateTime::now_utc();
    let item = insert_from_fired_rule(
        pool,
        &FiredRule {
            rule_id,
            title: "SEC-89 test rule",
            severity: Some("low"),
            source: "Alert rules",
            affected: "",
            detail: "seed",
        },
        now - Duration::hours(1),
    )
    .await
    .unwrap()
    .unwrap();
    silence_alert(pool, &item.id, now + Duration::hours(1))
        .await
        .unwrap();
}

// ── 1. Narrow owner's digest is masked & row-filtered (with __principal_id__) ─

#[tokio::test]
async fn sec89_narrow_owner_digest_applies_masks_row_filters_and_principal_id() {
    let h = harness(
        vec![board_row(BOARD, BOARD_NAME, "")],
        vec![kpi_chart_row("c_kpi", BOARD, "Active Customers", MART)],
        vec![],
    )
    .await;
    let owner = create_user(&h.app.pool, "dashboard:read,alert:write", CATALOG_TENANT).await;
    add_policy(
        &h.app.pool,
        "sec89-narrow-owner",
        &owner.role_name,
        &format!("serving.{MART}"),
        &["email"],
        Some("region = 'Bali' AND owner_id = __principal_id__"),
    )
    .await;
    h.fake.rules.lock().unwrap().push(digest_rule_row(
        RULE_DIGEST,
        BOARD,
        &owner.id.to_string(),
        DIGEST_EMAIL,
    ));
    silence_rule(&h.app.pool, RULE_DIGEST).await;

    let (status, body) = run_rule_via_scheduler(&h, RULE_DIGEST).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let res = &body["results"][0];
    assert_eq!(res["fired"], json!(true), "{body}");
    assert_eq!(res["skipped"], Value::Null, "{body}");

    let queries = h.fake.mart_queries();
    assert_eq!(queries.len(), 1, "one KPI tile query: {queries:?}");
    let sql = &queries[0];
    assert!(
        sql.contains("'***'"),
        "owner's column mask must be rewritten into digest SQL: {sql}"
    );
    assert!(
        sql.contains("region = 'Bali'"),
        "owner's row filter must be rewritten into digest SQL: {sql}"
    );
    assert!(
        sql.contains(&owner.id.to_string()),
        "__principal_id__ must substitute the owner's UUID: {sql}"
    );

    let (state, reason) = state_of(&h.app.pool, RULE_DIGEST)
        .await
        .expect("digest state recorded");
    assert_eq!(state, "ok");
    assert_eq!(reason, None);
}

// ── 2. Admin owner's digest & mart alert still honor Dashboard Viewer policy ───

#[tokio::test]
async fn sec89_admin_owner_digest_and_mart_alert_still_honor_dashboard_viewer_policy() {
    let h = harness(
        vec![board_row(BOARD, BOARD_NAME, "")],
        vec![kpi_chart_row("c_kpi", BOARD, "Active Customers", MART)],
        vec![],
    )
    .await;
    let admin = create_user(&h.app.pool, "*:*", CATALOG_TENANT).await;
    add_policy(
        &h.app.pool,
        "sec89-dv-mask-filter",
        "Dashboard Viewer",
        &format!("serving.{MART}"),
        &["email"],
        Some("region = 'Java'"),
    )
    .await;
    h.fake.rules.lock().unwrap().push(digest_rule_row(
        RULE_DIGEST,
        BOARD,
        &admin.id.to_string(),
        DIGEST_EMAIL,
    ));
    h.fake.rules.lock().unwrap().push(mart_rule_row(
        RULE_MART,
        &admin.id.to_string(),
        DIGEST_EMAIL,
    ));
    silence_rule(&h.app.pool, RULE_DIGEST).await;
    silence_rule(&h.app.pool, RULE_MART).await;

    // Digest owned by admin still gets Dashboard Viewer's mask + row filter.
    let (status, body) = run_rule_via_scheduler(&h, RULE_DIGEST).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["fired"], json!(true), "{body}");
    let digest_queries = h.fake.mart_queries();
    assert_eq!(digest_queries.len(), 1, "{digest_queries:?}");
    assert!(
        digest_queries[0].contains("'***'") && digest_queries[0].contains("region = 'Java'"),
        "admin digest must still intersect with Dashboard Viewer: {}",
        digest_queries[0]
    );

    // Mart alert owned by admin also intersects with Dashboard Viewer.
    h.fake.clear_log();
    let (status, body) = run_rule_via_scheduler(&h, RULE_MART).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["value"].as_f64(), Some(77.0), "{body}");
    let mart_queries = h.fake.mart_queries();
    assert_eq!(mart_queries.len(), 1, "{mart_queries:?}");
    assert!(
        mart_queries[0].contains("'***'") && mart_queries[0].contains("region = 'Java'"),
        "admin mart alert must also intersect with Dashboard Viewer: {}",
        mart_queries[0]
    );
}

// ── 3. Legacy ownerless digest stops with NO_OWNER and never emits board name ─

#[tokio::test]
async fn sec89_ownerless_digest_stops_with_no_owner_and_never_emits_board_name() {
    let h = harness(
        vec![board_row(BOARD, BOARD_NAME, "")],
        vec![kpi_chart_row("c_kpi", BOARD, "Active Customers", MART)],
        vec![],
    )
    .await;
    h.fake
        .rules
        .lock()
        .unwrap()
        .push(digest_rule_row(RULE_DIGEST, BOARD, "", DIGEST_EMAIL));

    let (status, body) = run_rule_via_scheduler(&h, RULE_DIGEST).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let res = &body["results"][0];
    assert_eq!(res["fired"], json!(false), "{body}");
    assert_eq!(res["skipped"], json!(NO_OWNER), "{body}");
    assert_eq!(
        res["delivered"],
        Value::Null,
        "ownerless digest must never attempt delivery (board name never emitted): {body}"
    );
    assert!(
        !body.to_string().contains(BOARD_NAME),
        "response must never emit the board name: {body}"
    );
    assert!(
        h.fake.mart_queries().is_empty(),
        "ownerless digest must not execute any tile SQL"
    );
    let (state, reason) = state_of(&h.app.pool, RULE_DIGEST)
        .await
        .expect("stopped state persisted");
    assert_eq!(state, "stopped");
    assert_eq!(reason.as_deref(), Some(NO_OWNER));
}

// ── 4. Ownerless mart & metric alert rules stop with NO_OWNER ────────────────

#[tokio::test]
async fn sec89_ownerless_mart_and_metric_rules_stop_with_no_owner_and_never_run_as_viewer() {
    let h = harness(vec![], vec![], vec![]).await;
    h.fake
        .rules
        .lock()
        .unwrap()
        .push(mart_rule_row(RULE_MART, "", DIGEST_EMAIL));
    h.fake
        .rules
        .lock()
        .unwrap()
        .push(metric_rule_row(RULE_METRIC, "", DIGEST_EMAIL));

    for rule_id in [RULE_MART, RULE_METRIC] {
        let (status, body) = run_rule_via_scheduler(&h, rule_id).await;
        assert_eq!(status, StatusCode::OK, "{rule_id}: {body}");
        let res = &body["results"][0];
        assert_eq!(res["fired"], json!(false), "{rule_id}: {body}");
        assert_eq!(res["skipped"], json!(NO_OWNER), "{rule_id}: {body}");
        assert_eq!(
            res["delivered"],
            Value::Null,
            "{rule_id} must never attempt delivery: {body}"
        );
        let (state, reason) = state_of(&h.app.pool, rule_id)
            .await
            .expect("stopped state persisted");
        assert_eq!(state, "stopped", "{rule_id}");
        assert_eq!(reason.as_deref(), Some(NO_OWNER), "{rule_id}");
    }
    assert!(
        h.fake.mart_queries().is_empty(),
        "ownerless mart/metric rules must never fall back to Dashboard Viewer and query ClickHouse"
    );
}

// ── 5. Owner disabled / deleted / missing alert:write or dashboard:read ──────

#[tokio::test]
async fn sec89_digest_stops_when_owner_disabled_deleted_or_loses_permissions() {
    let h = harness(
        vec![board_row(BOARD, BOARD_NAME, "")],
        vec![kpi_chart_row("c_kpi", BOARD, "Active Customers", MART)],
        vec![],
    )
    .await;
    let owner = create_user(&h.app.pool, "dashboard:read,alert:write", CATALOG_TENANT).await;
    h.fake.rules.lock().unwrap().push(digest_rule_row(
        RULE_DIGEST,
        BOARD,
        &owner.id.to_string(),
        DIGEST_EMAIL,
    ));

    // Sub-case A: owner loses `alert:write` -> OWNER_NO_PERMISSION.
    sqlx::query("UPDATE role SET permissions = 'dashboard:read' WHERE id = $1")
        .bind(owner.role_id)
        .execute(&h.app.pool)
        .await
        .unwrap();
    let (status, body) = run_rule_via_scheduler(&h, RULE_DIGEST).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["fired"], json!(false), "{body}");
    assert_eq!(body["results"][0]["delivered"], Value::Null, "{body}");
    assert_eq!(
        body["results"][0]["skipped"],
        json!(OWNER_NO_PERMISSION),
        "{body}"
    );
    assert_eq!(
        state_of(&h.app.pool, RULE_DIGEST).await,
        Some(("stopped".to_owned(), Some(OWNER_NO_PERMISSION.to_owned())))
    );

    // Sub-case B: owner has `alert:write` but loses `dashboard:read` -> DIGEST_BOARD_UNAVAILABLE.
    sqlx::query("UPDATE role SET permissions = 'alert:write' WHERE id = $1")
        .bind(owner.role_id)
        .execute(&h.app.pool)
        .await
        .unwrap();
    let (status, body) = run_rule_via_scheduler(&h, RULE_DIGEST).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["delivered"], Value::Null, "{body}");
    assert_eq!(
        body["results"][0]["skipped"],
        json!(DIGEST_BOARD_UNAVAILABLE),
        "{body}"
    );
    assert_eq!(
        state_of(&h.app.pool, RULE_DIGEST).await,
        Some((
            "stopped".to_owned(),
            Some(DIGEST_BOARD_UNAVAILABLE.to_owned())
        ))
    );

    // Restore permissions, then disable owner -> OWNER_GONE.
    sqlx::query("UPDATE role SET permissions = 'dashboard:read,alert:write' WHERE id = $1")
        .bind(owner.role_id)
        .execute(&h.app.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE app_user SET status = 'inactive' WHERE id = $1")
        .bind(owner.id)
        .execute(&h.app.pool)
        .await
        .unwrap();
    let (status, body) = run_rule_via_scheduler(&h, RULE_DIGEST).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["delivered"], Value::Null, "{body}");
    assert_eq!(body["results"][0]["skipped"], json!(OWNER_GONE), "{body}");
    assert_eq!(
        state_of(&h.app.pool, RULE_DIGEST).await,
        Some(("stopped".to_owned(), Some(OWNER_GONE.to_owned())))
    );

    // Sub-case D: delete owner -> OWNER_GONE.
    sqlx::query("DELETE FROM app_user WHERE id = $1")
        .bind(owner.id)
        .execute(&h.app.pool)
        .await
        .unwrap();
    let (status, body) = run_rule_via_scheduler(&h, RULE_DIGEST).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["delivered"], Value::Null, "{body}");
    assert_eq!(body["results"][0]["skipped"], json!(OWNER_GONE), "{body}");

    assert!(
        h.fake.mart_queries().is_empty(),
        "no tile SQL may run when owner is inactive/deleted/unpermitted"
    );
}

// ── 6. Board ACL, personal space, GOV-17 (owner OR viewer), tenant reach ─────

async fn assert_digest_stopped(h: &Harness, expected_reason: &str) {
    let (status, body) = run_rule_via_scheduler(h, RULE_DIGEST).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["delivered"], Value::Null, "{body}");
    assert_eq!(
        body["results"][0]["skipped"],
        json!(expected_reason),
        "{body}"
    );
    assert!(
        !body.to_string().contains(BOARD_NAME),
        "blocked digest response must never emit board name: {body}"
    );
    assert_eq!(
        state_of(&h.app.pool, RULE_DIGEST).await,
        Some(("stopped".to_owned(), Some(expected_reason.to_owned())))
    );
}

#[tokio::test]
async fn sec89_digest_stops_and_hides_board_name_when_board_acl_gov17_or_tenant_blocks() {
    let h = harness(
        vec![
            board_row(BOARD, BOARD_NAME, ""),
            board_row(PERSONAL_BOARD, "Personal Secret Board", "some-owner"),
        ],
        vec![
            kpi_chart_row("c_kpi", BOARD, "Active Customers", MART),
            kpi_chart_row("c_pers", PERSONAL_BOARD, "Private KPI", MART),
        ],
        vec![],
    )
    .await;
    let owner = create_user(&h.app.pool, "dashboard:read,alert:write", CATALOG_TENANT).await;
    h.fake.rules.lock().unwrap().push(digest_rule_row(
        RULE_DIGEST,
        BOARD,
        &owner.id.to_string(),
        DIGEST_EMAIL,
    ));

    // Sub-case A: board restricted via ACL (even with owner listed as viewer).
    replace_item(
        &h.app.pool,
        "board",
        BOARD,
        &[NewRule {
            user_id: Some(owner.id),
            role_id: None,
            level: "view".to_owned(),
        }],
        true,
        Some(owner.id),
    )
    .await
    .unwrap();
    assert_digest_stopped(&h, DIGEST_BOARD_RESTRICTED).await;
    replace_item(&h.app.pool, "board", BOARD, &[], false, Some(owner.id))
        .await
        .unwrap();

    // Sub-case B: personal-space board -> DIGEST_BOARD_UNAVAILABLE.
    h.fake.boards.lock().unwrap()[1]["owner_id"] = json!(owner.id.to_string());
    h.fake.rules.lock().unwrap()[0]["board"] = json!(PERSONAL_BOARD);
    assert_digest_stopped(&h, DIGEST_BOARD_UNAVAILABLE).await;
    h.fake.rules.lock().unwrap()[0]["board"] = json!(BOARD);

    // Sub-case C: GOV-17 table access narrowed on owner's role -> DIGEST_BOARD_UNAVAILABLE.
    narrow_role_id(&h.app.pool, owner.role_id, &[("serving", "other_mart")]).await;
    assert_digest_stopped(&h, DIGEST_BOARD_UNAVAILABLE).await;
    sqlx::query("UPDATE role SET read_scope = 'all' WHERE id = $1")
        .bind(owner.role_id)
        .execute(&h.app.pool)
        .await
        .unwrap();

    // Sub-case D: GOV-17 table access narrowed on `Dashboard Viewer` -> DIGEST_BOARD_UNAVAILABLE.
    narrow_role_by_name(
        &h.app.pool,
        "Dashboard Viewer",
        &[("serving", "other_mart")],
    )
    .await;
    assert_digest_stopped(&h, DIGEST_BOARD_UNAVAILABLE).await;
    sqlx::query("UPDATE role SET read_scope = 'all' WHERE name = 'Dashboard Viewer'")
        .execute(&h.app.pool)
        .await
        .unwrap();

    // Sub-case E: owner moved out of CATALOG_TENANT -> DIGEST_BOARD_UNAVAILABLE.
    sqlx::query("DELETE FROM app_user_tenant WHERE user_id = $1")
        .bind(owner.id)
        .execute(&h.app.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
        .bind(owner.id)
        .bind(OTHER_TENANT.parse::<Uuid>().unwrap())
        .execute(&h.app.pool)
        .await
        .unwrap();
    assert_digest_stopped(&h, DIGEST_BOARD_UNAVAILABLE).await;

    assert!(
        h.fake.mart_queries().is_empty(),
        "none of the blocked digests may execute tile SQL"
    );
}

// ── 7. HTTP & assistant save sets owner_id; service identity rejected (400) ──

async fn send_json_request(
    h: &Harness,
    method: &str,
    uri: &str,
    auth_header: (&str, &str),
    payload: Value,
) -> (StatusCode, Value) {
    let resp = h
        .app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(auth_header.0, auth_header.1)
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn sec89_saving_digest_via_http_records_owner_and_blocks_service_identities() {
    const SVC_TOKEN: &str = "svc-sec89-digest-save-refused-token";
    let h = harness(
        vec![board_row(BOARD, BOARD_NAME, "")],
        vec![kpi_chart_row("c_kpi", BOARD, "Active Customers", MART)],
        vec![],
    )
    .await;
    let alice = create_user(&h.app.pool, "dashboard:read,alert:write", CATALOG_TENANT).await;
    let bob = create_user(&h.app.pool, "dashboard:read,alert:write", CATALOG_TENANT).await;

    // 7a. HTTP POST /api/alerts saves digest with Alice as owner_id.
    let (status, created) = send_json_request(
        &h,
        "POST",
        "/api/alerts",
        ("cookie", &alice.cookie),
        json!({
            "name": "Alice Digest", "type": "digest", "board": BOARD,
            "channel": "email", "target": DIGEST_EMAIL,
            "schedule": { "kind": "daily", "hour": 8, "minute": 0 }, "timeZone": "UTC",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let saved_id = created["rule"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        created["rule"]["ownerId"].as_str(),
        Some(alice.id.to_string().as_str()),
        "POST /api/alerts must record owner_id on digest: {created}"
    );
    let inserts = h.fake.alert_rule_inserts();
    assert_eq!(inserts.len(), 1);
    assert_eq!(
        inserted_column(&inserts[0], "owner_id").as_deref(),
        Some(alice.id.to_string().as_str())
    );

    // 7b. HTTP PUT /api/alerts by Bob updates digest and rebinds owner_id to Bob.
    let (status, updated) = send_json_request(
        &h,
        "PUT",
        "/api/alerts",
        ("cookie", &bob.cookie),
        json!({
            "id": saved_id, "name": "Bob Updated Digest", "type": "digest", "board": BOARD,
            "channel": "email", "target": DIGEST_EMAIL,
            "schedule": { "kind": "daily", "hour": 9, "minute": 0 }, "timeZone": "UTC",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        updated["rule"]["ownerId"].as_str(),
        Some(bob.id.to_string().as_str()),
        "PUT /api/alerts must rebind owner_id on digest: {updated}"
    );

    // 7c. Service identity attempting to save a digest fails closed with 400.
    let identity = lakehouse_store::identity::create_service_identity(
        &h.app.pool,
        &lakehouse_store::identity::CreateServiceIdentityInput {
            name: "sec89-svc".to_owned(),
            scopes: vec!["dashboard:read".to_owned(), "alert:write".to_owned()],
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
    let inserts_before = h.fake.alert_rule_inserts().len();

    let bearer = format!("Bearer {SVC_TOKEN}");
    let (status, err_body) = send_json_request(
        &h,
        "POST",
        "/api/alerts",
        ("authorization", &bearer),
        json!({
            "name": "Service Digest", "type": "digest", "board": BOARD,
            "channel": "email", "target": DIGEST_EMAIL,
            "schedule": { "kind": "daily", "hour": 8, "minute": 0 }, "timeZone": "UTC",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        err_body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("signed-in user"),
        "service identity must be refused cleanly: {err_body}"
    );
    assert_eq!(
        h.fake.alert_rule_inserts().len(),
        inserts_before,
        "service identity must not insert any digest row"
    );
}

#[tokio::test]
async fn sec89_saving_digest_via_assistant_records_and_rebinds_owner() {
    let h = harness(
        vec![board_row(BOARD, BOARD_NAME, "")],
        vec![kpi_chart_row("c_kpi", BOARD, "Active Customers", MART)],
        vec![],
    )
    .await;
    let alice = create_user(
        &h.app.pool,
        "dashboard:read,alert:write,assistant:use",
        CATALOG_TENANT,
    )
    .await;
    let bob = create_user(
        &h.app.pool,
        "dashboard:read,alert:write,assistant:use",
        CATALOG_TENANT,
    )
    .await;

    let (status, ai_created) = send_json_request(
        &h,
        "POST",
        "/api/ai/tool",
        ("cookie", &alice.cookie),
        json!({
            "tool": "create_alert_rule",
            "mode": "build",
            "args": {
                "name": "Assistant Digest", "type": "digest", "board": BOARD,
                "channel": "email", "target": DIGEST_EMAIL,
                "schedule": { "kind": "daily", "hour": 10, "minute": 0 },
                "timeZone": "UTC", "confirmed": true,
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ai_created["outcome"], "executed", "{ai_created}");
    let ai_id = ai_created["result"]["rule"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        ai_created["result"]["rule"]["ownerId"].as_str(),
        Some(alice.id.to_string().as_str()),
        "assistant create_alert_rule must record owner_id on digest: {ai_created}"
    );

    let (status, ai_updated) = send_json_request(
        &h,
        "POST",
        "/api/ai/tool",
        ("cookie", &bob.cookie),
        json!({
            "tool": "update_alert_rule",
            "mode": "build",
            "args": {
                "id": ai_id, "name": "Assistant Digest Rebound", "type": "digest", "board": BOARD,
                "channel": "email", "target": DIGEST_EMAIL,
                "schedule": { "kind": "daily", "hour": 11, "minute": 0 },
                "timeZone": "UTC", "confirmed": true,
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ai_updated["outcome"], "executed", "{ai_updated}");
    assert_eq!(
        ai_updated["result"]["rule"]["ownerId"].as_str(),
        Some(bob.id.to_string().as_str()),
        "assistant update_alert_rule must record owner_id on digest: {ai_updated}"
    );
}

// ── 8. POST /api/alerts/test enforces digest ReadAs, owner & board visibility ─

#[tokio::test]
async fn sec89_alert_test_route_enforces_digest_read_as_owner_and_board_visibility() {
    let h = harness(
        vec![board_row(BOARD, BOARD_NAME, "")],
        vec![kpi_chart_row("c_kpi", BOARD, "Active Customers", MART)],
        vec![],
    )
    .await;
    let owner = create_user(&h.app.pool, "dashboard:read,alert:write", CATALOG_TENANT).await;
    let admin = create_user(&h.app.pool, "*:*", CATALOG_TENANT).await;
    add_policy(
        &h.app.pool,
        "sec89-test-route-owner",
        &owner.role_name,
        &format!("serving.{MART}"),
        &["email"],
        Some("region = 'Bali' AND owner_id = __principal_id__"),
    )
    .await;
    h.fake.rules.lock().unwrap().push(digest_rule_row(
        RULE_DIGEST,
        BOARD,
        &owner.id.to_string(),
        DIGEST_EMAIL,
    ));
    silence_rule(&h.app.pool, RULE_DIGEST).await;

    // 8a. Even when an admin triggers `POST /api/alerts/test`, the digest reads
    // as the rule's live owner ∩ Dashboard Viewer (masked & filtered for owner).
    let (status, body) = test_rule(&h, &admin.cookie, RULE_DIGEST).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["fired"], json!(true), "{body}");
    let queries = h.fake.mart_queries();
    assert_eq!(queries.len(), 1, "{queries:?}");
    assert!(
        queries[0].contains("'***'")
            && queries[0].contains("region = 'Bali'")
            && queries[0].contains(&owner.id.to_string()),
        "POST /api/alerts/test must enforce ReadAs for digest owner: {}",
        queries[0]
    );

    // 8b. When Dashboard Viewer loses GOV-17 access, POST /api/alerts/test stops
    // the digest and never executes tile SQL or delivers.
    h.fake.clear_log();
    narrow_role_by_name(
        &h.app.pool,
        "Dashboard Viewer",
        &[("serving", "other_mart")],
    )
    .await;
    let (status, body) = test_rule(&h, &admin.cookie, RULE_DIGEST).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["fired"], json!(false), "{body}");
    assert_eq!(body["results"][0]["delivered"], Value::Null, "{body}");
    assert_eq!(
        body["results"][0]["skipped"],
        json!(DIGEST_BOARD_UNAVAILABLE),
        "{body}"
    );
    assert!(
        h.fake.mart_queries().is_empty(),
        "blocked digest test run must execute zero tile SQL"
    );

    // Restore Dashboard Viewer, then make rule ownerless -> stops with NO_OWNER.
    sqlx::query("UPDATE role SET read_scope = 'all' WHERE name = 'Dashboard Viewer'")
        .execute(&h.app.pool)
        .await
        .unwrap();
    h.fake.rules.lock().unwrap()[0]["owner_id"] = json!("");
    let (status, body) = test_rule(&h, &admin.cookie, RULE_DIGEST).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["fired"], json!(false), "{body}");
    assert_eq!(body["results"][0]["delivered"], Value::Null, "{body}");
    assert_eq!(body["results"][0]["skipped"], json!(NO_OWNER), "{body}");
    assert!(
        h.fake.mart_queries().is_empty(),
        "ownerless digest test run must execute zero tile SQL"
    );
}

async fn get_alerts(h: &Harness, cookie: &str) -> Value {
    let resp = h
        .app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/alerts")
                .header("cookie", cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn find_rule<'a>(listed: &'a Value, id: &str) -> &'a Value {
    listed["rules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id)
        .unwrap_or_else(|| panic!("rule {id} missing from {listed}"))
}

fn blank_digest_put(id: &str, name: &str, hour: u8) -> Value {
    json!({
        "id": id, "name": name, "type": "digest", "board": BOARD,
        "channel": "webhook", "target": "",
        "schedule": { "kind": "daily", "hour": hour, "minute": 30 },
        "timeZone": "UTC",
    })
}

/// `SEC-89 Opus R1 review fix` (B1: keep `SEC-91` hidden-target owner
/// preservation on digest `PUT`): a non-owner with `alert:write` who `PUT`s an
/// existing digest with a blank `target` preserves both the stored secret
/// webhook URL and the stored `owner_id` (or `None` for a legacy ownerless
/// digest), so a subsequent `GET /api/alerts` still hides the target instead of
/// revealing the previous owner's webhook via ownership takeover.
#[tokio::test]
async fn sec89_digest_put_with_blank_target_preserves_owner_and_hides_target() {
    const SECRET_WEBHOOK: &str = "https://93.184.216.34/sec89-secret-digest-hook";
    const LEGACY_DIGEST: &str = "al_sec89_legacy_digest";

    let h = harness(
        vec![board_row(BOARD, BOARD_NAME, "")],
        vec![kpi_chart_row("c_kpi", BOARD, "Active Customers", MART)],
        vec![],
    )
    .await;
    let perms = "dashboard:read,alert:read,alert:write";
    let alice = create_user(&h.app.pool, perms, CATALOG_TENANT).await;
    let bob = create_user(&h.app.pool, perms, CATALOG_TENANT).await;
    let alice_id = alice.id.to_string();

    let mut owned = digest_rule_row(RULE_DIGEST, BOARD, &alice_id, SECRET_WEBHOOK);
    owned["channel"] = json!("webhook");
    let mut legacy = digest_rule_row(LEGACY_DIGEST, BOARD, "", SECRET_WEBHOOK);
    legacy["channel"] = json!("webhook");
    h.fake.rules.lock().unwrap().extend([owned, legacy]);

    // Non-owner User B PUTs User A's digest with a blank target.
    let (status, updated) = send_json_request(
        &h,
        "PUT",
        "/api/alerts",
        ("cookie", &bob.cookie),
        blank_digest_put(RULE_DIGEST, "Executive Digest Rescheduled", 9),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(
        updated["rule"]["ownerId"].as_str(),
        Some(alice_id.as_str()),
        "blank-target digest PUT must keep User A as owner: {updated}"
    );
    assert_eq!(updated["rule"]["targetHidden"], json!(true), "{updated}");
    assert!(updated["rule"].get("target").is_none(), "{updated}");
    assert!(!updated.to_string().contains(SECRET_WEBHOOK), "{updated}");

    // Stored ClickHouse row kept User A as owner and preserved the secret URL.
    {
        let rules = h.fake.rules.lock().unwrap();
        let stored = rules.iter().find(|r| r["id"] == RULE_DIGEST).unwrap();
        assert_eq!(stored["name"], json!("Executive Digest Rescheduled"));
        assert_eq!(stored["owner_id"], json!(alice_id));
        assert_eq!(stored["target"], json!(SECRET_WEBHOOK));
    }

    // Subsequent GET as User B still hides User A's webhook URL; User A sees it.
    let bob_listed = get_alerts(&h, &bob.cookie).await;
    let bob_view = find_rule(&bob_listed, RULE_DIGEST);
    assert_eq!(bob_view["ownerId"].as_str(), Some(alice_id.as_str()));
    assert_eq!(bob_view["targetHidden"], json!(true), "{bob_view}");
    assert!(bob_view.get("target").is_none(), "{bob_view}");
    assert!(!bob_listed.to_string().contains(SECRET_WEBHOOK));

    let alice_listed = get_alerts(&h, &alice.cookie).await;
    let alice_view = find_rule(&alice_listed, RULE_DIGEST);
    assert_eq!(alice_view["target"], json!(SECRET_WEBHOOK), "{alice_view}");
    assert!(alice_view.get("targetHidden").is_none(), "{alice_view}");

    // Legacy ownerless digest edited with blank target stays ownerless (`None`)
    // and still stops closed with `NO_OWNER` on the next run.
    let (status, legacy_updated) = send_json_request(
        &h,
        "PUT",
        "/api/alerts",
        ("cookie", &bob.cookie),
        blank_digest_put(LEGACY_DIGEST, "Legacy Digest Renamed", 10),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{legacy_updated}");
    assert!(legacy_updated["rule"].get("ownerId").is_none());
    assert_eq!(legacy_updated["rule"]["targetHidden"], json!(true));
    assert!(!legacy_updated.to_string().contains(SECRET_WEBHOOK));
    let (run_status, run_body) = run_rule_via_scheduler(&h, LEGACY_DIGEST).await;
    assert_eq!(run_status, StatusCode::OK, "{run_body}");
    assert_eq!(
        run_body["results"][0]["skipped"],
        json!(NO_OWNER),
        "{run_body}"
    );
}
