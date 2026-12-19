//! The scheduled-report routes over the real router (`RPT-1` T4, plan D7 and
//! D8): who may subscribe, the recipient rules, who may change what, "Send now"
//! recording a delivery, the recipient picker and the administrator's list of
//! outside domains.
//!
//! Real per-test Postgres; `ClickHouse` is a `wiremock` stand-in with one board
//! and one data chart.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::{
    TestApp, create_principal_with_permissions, session_cookie_for_user, spin_up_with_state,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

const BOARD: &str = "b_rpt";

/// The seeded tenants (`0002_seed_identity.sql`).
const MERIDIAN_GROUP: Uuid = Uuid::from_u128(0x11111111_1111_4111_8111_000000000001);
const MERIDIAN_RETAIL: Uuid = Uuid::from_u128(0x11111111_1111_4111_8111_000000000002);

struct FakeCh;

impl Respond for FakeCh {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let sql = String::from_utf8_lossy(&request.body).into_owned();
        let rows = |data: Vec<Value>| {
            let n = data.len();
            ResponseTemplate::new(200).set_body_json(json!({ "meta": [], "data": data, "rows": n }))
        };
        if sql.contains("JSONCompactEachRowWithNamesAndTypes") {
            return ResponseTemplate::new(200).set_body_string(
                "[\"region\",\"email\"]\n[\"String\",\"String\"]\n[\"north\",\"a@x\"]\n",
            );
        }
        if sql.contains("FROM console.bi_chart") {
            let spec = json!({
                "id": "c_bar", "title": "Visits", "kind": "bar", "mart": "mart_x",
                "sql": "SELECT stored", "x": "region", "y": "email"
            });
            let def = json!({
                "title": "Visits", "mart": "mart_x", "kind": "bar",
                "dimension": "region", "measures": ["email"]
            });
            let text = json!({
                "id": "c_text", "title": "Note", "kind": "text", "mart": "", "sql": "", "x": "", "y": ""
            });
            return rows(vec![
                json!({
                    "id": "c_bar", "board": BOARD, "created_by": "ui",
                    "created_at": "2026-01-01 00:00:00",
                    "spec_json": json!({ "spec": spec, "def": def, "hasYear": false }).to_string(),
                }),
                json!({
                    "id": "c_text", "board": BOARD, "created_by": "ui",
                    "created_at": "2026-01-01 00:00:00",
                    "spec_json": json!({ "spec": text, "def": {"kind": "text", "text": "hi"}, "hasYear": false }).to_string(),
                }),
            ]);
        }
        if sql.contains("FROM console.bi_board") {
            // GOV-17 review R4: a narrowed viewer carries the dependency
            // deny-list; honour it like a real engine so a hidden board reads as
            // missing. No narrowing in the other tests means no deny-list.
            if sql.contains(&format!("NOT IN ('{BOARD}')")) {
                return rows(vec![]);
            }
            if sql.contains("AND id=") && !sql.contains(&format!("AND id='{BOARD}'")) {
                return rows(vec![]);
            }
            return rows(vec![json!({
                "id": BOARD, "name": "Sales", "description": "", "created_by": "t",
                "layout_json": "", "filters_json": "", "public_token": "", "embed_enabled": "0",
                "folder_id": "", "created_at": "2026-10-10 00:00:00", "owner_id": "",
                "embed_revoked_before": "0", "embed_revoked_jti_json": "[]",
                "embed_origins_json": "[]"
            })]);
        }
        if sql.contains("system.time_zones") {
            return rows(vec![json!({ "n": 1 })]);
        }
        if sql.contains("system.columns") {
            return rows(vec![]);
        }
        ResponseTemplate::new(200).set_body_string("Ok.\n")
    }
}

struct F {
    app: TestApp,
    /// The state the router was built from, so a test can drive the runner
    /// (`RPT-1`'s `tick`) the way the scheduler does.
    state: lakehouse_api::state::AppState,
    owner: Uuid,
    owner_cookie: String,
    _ch: MockServer,
}

async fn fixture(extra_env: &[(&str, &str)]) -> F {
    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(FakeCh)
        .mount(&ch)
        .await;
    let mut env: HashMap<String, String> = HashMap::from([
        ("CH_URL".to_owned(), ch.uri()),
        ("GOTENBERG_URL".to_owned(), "http://127.0.0.1:1".to_owned()),
        (
            "CONSOLE_INTERNAL_URL".to_owned(),
            "http://console.test:3000".to_owned(),
        ),
        (
            "RENDER_TOKEN_SECRET".to_owned(),
            "test-render-secret-not-real".to_owned(),
        ),
    ]);
    for (k, v) in extra_env {
        env.insert((*k).to_owned(), (*v).to_owned());
    }
    let (app, state) = spin_up_with_state(&env, |_| {}).await;
    let owner = create_principal_with_permissions(&app.pool, "dashboard:read").await;
    let owner_cookie = session_cookie_for_user(&app.pool, owner).await;
    F {
        app,
        state,
        owner,
        owner_cookie,
        _ch: ch,
    }
}

