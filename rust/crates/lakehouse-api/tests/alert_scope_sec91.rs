//! `SEC-91` (`LH-EXTRA-12`, amending `DEC-16`): unified alert visibility,
//! target hiding, incident filtering, observed-value redaction, and test-run
//! authorization across every alert surface (`GET`/`PUT`/`DELETE /api/alerts`,
//! `POST /api/alerts/test`, `GET /api/overview/alerts`,
//! `POST /api/overview/alerts/{id}/{acknowledge,resolve,silence}`,
//! `GET /api/notifications`, and assistant `list_alert_rules` /
//! `run_alert_rule`).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::{TestApp, create_assistant_principal, session_cookie_for_user, spin_up_with_env};
use lakehouse_store::overview::{FiredRule, insert_from_fired_rule};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

const OTHER_TENANT: &str = "11111111-1111-4111-8111-000000000002";
const RULE_ALLOWED: &str = "al_allowed";
const RULE_FORBIDDEN: &str = "al_forbidden";
const RULE_SHARED: &str = "al_shared_chart";
const SHARED_CHART: &str = "c_shared";
const SECRET_WEBHOOK: &str = "https://93.184.216.34/secret-allowed-hook";
const FORBIDDEN_WEBHOOK: &str = "https://93.184.216.34/secret-forbidden-hook";
const SHARED_WEBHOOK: &str = "https://93.184.216.34/secret-shared-hook";
const NEW_WRITER_WEBHOOK: &str = "https://93.184.216.34/new-writer-hook";
const ALLOWED_OBSERVED_VALUE: &str = "4242.5";
const FORBIDDEN_OBSERVED_VALUE: &str = "987654.25";

#[derive(Clone)]
struct StoredRule {
    id: String,
    name: String,
    kind: &'static str,
    mart: String,
    measure: String,
    threshold: String,
    target: String,
    owner_id: String,
    chart: String,
}

impl StoredRule {
    fn to_row(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "type": self.kind,
            "mart": self.mart,
            "measure": self.measure,
            "agg": "sum",
            "op": ">",
            "threshold": self.threshold,
            "board": "",
            "channel": "webhook",
            "target": self.target,
            "enabled": "1",
            "created_at": "2026-10-26 00:00:00",
            "severity": "high",
            "pipeline": "",
            "metric": "",
            "connector": "",
            "asset": "",
            "chart": self.chart,
            "series": "",
            "condition": if self.chart.is_empty() { "" } else { "above" },
            "owner_id": self.owner_id,
            "filters_json": "[]",
        })
    }
}

/// Extract a named column literal from an `INSERT INTO console.alert_rule (...)
/// VALUES (...)` statement.
fn inserted_column(sql: &str, column: &str) -> Option<String> {
    let (head, values) = sql.split_once(") VALUES (")?;
    let columns = head.split_once('(')?.1;
    let at = columns.split(',').position(|c| c.trim() == column)?;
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

#[derive(Clone)]
struct FakeCh {
    rules: Arc<Mutex<Vec<StoredRule>>>,
    log: Arc<Mutex<Vec<String>>>,
}

impl FakeCh {
    fn statements(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

impl Respond for FakeCh {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let sql = String::from_utf8_lossy(&request.body).into_owned();
        self.log.lock().unwrap().push(sql.clone());
        let rows = |data: Vec<Value>| {
            let n = data.len();
            ResponseTemplate::new(200).set_body_json(json!({ "meta": [], "data": data, "rows": n }))
        };
        if sql.contains("INSERT INTO console.alert_rule") {
            if let Some(id) = inserted_column(&sql, "id") {
                let mut rules = self.rules.lock().unwrap();
                if let Some(existing) = rules.iter_mut().find(|r| r.id == id) {
                    if let Some(name) = inserted_column(&sql, "name") {
                        existing.name = name;
                    }
                    if let Some(target) = inserted_column(&sql, "target") {
                        existing.target = target;
                    }
                    if let Some(owner_id) = inserted_column(&sql, "owner_id") {
                        existing.owner_id = owner_id;
                    }
                }
            }
            return ResponseTemplate::new(200).set_body_string("Ok.\n");
        }
        if sql.contains("FROM console.alert_rule") {
            let rules = self.rules.lock().unwrap();
            let matching: Vec<Value> = if sql.contains(&format!("id='{RULE_ALLOWED}'")) {
                rules
                    .iter()
                    .filter(|r| r.id == RULE_ALLOWED)
                    .map(StoredRule::to_row)
                    .collect()
            } else if sql.contains(&format!("id='{RULE_FORBIDDEN}'")) {
                rules
                    .iter()
                    .filter(|r| r.id == RULE_FORBIDDEN)
                    .map(StoredRule::to_row)
                    .collect()
            } else if sql.contains(&format!("id='{RULE_SHARED}'")) {
                rules
                    .iter()
                    .filter(|r| r.id == RULE_SHARED)
                    .map(StoredRule::to_row)
                    .collect()
            } else if sql.contains("id=") {
                Vec::new()
            } else {
                rules.iter().map(StoredRule::to_row).collect()
            };
            return rows(matching);
        }
        if sql.contains("FROM console.bi_chart") {
            let spec = json!({
                "spec": {
                    "id": SHARED_CHART, "title": "Shared KPI", "kind": "kpi",
                    "mart": "mart_allowed", "sql": "SELECT sum(v) AS v FROM serving.mart_allowed",
                    "x": "", "y": "v"
                },
                "def": {
                    "title": "Shared KPI", "kind": "kpi", "mart": "mart_allowed",
                    "measures": ["v"], "aggregate": "sum"
                },
                "hasYear": false
            });
            return rows(vec![json!({
                "id": SHARED_CHART, "board": "default", "created_by": "ui",
                "created_at": "2026-01-01 00:00:00", "spec_json": spec.to_string()
            })]);
        }
        if sql.contains("system.columns") {
            return rows(vec![
                json!({ "table": "mart_allowed", "name": "revenue", "type": "Float64" }),
                json!({ "table": "mart_secret", "name": "payroll", "type": "Float64" }),
            ]);
        }
        if sql.contains("FROM serving.mart_allowed") || sql.contains("FROM serving.mart_secret") {
            return rows(vec![json!({ "v": 999.0 })]);
        }
        ResponseTemplate::new(200).set_body_string("Ok.\n")
    }
}

struct Fixture {
    app: TestApp,
    fake: FakeCh,
    _ch: MockServer,
    owner: Uuid,
    writer_same_tenant: Uuid,
    reader_same_tenant: Uuid,
    narrowed_writer: Uuid,
    other_tenant_writer: Uuid,
    admin: Uuid,
    inc_allowed: String,
    inc_forbidden: String,
    inc_legacy_allowed: String,
    inc_legacy_forbidden: String,
}

async fn narrow_user(pool: &PgPool, user: Uuid, grants: &[(&str, &str)]) {
    let roles: Vec<Uuid> =
        sqlx::query_scalar("SELECT role_id FROM app_user_role WHERE user_id = $1")
            .bind(user)
            .fetch_all(pool)
            .await
            .unwrap();
    for role in roles {
        sqlx::query("UPDATE role SET read_scope = 'listed' WHERE id = $1")
            .bind(role)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM role_read_grant WHERE role_id = $1")
            .bind(role)
            .execute(pool)
            .await
            .unwrap();
        for (schema, table) in grants {
            sqlx::query(
                "INSERT INTO role_read_grant (role_id, schema_name, table_name) VALUES ($1, $2, $3)",
            )
            .bind(role)
            .bind(schema)
            .bind(table)
            .execute(pool)
            .await
            .unwrap();
        }
    }
}

async fn seed_incidents(pool: &PgPool) -> (String, String, String, String) {
    let now = OffsetDateTime::now_utc();
    let inc_allowed = insert_from_fired_rule(
        pool,
        &FiredRule {
            rule_id: RULE_ALLOWED,
            title: "Revenue Spike",
            severity: Some("high"),
            source: "Alert rules",
            affected: "serving.mart_allowed",
            detail: &format!("sum(revenue) on mart_allowed = {ALLOWED_OBSERVED_VALUE} (> 100)"),
        },
        now,
    )
    .await
    .unwrap()
    .unwrap()
    .id;

    let inc_forbidden = insert_from_fired_rule(
        pool,
        &FiredRule {
            rule_id: RULE_FORBIDDEN,
            title: "Payroll Spike",
            severity: Some("high"),
            source: "Alert rules",
            affected: "serving.mart_secret",
            detail: &format!("sum(payroll) on mart_secret = {FORBIDDEN_OBSERVED_VALUE} (> 50)"),
        },
        now,
    )
    .await
    .unwrap()
    .unwrap()
    .id;

    let inc_legacy_allowed = "al-legacy-allowed".to_owned();
    let inc_legacy_forbidden = "al-legacy-forbidden".to_owned();
    for (id, affected, detail) in [
        (
            &inc_legacy_allowed,
            "serving.mart_allowed",
            "Legacy alert on mart_allowed",
        ),
        (
            &inc_legacy_forbidden,
            "serving.mart_secret",
            "Legacy alert on mart_secret",
        ),
    ] {
        sqlx::query(
            "INSERT INTO alert_instance \
             (id, severity, title, source, affected, at, status, detail, rule_id) \
             VALUES ($1, 'medium', $1, 'Seed', $2, $3, 'open', $4, NULL)",
        )
        .bind(id)
        .bind(affected)
        .bind(now)
        .bind(detail)
        .execute(pool)
        .await
        .unwrap();
    }

    (
        inc_allowed,
        inc_forbidden,
        inc_legacy_allowed,
        inc_legacy_forbidden,
    )
}

async fn fixture() -> Fixture {
    let fake = FakeCh {
        rules: Arc::new(Mutex::new(Vec::new())),
        log: Arc::new(Mutex::new(Vec::new())),
    };
    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(fake.clone())
        .mount(&ch)
        .await;
    let env: HashMap<String, String> = HashMap::from([
        ("CH_URL".to_owned(), ch.uri()),
        (
            "CATALOG_TENANT_ID".to_owned(),
            common::CATALOG_TENANT.to_owned(),
        ),
    ]);
    let app = spin_up_with_env(&env).await;

    let owner = create_assistant_principal(&app.pool, "alert:read, alert:write").await;
    let writer_same_tenant =
        create_assistant_principal(&app.pool, "alert:read, alert:write, dashboard:read").await;
    let reader_same_tenant = create_assistant_principal(&app.pool, "alert:read").await;
    let narrowed_writer =
        create_assistant_principal(&app.pool, "alert:read, alert:write, dashboard:read").await;
    let other_tenant_writer =
        create_assistant_principal(&app.pool, "alert:read, alert:write").await;
    let admin = create_assistant_principal(&app.pool, "*:*").await;

    for user in [
        owner,
        writer_same_tenant,
        reader_same_tenant,
        narrowed_writer,
    ] {
        common::in_the_catalog_tenant(&app.pool, user).await;
    }
    narrow_user(&app.pool, narrowed_writer, &[("serving", "mart_allowed")]).await;
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
        .bind(other_tenant_writer)
        .bind(Uuid::parse_str(OTHER_TENANT).unwrap())
        .execute(&app.pool)
        .await
        .unwrap();

    *fake.rules.lock().unwrap() = vec![
        StoredRule {
            id: RULE_ALLOWED.to_owned(),
            name: "Revenue Spike".to_owned(),
            kind: "alert",
            mart: "mart_allowed".to_owned(),
            measure: "revenue".to_owned(),
            threshold: "100".to_owned(),
            target: SECRET_WEBHOOK.to_owned(),
            owner_id: owner.to_string(),
            chart: String::new(),
        },
        StoredRule {
            id: RULE_FORBIDDEN.to_owned(),
            name: "Payroll Spike".to_owned(),
            kind: "alert",
            mart: "mart_secret".to_owned(),
            measure: "payroll".to_owned(),
            threshold: "50".to_owned(),
            target: FORBIDDEN_WEBHOOK.to_owned(),
            owner_id: owner.to_string(),
            chart: String::new(),
        },
        // `SEC-109`: a chart alert is shared through its visible chart, so a
        // non-owner `alert:write` user still sees it with `targetHidden: true`
        // (while the owner's mart rules stay private to the owner).
        StoredRule {
            id: RULE_SHARED.to_owned(),
            name: "Shared KPI alert".to_owned(),
            kind: "alert",
            mart: String::new(),
            measure: String::new(),
            threshold: "10".to_owned(),
            target: SHARED_WEBHOOK.to_owned(),
            owner_id: owner.to_string(),
            chart: SHARED_CHART.to_owned(),
        },
    ];

    let (inc_allowed, inc_forbidden, inc_legacy_allowed, inc_legacy_forbidden) =
        seed_incidents(&app.pool).await;

    Fixture {
        app,
        fake,
        _ch: ch,
        owner,
        writer_same_tenant,
        reader_same_tenant,
        narrowed_writer,
        other_tenant_writer,
        admin,
        inc_allowed,
        inc_forbidden,
        inc_legacy_allowed,
        inc_legacy_forbidden,
    }
}

async fn request_json(
    f: &Fixture,
    who: Uuid,
    http_method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let cookie = session_cookie_for_user(&f.app.pool, who).await;
    let mut builder = Request::builder()
        .method(http_method)
        .uri(uri)
        .header("cookie", cookie);
    let payload = if let Some(json_body) = body {
        builder = builder.header("content-type", "application/json");
        Body::from(json_body.to_string())
    } else {
        Body::empty()
    };
    let response = f
        .app
        .router
        .clone()
        .oneshot(builder.body(payload).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn call_ai_tool(f: &Fixture, who: Uuid, tool: &str, args: Value, mode: &str) -> Value {
    let (status, body) = request_json(
        f,
        who,
        "POST",
        "/api/ai/tool",
        Some(json!({ "tool": tool, "args": args, "mode": mode })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

#[tokio::test]
async fn target_visibility_matrix_across_rest_and_assistant() {
    let f = fixture().await;

    // `SEC-109`: a narrowed non-owner with `alert:read` only sees none of the
    // owner's mart rules (even though `mart_allowed` is in reach); the
    // non-owner `alert:write` user sees only the shared chart rule, still with
    // `targetHidden: true` and never its webhook URL (`SEC-91`).
    let (status, rest) = request_json(&f, f.reader_same_tenant, "GET", "/api/alerts", None).await;
    assert_eq!(status, StatusCode::OK, "{rest}");
    assert_eq!(rest["rules"], json!([]), "{rest}");
    let tool = call_ai_tool(
        &f,
        f.reader_same_tenant,
        "list_alert_rules",
        json!({}),
        "ask",
    )
    .await;
    assert_eq!(tool["outcome"], json!("executed"), "{tool}");
    assert_eq!(tool["result"]["rules"], json!([]), "{tool}");

    let (status, rest) = request_json(&f, f.writer_same_tenant, "GET", "/api/alerts", None).await;
    assert_eq!(status, StatusCode::OK, "{rest}");
    let rules = rest["rules"].as_array().unwrap();
    let ids: Vec<&str> = rules.iter().filter_map(|r| r["id"].as_str()).collect();
    assert_eq!(ids, vec![RULE_SHARED], "{rest}");
    for rule in rules {
        assert_eq!(rule["targetHidden"], json!(true), "{rule}");
        assert!(rule.get("target").is_none(), "{rule}");
    }
    for secret in [SECRET_WEBHOOK, FORBIDDEN_WEBHOOK, SHARED_WEBHOOK] {
        assert!(
            !rest.to_string().contains(secret),
            "{secret} leaked: {rest}"
        );
    }

    let tool = call_ai_tool(
        &f,
        f.writer_same_tenant,
        "list_alert_rules",
        json!({}),
        "ask",
    )
    .await;
    assert_eq!(tool["outcome"], json!("executed"), "{tool}");
    let tool_rules = tool["result"]["rules"].as_array().unwrap();
    let tool_ids: Vec<&str> = tool_rules.iter().filter_map(|r| r["id"].as_str()).collect();
    assert_eq!(tool_ids, vec![RULE_SHARED], "{tool}");
    for rule in tool_rules {
        assert_eq!(rule["targetHidden"], json!(true), "{rule}");
        assert!(rule.get("target").is_none(), "{rule}");
    }
    for secret in [SECRET_WEBHOOK, FORBIDDEN_WEBHOOK, SHARED_WEBHOOK] {
        assert!(
            !tool.to_string().contains(secret),
            "{secret} leaked: {tool}"
        );
    }

    // Owner and Platform Admin (`*:*`) receive every rule with its stored
    // targets on both surfaces.
    for privileged in [f.owner, f.admin] {
        let (status, rest) = request_json(&f, privileged, "GET", "/api/alerts", None).await;
        assert_eq!(status, StatusCode::OK, "{rest}");
        for secret in [SECRET_WEBHOOK, FORBIDDEN_WEBHOOK, SHARED_WEBHOOK] {
            assert!(
                rest.to_string().contains(secret),
                "{secret} missing: {rest}"
            );
        }
        for rule in rest["rules"].as_array().unwrap() {
            assert!(rule.get("targetHidden").is_none(), "{rule}");
        }

        let tool = call_ai_tool(&f, privileged, "list_alert_rules", json!({}), "ask").await;
        assert_eq!(tool["outcome"], json!("executed"), "{tool}");
        for secret in [SECRET_WEBHOOK, FORBIDDEN_WEBHOOK, SHARED_WEBHOOK] {
            assert!(
                tool.to_string().contains(secret),
                "{secret} missing: {tool}"
            );
        }
    }
}

#[tokio::test]
async fn forbidden_mart_rules_and_incidents_are_completely_hidden() {
    let f = fixture().await;
    // `SEC-109`: make `al_allowed` the narrowed user's own rule so the scope
    // has one allowed-table rule to show beside the forbidden-table one.
    {
        let mut rules = f.fake.rules.lock().unwrap();
        let allowed = rules.iter_mut().find(|r| r.id == RULE_ALLOWED).unwrap();
        allowed.owner_id = f.narrowed_writer.to_string();
    }

    // `GET /api/alerts`: the owned allowed rule and the shared chart rule, never
    // `al_forbidden` (another person's rule on a hidden mart) or its metadata.
    let (status, alerts) = request_json(&f, f.narrowed_writer, "GET", "/api/alerts", None).await;
    assert_eq!(status, StatusCode::OK, "{alerts}");
    let rule_ids: Vec<&str> = alerts["rules"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["id"].as_str())
        .collect();
    assert!(rule_ids.contains(&RULE_ALLOWED), "{alerts}");
    assert!(rule_ids.contains(&RULE_SHARED), "{alerts}");
    assert!(!rule_ids.contains(&RULE_FORBIDDEN), "{alerts}");
    assert!(!alerts.to_string().contains("mart_secret"), "{alerts}");

    // Assistant `list_alert_rules`: same rule set, never the forbidden one.
    let tool = call_ai_tool(&f, f.narrowed_writer, "list_alert_rules", json!({}), "ask").await;
    let tool_ids: Vec<&str> = tool["result"]["rules"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["id"].as_str())
        .collect();
    assert!(tool_ids.contains(&RULE_ALLOWED), "{tool}");
    assert!(tool_ids.contains(&RULE_SHARED), "{tool}");
    assert!(!tool_ids.contains(&RULE_FORBIDDEN), "{tool}");

    // `GET /api/overview/alerts`: omits both rule-backed and legacy incidents
    // on `serving.mart_secret`.
    let (status, overview) =
        request_json(&f, f.narrowed_writer, "GET", "/api/overview/alerts", None).await;
    assert_eq!(status, StatusCode::OK, "{overview}");
    let inc_ids: Vec<&str> = overview
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["id"].as_str())
        .collect();
    assert!(inc_ids.contains(&f.inc_allowed.as_str()), "{overview}");
    assert!(
        inc_ids.contains(&f.inc_legacy_allowed.as_str()),
        "{overview}"
    );
    assert!(!inc_ids.contains(&f.inc_forbidden.as_str()), "{overview}");
    assert!(
        !inc_ids.contains(&f.inc_legacy_forbidden.as_str()),
        "{overview}"
    );
    assert!(
        !overview.to_string().contains(FORBIDDEN_OBSERVED_VALUE),
        "{overview}"
    );

    // `GET /api/notifications`: `openAlerts` omits forbidden incidents too.
    let (status, notifs) =
        request_json(&f, f.narrowed_writer, "GET", "/api/notifications", None).await;
    assert_eq!(status, StatusCode::OK, "{notifs}");
    let open_ids: Vec<&str> = notifs["openAlerts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["id"].as_str())
        .collect();
    assert!(!open_ids.contains(&f.inc_forbidden.as_str()), "{notifs}");
    assert!(
        !open_ids.contains(&f.inc_legacy_forbidden.as_str()),
        "{notifs}"
    );
}

#[tokio::test]
async fn forbidden_mart_incident_and_rule_mutations_return_404() {
    let f = fixture().await;

    // Acknowledge / resolve / silence on forbidden incidents (both rule-backed
    // and legacy) return 404 and leave Postgres untouched.
    for hidden_inc in [&f.inc_forbidden, &f.inc_legacy_forbidden] {
        let (ack_s, _) = request_json(
            &f,
            f.narrowed_writer,
            "POST",
            &format!("/api/overview/alerts/{hidden_inc}/acknowledge"),
            None,
        )
        .await;
        assert_eq!(ack_s, StatusCode::NOT_FOUND, "ack {hidden_inc}");

        let (res_s, _) = request_json(
            &f,
            f.narrowed_writer,
            "POST",
            &format!("/api/overview/alerts/{hidden_inc}/resolve"),
            Some(json!({ "note": "should not work" })),
        )
        .await;
        assert_eq!(res_s, StatusCode::NOT_FOUND, "resolve {hidden_inc}");

        let (sil_s, _) = request_json(
            &f,
            f.narrowed_writer,
            "POST",
            &format!("/api/overview/alerts/{hidden_inc}/silence"),
            Some(json!({ "untilMinutes": 60 })),
        )
        .await;
        assert_eq!(sil_s, StatusCode::NOT_FOUND, "silence {hidden_inc}");

        let (db_status, silenced): (String, Option<OffsetDateTime>) =
            sqlx::query_as("SELECT status, silenced_until FROM alert_instance WHERE id = $1")
                .bind(hidden_inc)
                .fetch_one(&f.app.pool)
                .await
                .unwrap();
        assert_eq!(db_status, "open", "row {hidden_inc} must stay open");
        assert!(silenced.is_none(), "row {hidden_inc} must not be silenced");
    }

    // Deleting the forbidden rule returns 404 and writes nothing to ClickHouse.
    let before_writes = f
        .fake
        .statements()
        .into_iter()
        .filter(|s| s.contains("INSERT INTO console.alert_rule"))
        .count();
    let (del_s, _) = request_json(
        &f,
        f.narrowed_writer,
        "DELETE",
        &format!("/api/alerts?id={RULE_FORBIDDEN}"),
        None,
    )
    .await;
    assert_eq!(del_s, StatusCode::NOT_FOUND);
    let after_writes = f
        .fake
        .statements()
        .into_iter()
        .filter(|s| s.contains("INSERT INTO console.alert_rule"))
        .count();
    assert_eq!(before_writes, after_writes);
}

#[tokio::test]
async fn incident_detail_hides_observed_numbers_from_non_owners_and_shows_them_to_owner_and_admin()
{
    let f = fixture().await;

    // Non-owners (`alert:read` and non-owner `alert:write`) never receive the
    // observed numeric value in `GET /api/overview/alerts`.
    for non_owner in [f.reader_same_tenant, f.writer_same_tenant] {
        let (status, body) = request_json(&f, non_owner, "GET", "/api/overview/alerts", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            !body.to_string().contains(ALLOWED_OBSERVED_VALUE),
            "observed number leaked to non-owner: {body}"
        );
        let item = body
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == json!(f.inc_allowed))
            .expect("allowed incident must be present");
        let detail = item["detail"].as_str().unwrap();
        assert!(
            detail.contains("value hidden"),
            "expected redacted detail, got: {detail}"
        );
    }

    // Owner and Platform Admin (`*:*`) receive the real observed numeric value.
    for privileged in [f.owner, f.admin] {
        let (status, body) =
            request_json(&f, privileged, "GET", "/api/overview/alerts", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let item = body
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == json!(f.inc_allowed))
            .expect("allowed incident must be present");
        let detail = item["detail"].as_str().unwrap();
        assert!(
            detail.contains(ALLOWED_OBSERVED_VALUE),
            "owner/admin should see observed value, got: {detail}"
        );
    }

    // Mutation responses (`acknowledge` / `silence` / `resolve`) for a
    // non-owner `alert:write` user also redact the observed numeric value.
    let (ack_s, ack_body) = request_json(
        &f,
        f.writer_same_tenant,
        "POST",
        &format!("/api/overview/alerts/{}/acknowledge", f.inc_allowed),
        None,
    )
    .await;
    assert_eq!(ack_s, StatusCode::OK, "{ack_body}");
    assert!(
        !ack_body.to_string().contains(ALLOWED_OBSERVED_VALUE),
        "acknowledge response leaked observed value: {ack_body}"
    );

    let (sil_s, sil_body) = request_json(
        &f,
        f.writer_same_tenant,
        "POST",
        &format!("/api/overview/alerts/{}/silence", f.inc_allowed),
        Some(json!({ "untilMinutes": 30 })),
    )
    .await;
    assert_eq!(sil_s, StatusCode::OK, "{sil_body}");
    assert!(
        !sil_body.to_string().contains(ALLOWED_OBSERVED_VALUE),
        "silence response leaked observed value: {sil_body}"
    );

    let (res_s, res_body) = request_json(
        &f,
        f.writer_same_tenant,
        "POST",
        &format!("/api/overview/alerts/{}/resolve", f.inc_allowed),
        Some(json!({ "note": "triaged" })),
    )
    .await;
    assert_eq!(res_s, StatusCode::OK, "{res_body}");
    assert!(
        !res_body.to_string().contains(ALLOWED_OBSERVED_VALUE),
        "resolve response leaked observed value: {res_body}"
    );
}

/// `SEC-109` (`LH-EXTRA-12`): another person's mart rule cannot be updated or
/// deleted by id — by REST or the assistant — even by an `alert:write` holder
/// whose table reach covers the mart; it answers as unknown (404) with no
/// write and no way to take the rule over.
#[tokio::test]
async fn another_persons_mart_rule_cannot_be_changed_by_id_rest_or_assistant() {
    let f = fixture().await;

    let update = json!({
        "id": RULE_ALLOWED,
        "name": "Hijacked",
        "type": "alert",
        "mart": "mart_allowed",
        "measure": "revenue",
        "agg": "sum",
        "op": ">",
        "threshold": 1,
        "channel": "webhook",
        "target": NEW_WRITER_WEBHOOK,
        "enabled": true,
    });
    let (status, body) =
        request_json(&f, f.writer_same_tenant, "PUT", "/api/alerts", Some(update)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], json!("alert rule not found."), "{body}");

    let (status, body) = request_json(
        &f,
        f.writer_same_tenant,
        "DELETE",
        &format!("/api/alerts?id={RULE_ALLOWED}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], json!("alert rule not found."), "{body}");

    let tool = call_ai_tool(
        &f,
        f.writer_same_tenant,
        "update_alert_rule",
        json!({
            "id": RULE_ALLOWED,
            "name": "Hijacked by assistant",
            "type": "alert",
            "mart": "mart_allowed",
            "measure": "revenue",
            "agg": "sum",
            "op": ">",
            "threshold": 1,
            "channel": "webhook",
            "target": NEW_WRITER_WEBHOOK,
            "enabled": true,
            "confirmed": true,
        }),
        "build",
    )
    .await;
    assert_eq!(tool["outcome"], json!("failed"), "{tool}");
    assert_eq!(
        tool["result"]["error"],
        json!("alert rule not found."),
        "{tool}"
    );

    let rules = f.fake.rules.lock().unwrap();
    let stored = rules.iter().find(|r| r.id == RULE_ALLOWED).unwrap();
    assert_eq!(stored.name, "Revenue Spike", "nothing was rewritten");
    assert_eq!(stored.target, SECRET_WEBHOOK, "ownership and target stayed");
    assert_eq!(stored.owner_id, f.owner.to_string());
}

#[tokio::test]
async fn non_owner_test_run_refused_on_rest_and_assistant_without_reading_mart() {
    let f = fixture().await;

    // `SEC-109`: the non-owner writer sees the shared chart rule but still
    // may not test-run it (`SEC-91` owner-only), on REST and assistant alike.
    let (status, rest_err) = request_json(
        &f,
        f.writer_same_tenant,
        "POST",
        &format!("/api/alerts/test?id={RULE_SHARED}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{rest_err}");

    let tool_err = call_ai_tool(
        &f,
        f.writer_same_tenant,
        "run_alert_rule",
        json!({ "id": RULE_SHARED, "confirmed": true }),
        "build",
    )
    .await;
    assert_eq!(tool_err["outcome"], json!("failed"), "{tool_err}");
    assert!(
        tool_err["result"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("Only the rule owner or a platform administrator")),
        "{tool_err}"
    );

    assert!(
        !f.fake
            .statements()
            .iter()
            .any(|sql| sql.contains("FROM serving.")),
        "refused test-run must never read the mart"
    );

    // Owner and Platform Admin (`*:*`) succeed and observe the value.
    for privileged in [f.owner, f.admin] {
        let (ok_s, ok_body) = request_json(
            &f,
            privileged,
            "POST",
            &format!("/api/alerts/test?id={RULE_ALLOWED}"),
            None,
        )
        .await;
        assert_eq!(ok_s, StatusCode::OK, "{ok_body}");
        assert_eq!(ok_body["results"][0]["value"].as_f64(), Some(999.0));
    }
}

#[tokio::test]
async fn unreachable_tenant_rules_and_incidents_are_hidden_and_refused() {
    let f = fixture().await;

    let (status, rules) = request_json(&f, f.other_tenant_writer, "GET", "/api/alerts", None).await;
    assert_eq!(status, StatusCode::OK, "{rules}");
    assert_eq!(rules["rules"], json!([]), "{rules}");

    let tool = call_ai_tool(
        &f,
        f.other_tenant_writer,
        "list_alert_rules",
        json!({}),
        "ask",
    )
    .await;
    assert_eq!(tool["result"]["rules"], json!([]), "{tool}");

    let (status, overview) = request_json(
        &f,
        f.other_tenant_writer,
        "GET",
        "/api/overview/alerts",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{overview}");
    assert_eq!(overview, json!([]), "{overview}");

    let (status, notifs) =
        request_json(&f, f.other_tenant_writer, "GET", "/api/notifications", None).await;
    assert_eq!(status, StatusCode::OK, "{notifs}");
    assert_eq!(notifs["openAlerts"], json!([]), "{notifs}");

    let (test_s, _) = request_json(
        &f,
        f.other_tenant_writer,
        "POST",
        &format!("/api/alerts/test?id={RULE_ALLOWED}"),
        None,
    )
    .await;
    assert_eq!(test_s, StatusCode::NOT_FOUND);
    assert!(
        !f.fake
            .statements()
            .iter()
            .any(|sql| sql.contains("FROM serving.")),
        "unreachable tenant test-run must never read the mart"
    );

    let (ack_s, _) = request_json(
        &f,
        f.other_tenant_writer,
        "POST",
        &format!("/api/overview/alerts/{}/acknowledge", f.inc_allowed),
        None,
    )
    .await;
    assert_eq!(ack_s, StatusCode::NOT_FOUND);
    let db_status: String = sqlx::query_scalar("SELECT status FROM alert_instance WHERE id = $1")
        .bind(&f.inc_allowed)
        .fetch_one(&f.app.pool)
        .await
        .unwrap();
    assert_eq!(db_status, "open");
}

#[tokio::test]
async fn editing_shared_chart_rule_with_hidden_target_preserves_target_and_owner_while_replacing_target_rebinds_owner()
 {
    let f = fixture().await;

    // 1. Non-owner `alert:write` edits the shared chart rule's name while
    // leaving `target` blank -> stored target AND owner are preserved, and the
    // response does not leak the secret webhook URL (`SEC-91` + `SEC-109`).
    let (status, body) = request_json(
        &f,
        f.writer_same_tenant,
        "PUT",
        "/api/alerts",
        Some(json!({
            "id": RULE_SHARED,
            "name": "Shared KPI alert Renamed",
            "type": "alert",
            "chart": SHARED_CHART,
            "condition": "above",
            "threshold": 15,
            "channel": "webhook",
            "target": "",
            "enabled": true,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rule"]["targetHidden"], json!(true), "{body}");
    assert!(body["rule"].get("target").is_none(), "{body}");
    assert!(!body.to_string().contains(SHARED_WEBHOOK), "{body}");

    // Verify what was actually stored in ClickHouse.
    {
        let rules = f.fake.rules.lock().unwrap();
        let stored = rules.iter().find(|r| r.id == RULE_SHARED).unwrap();
        assert_eq!(stored.name, "Shared KPI alert Renamed");
        assert_eq!(stored.target, SHARED_WEBHOOK);
        assert_eq!(
            stored.owner_id,
            f.owner.to_string(),
            "preserving a hidden target must keep the existing owner so the editor cannot read back the secret target"
        );
    }

    // Follow-up GET as the editor STILL hides the target (no 1-request
    // ownership-hijack exfiltration).
    let (list_s, list_body) =
        request_json(&f, f.writer_same_tenant, "GET", "/api/alerts", None).await;
    assert_eq!(list_s, StatusCode::OK, "{list_body}");
    assert!(
        !list_body.to_string().contains(SHARED_WEBHOOK),
        "{list_body}"
    );

    // 2. Non-owner `alert:write` replaces the target with a new URL -> target
    // is updated and ownership rebinds to the editor (`BI-39` D2).
    let (status, body) = request_json(
        &f,
        f.writer_same_tenant,
        "PUT",
        "/api/alerts",
        Some(json!({
            "id": RULE_SHARED,
            "name": "Shared KPI alert Rebound",
            "type": "alert",
            "chart": SHARED_CHART,
            "condition": "above",
            "threshold": 20,
            "channel": "webhook",
            "target": NEW_WRITER_WEBHOOK,
            "enabled": true,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rule"]["target"], json!(NEW_WRITER_WEBHOOK), "{body}");
    assert!(body["rule"].get("targetHidden").is_none(), "{body}");

    let rules = f.fake.rules.lock().unwrap();
    let stored = rules.iter().find(|r| r.id == RULE_SHARED).unwrap();
    assert_eq!(stored.target, NEW_WRITER_WEBHOOK);
    assert_eq!(stored.owner_id, f.writer_same_tenant.to_string());
}