async fn call(
    f: &F,
    verb: &str,
    uri: &str,
    cookie: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let resp = f
        .app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method(verb)
                .uri(uri)
                .header("cookie", cookie)
                .header("content-type", "application/json")
                .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn allow_domain(pool: &PgPool, domain: &str) {
    sqlx::query(
        "INSERT INTO reporting_settings (singleton, time_zone, week_start, report_allowed_domains) \
         VALUES (TRUE, 'UTC', 'monday', ARRAY[$1]) \
         ON CONFLICT (singleton) DO UPDATE SET report_allowed_domains = ARRAY[$1]",
    )
    .bind(domain)
    .execute(pool)
    .await
    .unwrap();
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "every caller passes a fresh json! literal; a reference would only add `&` noise"
)]
fn body(recipients: Value) -> Value {
    json!({
        "board": BOARD,
        "schedule": { "kind": "weekly", "weekday": 1, "hour": 8 },
        "timeZone": "Asia/Jakarta",
        "attachments": { "charts": [{ "chart": "c_bar", "format": "xlsx" }] },
        "filters": [{ "column": "region", "values": ["Bali"] }],
        "skipWhenEmpty": true,
        "recipients": recipients,
    })
}

async fn user_id(pool: &PgPool, name: &str, status: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO app_user (id, name, username, email, status) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(name)
    .bind(name.to_lowercase().replace(' ', "."))
    .bind(format!(
        "{}@company.example",
        name.to_lowercase().replace(' ', ".")
    ))
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
    id
}

const SUBS: &str = "/api/reports/subscriptions";

/// Narrow every role of `user` to exactly `grants` (GOV-17 R4 before/after
/// grant-change control). `*:*` roles are never minted here (GOV-7 D4).
async fn narrow(pool: &PgPool, user: Uuid, grants: &[(&str, &str)]) {
    let roles: Vec<Uuid> =
        sqlx::query_scalar("SELECT role_id FROM app_user_role WHERE user_id = $1")
            .bind(user)
            .fetch_all(pool)
            .await
            .unwrap();
    assert!(!roles.is_empty(), "the user must hold a role to narrow");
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

/// GOV-17 review R4: by-id report metadata and history are gated on the
/// caller's CURRENT table grants, not just subscription ownership. The board's
/// tile reads `serving.mart_x` (the fixture's `FakeCh`), so narrowing the owner
/// away from it after creation makes the known id read as an unknown report.
#[tokio::test]
async fn a_report_owner_whose_role_was_narrowed_after_creation_cannot_read_its_metadata() {
    let f = fixture(&[]).await;
    let colleague = user_id(&f.app.pool, "Colleague", "active").await;
    let (status, made) = call(
        &f,
        "POST",
        SUBS,
        &f.owner_cookie,
        Some(body(json!([{ "userId": colleague.to_string() }]))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let id = made["id"].as_str().unwrap().to_owned();

    let (status, before) = call(&f, "GET", &format!("{SUBS}/{id}"), &f.owner_cookie, None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "readable before the grant change: {before}"
    );

    narrow(&f.app.pool, f.owner, &[("serving", "other_mart")]).await;

    let (status, after) = call(&f, "GET", &format!("{SUBS}/{id}"), &f.owner_cookie, None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "hidden after the grant change: {after}"
    );
    let text = after.to_string();
    assert!(!text.contains(BOARD), "no board id: {text}");
    assert!(!text.contains("mart_x"), "no dependent table name: {text}");

    let (unknown_status, unknown) = call(
        &f,
        "GET",
        &format!("{SUBS}/{}", Uuid::new_v4()),
        &f.owner_cookie,
        None,
    )
    .await;
    assert_eq!(unknown_status, StatusCode::NOT_FOUND);
    assert_eq!(after, unknown, "a hidden report is the unknown report");

    // GOV-17 review R8: a non-owner cannot use the ownership error to confirm
    // that a report exists on a dashboard their table grants hide.
    let outsider = create_principal_with_permissions(&f.app.pool, "dashboard:read").await;
    let outsider_cookie = session_cookie_for_user(&f.app.pool, outsider).await;
    let (visible_status, _) =
        call(&f, "GET", &format!("{SUBS}/{id}"), &outsider_cookie, None).await;
    assert_eq!(visible_status, StatusCode::FORBIDDEN);
    narrow(&f.app.pool, outsider, &[("serving", "other_mart")]).await;
    let (hidden_status, hidden_body) =
        call(&f, "GET", &format!("{SUBS}/{id}"), &outsider_cookie, None).await;
    assert_eq!(hidden_status, StatusCode::NOT_FOUND);
    assert_eq!(hidden_body, unknown);

    // An administrator whose OWN grants are unrestricted keeps legitimate
    // management of the report; the narrowed owner's grants are not borrowed.
    let admin =
        create_principal_with_permissions(&f.app.pool, "dashboard:read, settings:write").await;
    let admin_cookie = session_cookie_for_user(&f.app.pool, admin).await;
    let (status, body) = call(&f, "GET", &format!("{SUBS}/{id}"), &admin_cookie, None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a fully-granted admin keeps access: {body}"
    );
}

#[tokio::test]
async fn a_viewer_who_may_download_subscribes_and_sees_it_listed_with_the_email_and_pdf_flags() {
    let f = fixture(&[]).await;
    let colleague = user_id(&f.app.pool, "Colleague", "active").await;
    let (status, made) = call(
        &f,
        "POST",
        SUBS,
        &f.owner_cookie,
        Some(body(json!([{ "userId": colleague.to_string() }]))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    assert_eq!(made["ownerId"], json!(f.owner));
    assert_eq!(
        made["schedule"],
        json!({ "kind": "weekly", "weekday": 1, "hour": 8, "minute": 0 })
    );
    assert_eq!(made["paused"], json!(false));
    assert_eq!(made["recipients"][0]["name"], "Colleague");

    let (status, list) = call(
        &f,
        "GET",
        &format!("{SUBS}?board={BOARD}"),
        &f.owner_cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(list["items"][0]["canEdit"], json!(true));
    assert_eq!(
        list["emailSetUp"],
        json!(false),
        "no SMTP_HOST in this fixture"
    );
    assert_eq!(list["pdfSupported"], json!(true));
}

#[tokio::test]
async fn creating_needs_the_download_right_and_a_dashboard_the_person_can_see() {
    let f = fixture(&[]).await;
    let colleague = user_id(&f.app.pool, "Colleague", "active").await;
    let recipients = json!([{ "userId": colleague.to_string() }]);

    // A role switched off from downloading may not subscribe.
    let role: String = sqlx::query_scalar(
        "SELECT r.name FROM role r JOIN app_user_role ur ON ur.role_id = r.id WHERE ur.user_id = $1",
    )
    .bind(f.owner)
    .fetch_one(&f.app.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO reporting_settings (singleton, time_zone, week_start, download_denied_roles) \
         VALUES (TRUE, 'UTC', 'monday', ARRAY[$1])",
    )
    .bind(&role)
    .execute(&f.app.pool)
    .await
    .unwrap();
    let (status, _) = call(
        &f,
        "POST",
        SUBS,
        &f.owner_cookie,
        Some(body(recipients.clone())),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    sqlx::query("UPDATE reporting_settings SET download_denied_roles = '{}'")
        .execute(&f.app.pool)
        .await
        .unwrap();

    // A dashboard that does not exist.
    let mut missing = body(recipients.clone());
    missing["board"] = json!("b_nope");
    let (status, _) = call(&f, "POST", SUBS, &f.owner_cookie, Some(missing)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Somebody without dashboard:read is stopped at the gate; no cookie too.
    let nobody = create_principal_with_permissions(&f.app.pool, "query:read").await;
    let cookie = session_cookie_for_user(&f.app.pool, nobody).await;
    let (status, _) = call(&f, "POST", SUBS, &cookie, Some(body(recipients.clone()))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(&f, "POST", SUBS, "", Some(body(recipients))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn outside_addresses_need_a_listed_domain_and_the_recipient_rules_hold() {
    let f = fixture(&[]).await;
    let colleague = user_id(&f.app.pool, "Colleague", "active").await;
    let gone = user_id(&f.app.pool, "Gone Person", "inactive").await;
    let post = |recipients: Value| {
        let cookie = f.owner_cookie.clone();
        let f = &f;
        async move { call(f, "POST", SUBS, &cookie, Some(body(recipients))).await }
    };

    // No domain is listed at first: no report leaves the company.
    let (status, err) = post(json!([{ "email": "press@partner.example" }])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let text = err.to_string();
    assert!(text.contains("has not allowed"), "{text}");
    assert!(
        !text.contains("partner.example"),
        "the address is never echoed: {text}"
    );

    allow_domain(&f.app.pool, "partner.example").await;
    let (status, made) = post(json!([{ "email": "Press@Partner.Example" }])).await;
    assert_eq!(status, StatusCode::OK, "{made}");
    assert_eq!(made["recipients"][0]["email"], "press@partner.example");
    // A subdomain is another domain.
    let (status, _) = post(json!([{ "email": "a@sub.partner.example" }])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Not an address, both fields, nobody, an inactive user, an unknown user.
    for bad in [
        json!([{ "email": "not-an-address" }]),
        json!([{ "email": "a@partner.example", "userId": colleague.to_string() }]),
        json!([]),
        json!([{ "userId": gone.to_string() }]),
        json!([{ "userId": Uuid::new_v4().to_string() }]),
        json!([{ "userId": "nope" }]),
    ] {
        let (status, err) = post(bad.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} {err}");
    }

    // 50 recipients are fine; 51 are refused.
    let fifty: Vec<Value> = (0..50)
        .map(|i| json!({ "email": format!("p{i}@partner.example") }))
        .collect();
    let (status, err) = post(Value::Array(fifty.clone())).await;
    assert_eq!(status, StatusCode::OK, "{err}");
    let mut fifty_one = fifty;
    fifty_one.push(json!({ "email": "extra@partner.example" }));
    let (status, err) = post(Value::Array(fifty_one)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(err.to_string().contains("at most 50"));
}

#[tokio::test]
async fn the_attachments_schedule_and_values_are_checked() {
    let f = fixture(&[]).await;
    let colleague = user_id(&f.app.pool, "Colleague", "active").await;
    let ok_recipients = json!([{ "userId": colleague.to_string() }]);
    let mutate = |edit: &dyn Fn(&mut Value)| {
        let mut b = body(ok_recipients.clone());
        edit(&mut b);
        b
    };
    for (what, b) in [
        (
            "a chart that is not on the board",
            mutate(&|b| b["attachments"]["charts"][0]["chart"] = json!("c_other")),
        ),
        (
            "a text tile",
            mutate(&|b| b["attachments"]["charts"][0]["chart"] = json!("c_text")),
        ),
        (
            "nothing attached",
            mutate(&|b| b["attachments"] = json!({ "charts": [] })),
        ),
        (
            "a bad format",
            mutate(&|b| b["attachments"]["charts"][0]["format"] = json!("pdf")),
        ),
        (
            "an unknown zone",
            mutate(&|b| b["timeZone"] = json!("Mars/Olympus")),
        ),
        (
            "day 29",
            mutate(&|b| b["schedule"] = json!({ "kind": "monthly", "monthDay": 29, "hour": 1 })),
        ),
        (
            "a filter that is not a list",
            mutate(&|b| b["filters"] = json!({ "a": 1 })),
        ),
        ("a bad grain", mutate(&|b| b["grain"] = json!("decade"))),
        (
            "an unknown field",
            mutate(&|b| b["owner"] = json!("someone")),
        ),
    ] {
        let (status, err) = call(&f, "POST", SUBS, &f.owner_cookie, Some(b)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{what}: {err}");
    }
    // The built-in schedule kinds all save.
    for schedule in [
        json!({ "kind": "hourly", "minute": 5 }),
        json!({ "kind": "daily", "hour": 7, "minute": 30 }),
        json!({ "kind": "monthly", "monthDay": "last", "hour": 9 }),
    ] {
        let (status, err) = call(
            &f,
            "POST",
            SUBS,
            &f.owner_cookie,
            Some(mutate(&|b| b["schedule"] = schedule.clone())),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{schedule}: {err}");
    }
}

#[tokio::test]
async fn without_the_pdf_service_a_pdf_is_refused_and_a_chart_file_is_not() {
    let f = fixture(&[("GOTENBERG_URL", "")]).await;
    let colleague = user_id(&f.app.pool, "Colleague", "active").await;
    let mut with_pdf = body(json!([{ "userId": colleague.to_string() }]));
    with_pdf["attachments"]["pdf"] = json!({ "paper": "a4", "orientation": "portrait" });
    let (status, err) = call(&f, "POST", SUBS, &f.owner_cookie, Some(with_pdf)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(err.to_string().contains("PDF service is not set up"));
    let (status, _) = call(
        &f,
        "POST",
        SUBS,
        &f.owner_cookie,
        Some(body(json!([{ "userId": colleague.to_string() }]))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn only_the_owner_or_an_administrator_changes_pauses_sends_or_deletes() {
    let f = fixture(&[]).await;
    let colleague = user_id(&f.app.pool, "Colleague", "active").await;
    let recipients = json!([{ "userId": colleague.to_string() }]);
    let (_, made) = call(
        &f,
        "POST",
        SUBS,
        &f.owner_cookie,
        Some(body(recipients.clone())),
    )
    .await;
    let id = made["id"].as_str().unwrap().to_owned();
    let one = format!("{SUBS}/{id}");

    let stranger = create_principal_with_permissions(&f.app.pool, "dashboard:read").await;
    let stranger_cookie = session_cookie_for_user(&f.app.pool, stranger).await;
    let admin =
        create_principal_with_permissions(&f.app.pool, "dashboard:read, settings:write").await;
    let admin_cookie = session_cookie_for_user(&f.app.pool, admin).await;

    // A stranger sees none of it and can do none of it.
    let (_, list) = call(
        &f,
        "GET",
        &format!("{SUBS}?board={BOARD}"),
        &stranger_cookie,
        None,
    )
    .await;
    assert!(
        list["items"].as_array().unwrap().is_empty(),
        "{:?}",
        list["items"]
    );
    for (verb, uri, b) in [
        ("GET", one.clone(), None),
        ("PUT", one.clone(), Some(body(recipients.clone()))),
        ("DELETE", one.clone(), None),
        ("POST", format!("{one}/send"), None),
        ("GET", format!("{one}/deliveries"), None),
    ] {
        let (status, _) = call(&f, verb, &uri, &stranger_cookie, b).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{verb} {uri}");
    }

    // An administrator sees it listed, changes it, pauses and resumes it.
    let (_, list) = call(
        &f,
        "GET",
        &format!("{SUBS}?board={BOARD}"),
        &admin_cookie,
        None,
    )
    .await;
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    // R5: an administrator who is not the owner pauses; the owner edits.
    let (status, got) = call(
        &f,
        "PUT",
        &one,
        &admin_cookie,
        Some(json!({ "paused": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["paused"], json!(true));
    assert_eq!(got["ownerId"], json!(f.owner), "the owner never changes");
    let mut edited = body(recipients.clone());
    edited["schedule"] = json!({ "kind": "daily", "hour": 6 });
    edited["paused"] = json!(false);
    let (status, got) = call(&f, "PUT", &one, &f.owner_cookie, Some(edited)).await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["schedule"]["kind"], "daily");
    assert_eq!(got["paused"], json!(false));
    assert!(got["pausedReason"].is_null());

    // Another dashboard is a new subscription, not an edit.
    let mut moved = body(recipients);
    moved["board"] = json!("b_elsewhere");
    let (status, _) = call(&f, "PUT", &one, &f.owner_cookie, Some(moved)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = call(&f, "DELETE", &one, &f.owner_cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(&f, "GET", &one, &f.owner_cookie, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn send_now_records_a_delivery_and_says_why_when_it_cannot_send() {
    let f = fixture(&[]).await;
    let colleague = user_id(&f.app.pool, "Colleague", "active").await;
    let (_, made) = call(
        &f,
        "POST",
        SUBS,
        &f.owner_cookie,
        Some(body(json!([{ "userId": colleague.to_string() }]))),
    )
    .await;
    let one = format!("{SUBS}/{}", made["id"].as_str().unwrap());

    // No SMTP_HOST: an honest failure, recorded as a manual send.
    let (status, delivery) = call(&f, "POST", &format!("{one}/send"), &f.owner_cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{delivery}");
    assert_eq!(delivery["status"], "failed");
    assert_eq!(delivery["origin"], "manual");
    assert_eq!(
        delivery["reason"],
        "Email is not set up on this deployment."
    );
    let (_, history) = call(
        &f,
        "GET",
        &format!("{one}/deliveries"),
        &f.owner_cookie,
        None,
    )
    .await;
    assert_eq!(history["items"].as_array().unwrap().len(), 1);
    let (_, list) = call(
        &f,
        "GET",
        &format!("{SUBS}?board={BOARD}"),
        &f.owner_cookie,
        None,
    )
    .await;
    assert_eq!(list["items"][0]["lastDelivery"]["status"], "failed");
    assert_eq!(
        list["items"][0]["consecutiveFailures"],
        json!(0),
        "send now is not counted"
    );
}

/// `BI-35`: a second "Send now" on the same subscription inside the interval is
/// refused with 429 and a `Retry-After`, another subscription is not held back,
/// and the first press recorded one delivery only.
#[tokio::test]
async fn a_second_send_now_inside_the_interval_is_refused_with_a_retry_after() {
    let f = fixture(&[]).await;
    let colleague = user_id(&f.app.pool, "Colleague", "active").await;
    let recipients = json!([{ "userId": colleague.to_string() }]);
    let mut ids = Vec::new();
    for _ in 0..2 {
        let (_, made) = call(
            &f,
            "POST",
            SUBS,
            &f.owner_cookie,
            Some(body(recipients.clone())),
        )
        .await;
        ids.push(format!("{SUBS}/{}", made["id"].as_str().unwrap()));
    }
    let (status, first) = call(
        &f,
        "POST",
        &format!("{}/send", ids[0]),
        &f.owner_cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");

    let resp = f
        .app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("{}/send", ids[0]))
                .header("cookie", &f.owner_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let wait: u64 = resp
        .headers()
        .get("retry-after")
        .expect("a Retry-After header")
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=61).contains(&wait), "{wait}");

    let (_, history) = call(
        &f,
        "GET",
        &format!("{}/deliveries", ids[0]),
        &f.owner_cookie,
        None,
    )
    .await;
    assert_eq!(history["items"].as_array().unwrap().len(), 1);
    let (status, other) = call(
        &f,
        "POST",
        &format!("{}/send", ids[1]),
        &f.owner_cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{other}");
}

#[tokio::test]
async fn send_now_to_an_unreachable_mail_server_gives_the_fixed_reason_only() {
    // Nothing listens on this port; the driver's error must not reach the record.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let f = fixture(&[("SMTP_HOST", "127.0.0.1"), ("SMTP_PORT", &port.to_string())]).await;
    // No PDF and no skip-when-empty, so the run reaches the mail step.
    // RPT-1 review fix (SHOULD-FIX) R8: a recipient must still be able to view
    // dashboards, so this colleague holds a role that can.
    let colleague = create_principal_with_permissions(&f.app.pool, "dashboard:read").await;
    let mut not_skipping = body(json!([{ "userId": colleague.to_string() }]));
    not_skipping["skipWhenEmpty"] = json!(false);
    let (_, made) = call(&f, "POST", SUBS, &f.owner_cookie, Some(not_skipping)).await;
    let one = format!("{SUBS}/{}", made["id"].as_str().unwrap());
    let (_, delivery) = call(&f, "POST", &format!("{one}/send"), &f.owner_cookie, None).await;
    assert_eq!(delivery["status"], "failed", "{delivery}");
    let reason = delivery["reason"].as_str().unwrap();
    assert_eq!(
        reason,
        "The email was not sent: the mail server could not be reached."
    );
    assert!(!reason.contains("127.0.0.1"));
}

#[tokio::test]
async fn the_recipient_picker_lists_only_active_people_at_most_twenty_with_name_and_address() {
    let f = fixture(&[]).await;
    for i in 0..25 {
        user_id(&f.app.pool, &format!("Teammate {i:02}"), "active").await;
    }
    user_id(&f.app.pool, "Teammate Gone", "inactive").await;
    let (status, all) = call(
        &f,
        "GET",
        "/api/reports/recipients?q=teammate",
        &f.owner_cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = all["items"].as_array().unwrap();
    assert_eq!(items.len(), 20);
    assert!(
        items
            .iter()
            .all(|i| i["name"].as_str().unwrap().starts_with("Teammate "))
    );
    assert!(items.iter().all(|i| i["name"] != "Teammate Gone"));
    let mut keys: Vec<&String> = items[0].as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["email", "id", "name"], "no roles, tenants or status");
    let (_, one) = call(
        &f,
        "GET",
        "/api/reports/recipients?q=Teammate%2007",
        &f.owner_cookie,
        None,
    )
    .await;
    assert_eq!(one["items"].as_array().unwrap().len(), 1);
    // The search is literal: a percent sign matches nothing.
    let (_, none) = call(
        &f,
        "GET",
        "/api/reports/recipients?q=%25",
        &f.owner_cookie,
        None,
    )
    .await;
    assert!(
        none["items"].as_array().unwrap().is_empty(),
        "{:?}",
        none["items"]
    );
    // Somebody who may not download cannot browse people.
    let nobody = create_principal_with_permissions(&f.app.pool, "query:read").await;
    let cookie = session_cookie_for_user(&f.app.pool, nobody).await;
    let (status, _) = call(&f, "GET", "/api/reports/recipients?q=a", &cookie, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// `PR #204` review (SHOULD-FIX) 1: the picker is scoped to the caller's
/// tenants, and a recipient who shares no tenant with the owner is refused
/// when the subscription is saved.
#[tokio::test]
async fn a_recipient_outside_the_callers_tenants_is_not_listed_and_is_refused_at_save() {
    let f = fixture(&[]).await;
    let insider = user_id(&f.app.pool, "Insider", "active").await;
    let outsider = user_id(&f.app.pool, "Outsider", "active").await;
    for (person, tenant) in [
        (f.owner, MERIDIAN_GROUP),
        (insider, MERIDIAN_GROUP),
        (outsider, MERIDIAN_RETAIL),
    ] {
        sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
            .bind(person)
            .bind(tenant)
            .execute(&f.app.pool)
            .await
            .unwrap();
    }

    let (status, listed) = call(
        &f,
        "GET",
        "/api/reports/recipients?q=insider",
        &f.owner_cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let names: Vec<&str> = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["Insider"], "only the caller's own tenant");
    let (_, others) = call(
        &f,
        "GET",
        "/api/reports/recipients?q=outsider",
        &f.owner_cookie,
        None,
    )
    .await;
    assert!(
        others["items"].as_array().unwrap().is_empty(),
        "a person in another tenant is not listed"
    );

    // Saving with that person as a recipient is refused.
    let (status, err) = call(
        &f,
        "POST",
        SUBS,
        &f.owner_cookie,
        Some(body(json!([{ "userId": outsider.to_string() }]))),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
    assert_eq!(
        err["error"].as_str(),
        Some("Every console recipient must be in one of your tenants.")
    );

    // A person who shares a tenant with the owner is accepted.
    let (status, made) = call(
        &f,
        "POST",
        SUBS,
        &f.owner_cookie,
        Some(body(json!([{ "userId": insider.to_string() }]))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
}

#[tokio::test]
async fn an_administrator_lists_the_outside_domains_and_a_bad_entry_is_refused() {
    let f = fixture(&[]).await;
    let admin =
        create_principal_with_permissions(&f.app.pool, "settings:write, dashboard:read").await;
    let cookie = session_cookie_for_user(&f.app.pool, admin).await;
    let put = |domains: Value| json!({ "timeZone": "Asia/Jakarta", "weekStart": "monday", "reportAllowedDomains": domains });
    let (status, saved) = call(
        &f,
        "PUT",
        "/api/settings/reporting",
        &cookie,
        Some(put(json!(["Partner.Example", "b.example"]))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(
        saved["reportAllowedDomains"],
        json!(["b.example", "partner.example"])
    );
    let (status, _) = call(
        &f,
        "PUT",
        "/api/settings/reporting",
        &cookie,
        Some(put(json!(["*.example.com"]))),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, read) = call(&f, "GET", "/api/settings/reporting", &cookie, None).await;
    assert_eq!(
        read["reportAllowedDomains"],
        json!(["b.example", "partner.example"])
    );
    // A viewer cannot change it.
    let (status, _) = call(
        &f,
        "PUT",
        "/api/settings/reporting",
        &f.owner_cookie,
        Some(put(json!(["evil.example"]))),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// RPT-1 review fix (SHOULD-FIX) R4: pausing and resuming do not re-validate the
/// subscription, so a report whose recipients, domain or download right changed
/// can still be stopped.
#[tokio::test]
async fn a_report_can_be_paused_and_resumed_after_its_domain_and_right_are_gone() {
    let f = fixture(&[]).await;
    allow_domain(&f.app.pool, "partner.example").await;
    let (_, made) = call(
        &f,
        "POST",
        SUBS,
        &f.owner_cookie,
        Some(body(json!([{ "email": "press@partner.example" }]))),
    )
    .await;
    let one = format!("{SUBS}/{}", made["id"].as_str().unwrap());
    // The domain is delisted and the owner's role may no longer download.
    let role: String = sqlx::query_scalar(
        "SELECT r.name FROM role r JOIN app_user_role ur ON ur.role_id = r.id WHERE ur.user_id = $1",
    )
    .bind(f.owner)
    .fetch_one(&f.app.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE reporting_settings SET report_allowed_domains = '{}', download_denied_roles = ARRAY[$1]")
        .bind(role)
        .execute(&f.app.pool)
        .await
        .unwrap();
    // A full edit is refused now ...
    let (status, _) = call(
        &f,
        "PUT",
        &one,
        &f.owner_cookie,
        Some(body(json!([{ "email": "press@partner.example" }]))),
    )
    .await;
    assert_ne!(status, StatusCode::OK);
    // ... but pausing and resuming are not.
    let (status, paused) = call(
        &f,
        "PUT",
        &one,
        &f.owner_cookie,
        Some(json!({ "paused": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    assert_eq!(paused["paused"], json!(true));
    let (status, resumed) = call(
        &f,
        "PUT",
        &one,
        &f.owner_cookie,
        Some(json!({ "paused": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resumed}");
    assert_eq!(resumed["paused"], json!(false));
    assert!(resumed["pausedReason"].is_null());
}

/// RPT-1 review fix (SHOULD-FIX) R5: an administrator who is not the owner may
/// pause, resume, delete and remove recipients, and nothing else.
#[tokio::test]
async fn a_non_owner_administrator_may_only_pause_delete_and_remove_recipients() {
    let f = fixture(&[]).await;
    allow_domain(&f.app.pool, "partner.example").await;
    let colleague = user_id(&f.app.pool, "Colleague", "active").await;
    let both = json!([{ "userId": colleague.to_string() }, { "email": "press@partner.example" }]);
    let (_, made) = call(&f, "POST", SUBS, &f.owner_cookie, Some(body(both.clone()))).await;
    let one = format!("{SUBS}/{}", made["id"].as_str().unwrap());
    let admin =
        create_principal_with_permissions(&f.app.pool, "dashboard:read, settings:write").await;
    let cookie = session_cookie_for_user(&f.app.pool, admin).await;

    // Adding a recipient, changing the schedule, and sending now are refused.
    let mut more = both.as_array().unwrap().clone();
    more.push(json!({ "email": "other@partner.example" }));
    let (status, _) = call(&f, "PUT", &one, &cookie, Some(body(Value::Array(more)))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let mut moved = body(both.clone());
    moved["schedule"] = json!({ "kind": "daily", "hour": 1 });
    let (status, _) = call(&f, "PUT", &one, &cookie, Some(moved)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, sent) = call(&f, "POST", &format!("{one}/send"), &cookie, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{sent}");

    // Pausing, resuming, and dropping the outside address are allowed.
    let (status, _) = call(&f, "PUT", &one, &cookie, Some(json!({ "paused": true }))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(&f, "PUT", &one, &cookie, Some(json!({ "paused": false }))).await;
    assert_eq!(status, StatusCode::OK);
    let fewer = body(json!([{ "userId": colleague.to_string() }]));
    let (status, got) = call(&f, "PUT", &one, &cookie, Some(fewer)).await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["recipients"].as_array().unwrap().len(), 1);
    let (status, _) = call(&f, "DELETE", &one, &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
}

/// QA `LH-RPT-1-06` (`RPT-2`, `DEC-18`): with e-mail not set up, the list says
/// on the subscription that it is not being sent, and names the last attempt
/// once there is one — while nothing is counted towards the pause.
///
/// The delivery that must not be counted is a SCHEDULED one (review round 1,
/// R7): `run_subscription` returns before counting for a "Send now" whatever its
/// reason, so assertions made after only a manual send hold with the
/// e-mail-not-set-up half of the rule deleted. The scheduled run is driven here
/// the way the runner loop drives it, with an `EmailSender` built from the
/// deployment's saved settings.
#[tokio::test]
async fn the_list_says_a_subscription_is_not_sent_while_email_is_not_set_up_and_nothing_is_counted()
{
    let f = fixture(&[]).await;
    let colleague = user_id(&f.app.pool, "Colleague", "active").await;
    let (status, made) = call(
        &f,
        "POST",
        SUBS,
        &f.owner_cookie,
        Some(body(json!([{ "userId": colleague.to_string() }]))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let one = format!("{SUBS}/{}", made["id"].as_str().unwrap());

    let (_, list) = call(
        &f,
        "GET",
        &format!("{SUBS}?board={BOARD}"),
        &f.owner_cookie,
        None,
    )
    .await;
    assert_eq!(list["emailSetUp"], json!(false), "no SMTP_HOST here");
    let before = &list["items"][0]["notSent"];
    assert_eq!(
        *before,
        json!({ "cause": "email_not_set_up", "lastAttemptAt": null }),
        "nothing has been attempted yet: {list}"
    );

    let (status, delivery) = call(&f, "POST", &format!("{one}/send"), &f.owner_cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{delivery}");
    assert_eq!(
        delivery["reason"],
        "Email is not set up on this deployment."
    );

    // R7: the scheduled delivery the counting rule is about. Make the one
    // subscription due and run the runner once, with the mailer the loop builds.
    sqlx::query(
        "UPDATE report_subscription SET next_run_at = now() - interval '1 minute' WHERE id = $1",
    )
    .bind(Uuid::parse_str(made["id"].as_str().unwrap()).unwrap())
    .execute(&f.app.pool)
    .await
    .unwrap();
    let mailer = lakehouse_notify::EmailSender::new(
        lakehouse_api::runtime_settings::email(&f.state)
            .await
            .smtp(),
    );
    let taken = lakehouse_api::routes::report_runner::tick(&f.state, &mailer).await;
    assert_eq!(taken, 1, "the due subscription is claimed and run");

    let (_, list) = call(
        &f,
        "GET",
        &format!("{SUBS}?board={BOARD}"),
        &f.owner_cookie,
        None,
    )
    .await;
    let item = &list["items"][0];
    assert_eq!(
        item["notSent"]["cause"],
        json!("email_not_set_up"),
        "{list}"
    );
    let at = item["notSent"]["lastAttemptAt"]
        .as_str()
        .unwrap_or_else(|| panic!("the failed attempt names its time: {list}"));
    time::OffsetDateTime::parse(at, &time::format_description::well_known::Rfc3339)
        .expect("the time is RFC 3339 as written");
    assert_eq!(item["lastDelivery"]["status"], "failed", "{list}");
    assert_eq!(
        item["consecutiveFailures"],
        json!(0),
        "DEC-18: a scheduled delivery that fails for this reason is not counted"
    );
    assert_eq!(item["paused"], json!(false), "DEC-18: nothing is paused");
}

/// `RPT-4` (QA `LH-RPT-1-06`): five consecutive scheduled failures of a real
/// failure class (`MailServerUnreachable`, not the `DEC-18` "email is not set
/// up" exception) increment `consecutiveFailures`, pause with the documented
/// reason, and show the failure in the owner's notifications.
#[tokio::test]
async fn five_real_scheduled_failures_pause_the_subscription_and_notify_the_owner() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let f = fixture(&[("SMTP_HOST", "127.0.0.1"), ("SMTP_PORT", &port.to_string())]).await;
    let colleague = create_principal_with_permissions(&f.app.pool, "dashboard:read").await;
    let mut create_body = body(json!([{ "userId": colleague.to_string() }]));
    create_body["skipWhenEmpty"] = json!(false);
    let (status, made) = call(&f, "POST", SUBS, &f.owner_cookie, Some(create_body)).await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let id = Uuid::parse_str(made["id"].as_str().unwrap()).unwrap();
    let reason = "The email was not sent: the mail server could not be reached.";
    for n in 1..=5 {
        sqlx::query(
            "UPDATE report_subscription SET next_run_at = now() - interval '1 minute' WHERE id = $1",
        )
        .bind(id)
        .execute(&f.app.pool)
        .await
        .unwrap();
        let mailer = lakehouse_notify::EmailSender::new(
            lakehouse_api::runtime_settings::email(&f.state)
                .await
                .smtp(),
        );
        assert_eq!(
            lakehouse_api::routes::report_runner::tick(&f.state, &mailer).await,
            1,
            "run {n}"
        );
        let (_, list) = call(
            &f,
            "GET",
            &format!("{SUBS}?board={BOARD}"),
            &f.owner_cookie,
            None,
        )
        .await;
        assert_eq!(
            list["items"][0]["consecutiveFailures"],
            json!(n),
            "run {n}: {list}"
        );
    }
    let (_, list) = call(
        &f,
        "GET",
        &format!("{SUBS}?board={BOARD}"),
        &f.owner_cookie,
        None,
    )
    .await;
    let item = &list["items"][0];
    assert_eq!(item["paused"], json!(true), "{list}");
    assert_eq!(
        item["pausedReason"],
        "Paused after 5 failed sends in a row. Fix the cause, then resume it."
    );
    assert_eq!(item["lastDelivery"]["status"], "failed");
    assert_eq!(item["lastDelivery"]["reason"], reason);

    let (status, bell) = call(&f, "GET", "/api/notifications", &f.owner_cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{bell}");
    let failures = bell["reportFailures"].as_array().unwrap();
    assert_eq!(failures.len(), 1, "{bell}");
    assert_eq!(failures[0]["subscriptionId"], made["id"]);
    assert_eq!(failures[0]["board"], BOARD);
    assert_eq!(failures[0]["title"], "A scheduled report could not be sent");
    assert_eq!(failures[0]["reason"], reason);
    let at = failures[0]["at"].as_str().expect("an RFC 3339 time");
    time::OffsetDateTime::parse(at, &time::format_description::well_known::Rfc3339)
        .expect("RFC 3339 as written");

    // Another person does not see the owner's failed subscription.
    let other = create_principal_with_permissions(&f.app.pool, "dashboard:read").await;
    let other_cookie = session_cookie_for_user(&f.app.pool, other).await;
    let (_, theirs) = call(&f, "GET", "/api/notifications", &other_cookie, None).await;
    assert_eq!(
        theirs["reportFailures"].as_array().unwrap().len(),
        0,
        "{theirs}"
    );
}

/// The other side of the same rule (`RPT-2`): with e-mail set up the list says
/// nothing of the kind. The mail server is named on a closed local port, so the
/// send itself still fails — the point is that the LIST does not claim e-mail is
/// missing.
#[tokio::test]
async fn the_list_says_nothing_of_the_kind_while_email_is_set_up() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let f = fixture(&[("SMTP_HOST", "127.0.0.1"), ("SMTP_PORT", &port.to_string())]).await;
    let colleague = user_id(&f.app.pool, "Colleague", "active").await;
    let (status, made) = call(
        &f,
        "POST",
        SUBS,
        &f.owner_cookie,
        Some(body(json!([{ "userId": colleague.to_string() }]))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");

    let (status, list) = call(
        &f,
        "GET",
        &format!("{SUBS}?board={BOARD}"),
        &f.owner_cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["emailSetUp"], json!(true), "{list}");
    assert_eq!(list["items"][0]["notSent"], Value::Null, "{list}");
}
