//! `POST /api/render/data` — the data behind the PDF's print view (`BI-1`, T3,
//! plan decisions D2 and D3): token-only, read as the person the token names
//! (their masks, their personal space), every tab, and nothing a session
//! cookie or an embed token can change.
//!
//! The `ClickHouse` here is a recording fake: two boards (one private to
//! `OWNER_ID`), their charts, and the column list. The statements the fake saw
//! show whose roles the tiles were read with.

#![allow(clippy::unwrap_used, clippy::expect_used)]
#![allow(
    clippy::cast_precision_loss,
    reason = "test timestamps are Unix seconds, exact in an f64"
)]

use crate::common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::{TestApp, session_cookie_for_user, spin_up_with_env};
use lakehouse_embed::{
    EmbedClaims, EmbedResource, RenderClaims, sign_embed, sign_render, unix_now,
};
use lakehouse_store::governance::{self, CreatePolicyInput};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

const SECRET: &str = "test-render-secret-not-real";
const EMBED_SECRET: &str = "test-embed-secret-not-real";
const PUBLIC_BOARD: &str = "b_public";
const PRIVATE_BOARD: &str = "b_private";
/// `SEC-50` slice 2 M11: another tenant of the same deployment, whose
/// members may not read the shared catalog.
const OTHER_TENANT: &str = "11111111-1111-4111-8111-000000000002";
/// `SEC-50`'s refusal of a table the caller's tenant may not read, byte for
/// byte.
const REFUSAL: &str = "Table not found or not available to your organisation: serving.mart_x";

/// A recording `ClickHouse`: boards, charts and columns as the stores ask.
#[derive(Clone)]
struct FakeCh {
    /// The address of one image card on the public board, when a test wants one
    /// (`BI-42`); none keeps the board as every other test reads it.
    image: Arc<Mutex<Option<String>>>,
    owner: String,
    log: Arc<Mutex<Vec<String>>>,
}

fn chart_row(id: &str, board: &str) -> Value {
    let spec = json!({
        "id": id, "title": format!("Tile {id}"), "kind": "bar", "mart": "mart_x",
        // One statement per chart: `BI-39` D7's test counts them, and the
        // result cache computes one statement per key.
        "sql": format!("SELECT email, region FROM serving.mart_x WHERE '{}' != ''", id),
        "x": "region", "y": "email"
    });
    let def = json!({
        "title": format!("Tile {id}"), "mart": "mart_x", "kind": "bar",
        "dimension": "region", "measures": ["email"]
    });
    json!({
        "id": id, "board": board, "created_by": "ui", "created_at": "2026-01-01 00:00:00",
        "spec_json": json!({ "spec": spec, "def": def, "hasYear": false }).to_string(),
    })
}

fn board_row(id: &str, owner: &str, tabs: &str) -> Value {
    json!({
        "id": id, "name": format!("Board {id}"), "description": "", "created_by": "t",
        "layout_json": "", "filters_json": "", "public_token": "", "embed_enabled": "0",
        "folder_id": "", "created_at": "2026-10-10 00:00:00", "owner_id": owner,
        "tabs_json": tabs, "embed_revoked_before": "0", "embed_revoked_jti_json": "[]",
        "embed_origins_json": "[]"
    })
}

impl Respond for FakeCh {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let sql = String::from_utf8_lossy(&request.body).into_owned();
        self.log.lock().unwrap().push(sql.clone());
        let rows = |data: Vec<Value>| {
            let n = data.len();
            ResponseTemplate::new(200).set_body_json(json!({ "meta": [], "data": data, "rows": n }))
        };
        if sql.contains("FROM console.bi_chart") {
            let mut charts = vec![
                chart_row("c_one", PUBLIC_BOARD),
                chart_row("c_two", PUBLIC_BOARD),
            ];
            if let Some(url) = self.image.lock().unwrap().as_deref() {
                let spec = json!({
                    "id": "c_img", "title": "Logo", "kind": "image", "mart": "",
                    "sql": "", "x": "", "y": ""
                });
                let def = json!({ "title": "Logo", "mart": "", "kind": "image", "url": url });
                charts.push(json!({
                    "id": "c_img", "board": PUBLIC_BOARD, "created_by": "ui",
                    "created_at": "2026-01-01 00:00:00",
                    "spec_json": json!({ "spec": spec, "def": def, "hasYear": false }).to_string(),
                }));
            }
            // The owner's own personal board's chart is in the list only when
            // the statement does not leave that owner's boards out.
            if sql.contains(&format!("owner_id != '{}'", self.owner)) {
                charts.push(chart_row("c_mine", PRIVATE_BOARD));
            }
            return rows(charts);
        }
        if sql.contains("FROM console.bi_board") {
            let mut boards = vec![board_row(
                PUBLIC_BOARD,
                "",
                r#"[{"id":"t1","title":"First"},{"id":"t2","title":"Second"}]"#,
            )];
            if sql.contains(&format!("owner_id = '{}'", self.owner)) {
                boards.push(board_row(PRIVATE_BOARD, &self.owner, ""));
            }
            let wanted: Vec<Value> = boards
                .into_iter()
                .filter(|b| {
                    sql.contains(&format!("id='{}'", b["id"].as_str().unwrap()))
                        || !sql.contains("AND id='")
                })
                .collect();
            return rows(wanted);
        }
        if sql.contains("system.columns") {
            return rows(
                ["email", "region"]
                    .iter()
                    .map(|n| json!({"table": "mart_x", "name": n, "type": "String"}))
                    .collect(),
            );
        }
        if sql.contains("FROM serving.mart_x") || sql.contains("replaceRegexpOne") {
            return rows(vec![json!({"email": "a@x", "region": "north"})]);
        }
        ResponseTemplate::new(200).set_body_string("Ok.\n")
    }
}

struct Fixture {
    app: TestApp,
    fake: FakeCh,
    owner: Uuid,
    other: Uuid,
    /// `SEC-50` slice 2 M11: a person of another tenant, whose reads of the
    /// shared catalog are refused.
    stranger: Uuid,
    _ch: MockServer,
}

async fn user(pool: &PgPool, role: &str) -> Uuid {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name, permissions, description) VALUES ($1, $2, 'dashboard:read', 'test')")
        .bind(role_id)
        .bind(role)
        .execute(pool)
        .await
        .unwrap();
    let user_id = Uuid::new_v4();
    sqlx::query("INSERT INTO app_user (id, name, username, email, status) VALUES ($1, $2, $3, $4, 'active')")
        .bind(user_id)
        .bind(format!("User of {role}"))
        .bind(format!("{role}-{user_id}").replace(' ', "-").to_lowercase())
        .bind(format!("{role}-{user_id}@test.invalid").replace(' ', "-"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO app_user_role (user_id, role_id) VALUES ($1, $2)")
        .bind(user_id)
        .bind(role_id)
        .execute(pool)
        .await
        .unwrap();
    user_id
}

async fn fixture(secret: Option<&str>) -> Fixture {
    // The owner's id is needed by the fake before the app exists, so the fake
    // is built first with a placeholder and the id is fixed up through `owner`.
    let owner_id = Uuid::new_v4();
    let fake = FakeCh {
        image: Arc::new(Mutex::new(None)),
        owner: owner_id.to_string(),
        log: Arc::new(Mutex::new(Vec::new())),
    };
    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(fake.clone())
        .mount(&ch)
        .await;
    let mut env: HashMap<String, String> = HashMap::from([
        ("CH_URL".to_owned(), ch.uri()),
        // `SEC-50` slice 2 M11: the shared catalog belongs to a tenant, and
        // the readers below are in it.
        (
            "CATALOG_TENANT_ID".to_owned(),
            common::CATALOG_TENANT.to_owned(),
        ),
    ]);
    if let Some(secret) = secret {
        env.insert("RENDER_TOKEN_SECRET".to_owned(), secret.to_owned());
        // The embedding customer's secret is a different one (R1).
        env.insert("EMBED_SECRET".to_owned(), EMBED_SECRET.to_owned());
    }
    let app = spin_up_with_env(&env).await;
    // The owner row is created with the id the fake already knows.
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name, permissions, description) VALUES ($1, 'Owner Role', 'dashboard:read', 'test')")
        .bind(role_id)
        .execute(&app.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO app_user (id, name, username, email, status) VALUES ($1, 'Owner', 'owner', 'owner@test.invalid', 'active')")
        .bind(owner_id)
        .execute(&app.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO app_user_role (user_id, role_id) VALUES ($1, $2)")
        .bind(owner_id)
        .bind(role_id)
        .execute(&app.pool)
        .await
        .unwrap();
    let other = user(&app.pool, "Other Role").await;
    let stranger = user(&app.pool, "Stranger Role").await;
    // `SEC-50` slice 2 M11: the two readers of the shared catalog are in
    // the catalog's own tenant; the stranger is in another one.
    common::in_the_catalog_tenant(&app.pool, owner_id).await;
    common::in_the_catalog_tenant(&app.pool, other).await;
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
        .bind(stranger)
        .bind(OTHER_TENANT.parse::<Uuid>().expect("a seeded tenant id"))
        .execute(&app.pool)
        .await
        .unwrap();
    Fixture {
        app,
        fake,
        owner: owner_id,
        other,
        stranger,
        _ch: ch,
    }
}

fn render_token(user: Uuid, board: &str, age: f64, lifetime: f64) -> String {
    render_token_for(user, board, None, age, lifetime)
}

/// A token minted under an explicit acting tenant (`SEC-54`), so a test can
/// prove the print view reads under that tenant and not the person's first.
fn render_token_for(
    user: Uuid,
    board: &str,
    tenant: Option<&str>,
    age: f64,
    lifetime: f64,
) -> String {
    let iat = (unix_now() - age).floor();
    sign_render(
        &RenderClaims {
            aud: "render".to_owned(),
            board: board.to_owned(),
            chart: None,
            report: None,
            principal: user.to_string(),
            tenant: tenant.map(str::to_owned),
            filters: Some(r#"[{"column":"region","values":["north"]}]"#.to_owned()),
            params: None,
            grain: None,
            paper: "a4".to_owned(),
            orientation: "portrait".to_owned(),
            exp: iat + lifetime,
            iat,
            jti: Uuid::new_v4().to_string(),
        },
        SECRET,
    )
}

async fn post(app: &TestApp, body: &Value, cookie: Option<&str>) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method("POST")
        .uri("/api/render/data")
        .header("content-type", "application/json");
    if let Some(cookie) = cookie {
        req = req.header("cookie", cookie);
    }
    let resp = app
        .router
        .clone()
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn a_valid_token_gets_the_dashboard_payload_with_every_tab_and_the_first_page_facts() {
    let f = fixture(Some(SECRET)).await;
    let token = render_token(f.owner, PUBLIC_BOARD, 5.0, 120.0);
    let (status, body) = post(&f.app, &json!({ "token": token }), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Every tab and every tile of the board, in one payload.
    assert_eq!(body["tabs"].as_array().unwrap().len(), 2);
    let ids: Vec<&str> = body["charts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["c_one", "c_two"]);
    assert!(body["results"]["c_one"].is_object(), "{body}");
    // The filters of the token are the filters of the payload.
    assert_eq!(body["filters"][0]["column"], "region");
    assert_eq!(body["render"]["requestedBy"], "Owner");
    assert_eq!(body["render"]["paper"], "a4");
    assert!(body["render"]["issuedAt"].as_f64().is_some());
    assert_eq!(body["canDownload"], true);
}

#[tokio::test]
async fn the_tiles_are_read_with_the_masks_of_the_person_not_the_embed_viewer() {
    let f = fixture(Some(SECRET)).await;
    governance::create_policy(
        &f.app.pool,
        &CreatePolicyInput {
            name: "render-mask".to_owned(),
            kind: "Row filter".to_owned(),
            subjects: "Owner Role".to_owned(),
            resources: "serving.mart_x".to_owned(),
            effect: "Permit with obligation".to_owned(),
            conditions: Some(
                r#"{"roles":["Owner Role"],"table":"serving.mart_x","mask":["email"]}"#.to_owned(),
            ),
            activate: true,
            owner: None,
        },
    )
    .await
    .unwrap();
    let before = f.fake.log.lock().unwrap().len();
    let owner_token = render_token(f.owner, PUBLIC_BOARD, 5.0, 120.0);
    let (status, _) = post(&f.app, &json!({ "token": owner_token }), None).await;
    assert_eq!(status, StatusCode::OK);
    let owner_tiles: Vec<String> = f.fake.log.lock().unwrap()[before..]
        .iter()
        .filter(|s| s.contains("serving.mart_x") && !s.contains("system."))
        .cloned()
        .collect();
    assert_ne!(owner_tiles, [] as [String; 0]);
    assert!(
        owner_tiles
            .iter()
            .all(|s| s.contains("replaceRegexpOne(toString(`email`)")),
        "the owner's mask is in every tile statement: {owner_tiles:?}"
    );

    // Another person has a role the policy does not name: no mask for them.
    let before = f.fake.log.lock().unwrap().len();
    let other_token = render_token(f.other, PUBLIC_BOARD, 5.0, 120.0);
    let (status, _) = post(&f.app, &json!({ "token": other_token }), None).await;
    assert_eq!(status, StatusCode::OK);
    let other_tiles: Vec<String> = f.fake.log.lock().unwrap()[before..]
        .iter()
        .filter(|s| s.contains("serving.mart_x") && !s.contains("system."))
        .cloned()
        .collect();
    assert_ne!(other_tiles, [] as [String; 0]);
    assert!(
        other_tiles.iter().all(|s| !s.contains("replaceRegexpOne")),
        "{other_tiles:?}"
    );
}

#[tokio::test]
async fn a_personal_board_prints_for_its_owner_only() {
    let f = fixture(Some(SECRET)).await;
    let (status, mine) = post(
        &f.app,
        &json!({ "token": render_token(f.owner, PRIVATE_BOARD, 5.0, 120.0) }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{mine}");
    assert_eq!(mine["charts"].as_array().unwrap().len(), 1, "{mine}");
    let (status, theirs) = post(
        &f.app,
        &json!({ "token": render_token(f.other, PRIVATE_BOARD, 5.0, 120.0) }),
        None,
    )
    .await;
    // BI-19 B1 (PR #250 CI): another person's personal board reads as a board
    // that does not exist (the same 404 as `GET /api/dashboard`), where it once
    // printed an empty page. The product is right; the old expectation was not.
    assert_eq!(status, StatusCode::NOT_FOUND, "{theirs}");
}

#[tokio::test]
async fn a_session_cookie_is_never_read_and_the_body_names_nothing_but_the_token() {
    let f = fixture(Some(SECRET)).await;
    let cookie = session_cookie_for_user(&f.app.pool, f.owner).await;
    // A signed-in person with no token gets nothing.
    let (status, body) = post(&f.app, &json!({}), Some(&cookie)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = post(&f.app, &json!({ "token": "nope" }), Some(&cookie)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    // A board named beside the token is refused, not followed.
    let token = render_token(f.owner, PUBLIC_BOARD, 5.0, 120.0);
    let (status, _) = post(
        &f.app,
        &json!({ "token": token, "board": PRIVATE_BOARD }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_embed_token_an_expired_token_and_a_foreign_secret_are_refused_with_one_sentence() {
    let f = fixture(Some(SECRET)).await;
    let embed = sign_embed(
        &EmbedClaims {
            resource: Some(EmbedResource {
                chart: None,
                dashboard: Some(PUBLIC_BOARD.to_owned()),
            }),
            params: None,
            exp: Some(unix_now() + 60.0),
            iat: Some(unix_now() - 5.0),
            jti: None,
        },
        EMBED_SECRET,
    );
    let expired = render_token(f.owner, PUBLIC_BOARD, 600.0, 120.0);
    let too_long = render_token(f.owner, PUBLIC_BOARD, 5.0, 3600.0);
    for token in [embed, expired, too_long] {
        let (status, body) = post(&f.app, &json!({ "token": token }), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "render token is invalid or expired");
    }
}

#[tokio::test]
async fn a_disabled_or_deleted_person_is_refused() {
    let f = fixture(Some(SECRET)).await;
    sqlx::query("UPDATE app_user SET status = 'inactive' WHERE id = $1")
        .bind(f.other)
        .execute(&f.app.pool)
        .await
        .unwrap();
    let (status, _) = post(
        &f.app,
        &json!({ "token": render_token(f.other, PUBLIC_BOARD, 5.0, 120.0) }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let ghost = Uuid::new_v4();
    let (status, _) = post(
        &f.app,
        &json!({ "token": render_token(ghost, PUBLIC_BOARD, 5.0, 120.0) }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn without_a_configured_secret_pdf_export_is_not_set_up() {
    let f = fixture(None).await;
    let (status, body) = post(&f.app, &json!({ "token": "x" }), None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"], "PDF export is not set up on this deployment");
}

// (The test that read `canDownload: false` from a switched-off person's payload is
// replaced by the one at the end of this file: with R9 that person gets no payload.)

/// BI-1 review fix (BLOCKER) R1: an embedding host holds `EMBED_SECRET`; with it
/// it cannot mint a render token naming any person and any board.
#[tokio::test]
async fn a_render_token_signed_with_the_embed_secret_is_refused() {
    let f = fixture(Some(SECRET)).await;
    let claims = lakehouse_embed::RenderClaims {
        aud: "render".to_owned(),
        board: PUBLIC_BOARD.to_owned(),
        chart: None,
        report: None,
        principal: f.owner.to_string(),
        tenant: None,
        filters: None,
        params: None,
        grain: None,
        paper: "a4".to_owned(),
        orientation: "portrait".to_owned(),
        exp: unix_now().floor() + 60.0,
        iat: unix_now().floor(),
        jti: "forged".to_owned(),
    };
    let forged = sign_render(&claims, EMBED_SECRET);
    let (status, body) = post(&f.app, &json!({ "token": forged }), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
}

/// BI-1 review fix (SHOULD-FIX) R9: rights are read on every data call, so a
/// revoke inside the token's two minutes stops the data at once.
#[tokio::test]
async fn a_revoked_permission_or_a_download_switch_inside_the_tokens_life_stops_the_data() {
    let f = fixture(Some(SECRET)).await;
    let token = render_token(f.other, PUBLIC_BOARD, 5.0, 120.0);
    let (status, _) = post(&f.app, &json!({ "token": token }), None).await;
    assert_eq!(status, StatusCode::OK, "the token works before the change");

    sqlx::query(
        "INSERT INTO reporting_settings (singleton, time_zone, week_start, download_denied_roles) \
         VALUES (TRUE, 'UTC', 'monday', ARRAY['Other Role'])",
    )
    .execute(&f.app.pool)
    .await
    .unwrap();
    let (status, _) = post(&f.app, &json!({ "token": token }), None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "downloads switched off for the role"
    );

    sqlx::query("UPDATE reporting_settings SET download_denied_roles = '{}'")
        .execute(&f.app.pool)
        .await
        .unwrap();
    let (status, _) = post(&f.app, &json!({ "token": token }), None).await;
    assert_eq!(status, StatusCode::OK, "and back");

    sqlx::query("UPDATE role SET permissions = '' WHERE name = 'Other Role'")
        .execute(&f.app.pool)
        .await
        .unwrap();
    let (status, _) = post(&f.app, &json!({ "token": token }), None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "dashboard:read taken away"
    );
}

/// QA `LH-ADM-6-01`: an SSO user whose only permissions come from the live
/// session's `oidc_mapped_roles` (`OIDC_ROLE_MAP`), with no local
/// `app_user_role` row, is admitted by `POST /api/render/data`; revoking the
/// session withdraws the mapped permissions and the route refuses at once
/// (`BI-1` review fix (SHOULD-FIX) R9).
#[tokio::test]
async fn an_sso_mapped_user_renders_until_their_session_is_revoked() {
    let f = fixture(Some(SECRET)).await;
    let sso_user = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO app_user (id, name, username, email, status) \
         VALUES ($1, 'Carol Admin', $2, $3, 'active')",
    )
    .bind(sso_user)
    .bind(format!("carol-{sso_user}"))
    .bind(format!("carol-{sso_user}@test.invalid"))
    .execute(&f.app.pool)
    .await
    .unwrap();
    common::in_the_catalog_tenant(&f.app.pool, sso_user).await;

    // The mapped role is never written to `app_user_role`; it lives only on
    // the session row, exactly as `oidc_callback` records it.
    let local_roles: i64 =
        sqlx::query_scalar("SELECT count(*) FROM app_user_role WHERE user_id = $1")
            .bind(sso_user)
            .fetch_one(&f.app.pool)
            .await
            .unwrap();
    assert_eq!(local_roles, 0);
    lakehouse_auth::session::create_session(
        &f.app.pool,
        sso_user,
        lakehouse_auth::session::DEFAULT_SESSION_TTL,
        None,
        None,
        &["Platform Admin".to_owned()],
    )
    .await
    .expect("mint a live session with a mapped role");

    // A download deny list that would refuse an unmapped empty-role user
    // still allows the SSO Platform Admin (`*:*` in `permissions`, empty
    // `role_names`) — `may_download`'s `grants_unrestricted` branch.
    sqlx::query(
        "INSERT INTO reporting_settings (singleton, time_zone, week_start, download_denied_roles) \
         VALUES (TRUE, 'UTC', 'monday', ARRAY['Owner Role'])",
    )
    .execute(&f.app.pool)
    .await
    .unwrap();

    let token = render_token(sso_user, PUBLIC_BOARD, 5.0, 120.0);
    let (status, body) = post(&f.app, &json!({ "token": token }), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["render"]["requestedBy"], "Carol Admin");

    sqlx::query("UPDATE session SET revoked_at = now() WHERE app_user_id = $1")
        .bind(sso_user)
        .execute(&f.app.pool)
        .await
        .unwrap();
    let (status, body) = post(&f.app, &json!({ "token": token }), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"], "render token is invalid or expired");
}

/// A token for one chart of a board.
fn chart_token(user: Uuid, board: &str, chart: &str) -> String {
    chart_token_for(user, board, chart, None)
}

/// A chart-image token with an explicit acting tenant (`SEC-54`).
fn chart_token_for(user: Uuid, board: &str, chart: &str, tenant: Option<&str>) -> String {
    let iat = unix_now().floor();
    sign_render(
        &RenderClaims {
            aud: "render".to_owned(),
            board: board.to_owned(),
            chart: Some(chart.to_owned()),
            report: None,
            principal: user.to_string(),
            tenant: tenant.map(str::to_owned),
            filters: None,
            params: None,
            grain: None,
            paper: "image".to_owned(),
            orientation: "none".to_owned(),
            exp: iat + 120.0,
            iat,
            jti: Uuid::new_v4().to_string(),
        },
        SECRET,
    )
}

/// BI-19 part D (plan D13): a chart token answers with that chart and nothing
/// else of the board: the other tile's spec, rows and place are not in it.
#[tokio::test]
async fn a_chart_token_gets_that_chart_only() {
    let f = fixture(Some(SECRET)).await;
    let before = f.fake.log.lock().unwrap().len();
    let (status, body) = post(
        &f.app,
        &json!({ "token": chart_token(f.owner, PUBLIC_BOARD, "c_two") }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // `BI-39` D7: the image's data is read for its chart, so the board's other
    // tile is not computed for it.
    let tiles = f.fake.log.lock().unwrap()[before..]
        .iter()
        .filter(|sql| sql.contains("FROM serving.mart_x"))
        .count();
    assert_eq!(tiles, 1, "one tile statement for a chart image");
    let ids: Vec<&str> = body["charts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["c_two"]);
    assert!(body["results"]["c_two"].is_object(), "{body}");
    assert!(body["results"].get("c_one").is_none(), "{body}");
    assert!(body["layout"].get("c_one").is_none(), "{body}");
    assert_eq!(body["render"]["chart"], "c_two");
}

/// BI-19 part D: a token that names a chart the board does not hold (another
/// board's, or none) is refused with the one sentence, and so is a chart on a
/// personal board of somebody else.
#[tokio::test]
async fn a_chart_token_for_another_chart_or_another_persons_board_is_refused() {
    let f = fixture(Some(SECRET)).await;
    for token in [
        chart_token(f.owner, PUBLIC_BOARD, "c_mine"),
        chart_token(f.owner, PUBLIC_BOARD, "c_nope"),
        chart_token(f.other, PRIVATE_BOARD, "c_mine"),
    ] {
        let (status, body) = post(&f.app, &json!({ "token": token }), None).await;
        assert_ne!(status, StatusCode::OK, "{body}");
        assert!(body.get("charts").is_none(), "{body}");
    }
    let (status, body) = post(
        &f.app,
        &json!({ "token": chart_token(f.owner, PUBLIC_BOARD, "c_mine") }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"], "render token is invalid or expired");
}

/// `SEC-50` slice 2 M4/M5: a render token for a person of another tenant
/// reads nothing — the tile carries the gate's own refusal, in the tile's
/// own error slot.
#[tokio::test]
async fn a_person_of_another_tenant_sees_the_tile_refused() {
    let f = fixture(Some(SECRET)).await;
    let token = render_token(f.stranger, PUBLIC_BOARD, 5.0, 120.0);
    let (status, body) = post(&f.app, &json!({ "token": token }), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"]["c_one"]["error"], REFUSAL, "{body}");
    assert!(
        body["results"]["c_one"].get("rows").is_none(),
        "the refused tile has no rows: {body}"
    );
    assert!(
        !f.fake
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|sql| sql.contains("FROM serving.mart_x") && !sql.contains("system.")),
        "nothing is read when the person may not read the mart"
    );
}

/// `SEC-54` (SEC-50 slice 2 M5): the tenant in the token, not the person's
/// first tenant, decides which data the PDF and the chart image read. `owner`
/// belongs to both tenants; the seeded ids sort so the catalog tenant is
/// first and the retail tenant second (`lakehouse_auth::repository` orders
/// `app_user_tenant` by `tenant_id`).
#[tokio::test]
async fn a_token_carries_the_second_tenant_the_person_exported_under() {
    let f = fixture(Some(SECRET)).await;
    sqlx::query(
        "INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(f.owner)
    .bind(OTHER_TENANT.parse::<Uuid>().unwrap())
    .execute(&f.app.pool)
    .await
    .unwrap();

    // Control: the catalog tenant is the first one and its mart is readable.
    let first = render_token_for(
        f.owner,
        PUBLIC_BOARD,
        Some(common::CATALOG_TENANT),
        5.0,
        120.0,
    );
    let (status, body) = post(&f.app, &json!({ "token": first }), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["results"]["c_one"].is_object() && body["results"]["c_one"].get("rows").is_some(),
        "CONTROL: the first tenant's mart is readable: {body}"
    );

    // The same person, same board and same token shape, but the second
    // tenant: the shared mart belongs to no tenant, so only the catalog
    // tenant reads it. This fails if the print view falls back to the first.
    let second = render_token_for(f.owner, PUBLIC_BOARD, Some(OTHER_TENANT), 5.0, 120.0);
    let (status, body) = post(&f.app, &json!({ "token": second }), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"]["c_one"]["error"], REFUSAL, "{body}");

    // A chart image follows the same tenant: only that chart is returned,
    // with the gate's refusal in its own slot rather than the first tenant's
    // rows drawn into the file.
    let image = chart_token_for(f.owner, PUBLIC_BOARD, "c_one", Some(OTHER_TENANT));
    let (status, body) = post(&f.app, &json!({ "token": image }), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["charts"].as_array().unwrap().len(), 1, "{body}");
    assert_eq!(body["results"]["c_one"]["error"], REFUSAL, "{body}");
    assert!(body["results"]["c_one"].get("rows").is_none(), "{body}");
}

/// `SEC-54`: membership is checked when the token is SPENT, not when it was
/// minted. A person who left the tenant named in the token inside its two
/// minutes gets the one fixed refusal, not the data of a tenant they no
/// longer belong to.
#[tokio::test]
async fn a_token_for_a_tenant_the_person_has_since_left_is_refused_at_render_time() {
    let f = fixture(Some(SECRET)).await;
    let retail = OTHER_TENANT.parse::<Uuid>().unwrap();
    sqlx::query(
        "INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(f.owner)
    .bind(retail)
    .execute(&f.app.pool)
    .await
    .unwrap();
    let token = render_token_for(f.owner, PUBLIC_BOARD, Some(OTHER_TENANT), 5.0, 120.0);

    // The person leaves the second tenant while the token is still valid.
    sqlx::query("DELETE FROM app_user_tenant WHERE user_id = $1 AND tenant_id = $2")
        .bind(f.owner)
        .bind(retail)
        .execute(&f.app.pool)
        .await
        .unwrap();

    let (status, body) = post(&f.app, &json!({ "token": token }), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(
        body["error"], "render token is invalid or expired",
        "{body}"
    );
}

// ── `GET /api/render/image` (`BI-42`, plan D6b) ──────────────────────────

async fn get_image(app: &TestApp, query: &str) -> (StatusCode, Value) {
    let resp = app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/render/image{query}"))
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

async fn save_content_sites(app: &TestApp, sites: &[&str]) {
    let stored = lakehouse_store::reporting_settings::ReportingSettings {
        time_zone: "UTC".to_owned(),
        week_start: "monday".to_owned(),
        number_locale: "en-US".to_owned(),
        company_palette: Vec::new(),
        fonts: Vec::new(),
        content_sites: sites.iter().map(|s| (*s).to_owned()).collect(),
        download_denied_roles: Vec::new(),
        report_allowed_domains: Vec::new(),
        public_links_enabled: true,
        result_cache_mode: "default".to_owned(),
        result_cache_minutes: None,
    };
    lakehouse_store::reporting_settings::upsert(&app.pool, &stored, "test")
        .await
        .expect("the settings are saved");
}

fn enc(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// `BI-42`: the route fetches only an address that is exactly an image card of
/// the token's board and whose site is a content site now; everything else is
/// one 404 sentence, and a token that is not good is refused as for the data.
#[tokio::test]
async fn the_image_route_serves_only_an_image_card_of_the_tokens_board_on_a_listed_site() {
    let f = fixture(Some(SECRET)).await;
    let card = "https://localhost:9/logo.png";
    *f.fake.image.lock().unwrap() = Some(card.to_owned());
    let token = render_token(f.owner, PUBLIC_BOARD, 5.0, 120.0);
    let ask = |src: &str, token: &str| format!("?token={}&src={}", enc(token), enc(src));

    // The site is not listed: the card's own address is a 404.
    save_content_sites(&f.app, &[]).await;
    let (status, body) = get_image(&f.app, &ask(card, &token)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "image is not available");

    // Listed, but the address is not the card's: another path on the site,
    // another site, an address that is not https, a web address nobody saved.
    save_content_sites(&f.app, &["https://localhost:9", "https://other.example"]).await;
    for other in [
        "https://localhost:9/other.png",
        "https://other.example/logo.png",
        "http://localhost:9/logo.png",
        "https://localhost:9/logo.png?x=1",
        "file:///etc/passwd",
    ] {
        let (status, body) = get_image(&f.app, &ask(other, &token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{other}: {body}");
        assert_eq!(body["error"], "image is not available", "{other}");
    }

    // The card on a listed site passes the checks and reaches the fetch, where
    // the deployment's own network is refused (a loopback address): a fixed
    // 500 with a reference, never the host's or the resolver's text.
    let (status, body) = get_image(&f.app, &ask(card, &token)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(!body.to_string().contains("localhost"), "{body}");

    // A board the token does not name has no such card.
    let other_board = render_token(f.owner, PRIVATE_BOARD, 5.0, 120.0);
    let (status, _) = get_image(&f.app, &ask(card, &other_board)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_image_route_refuses_a_bad_token_and_a_request_with_no_address() {
    let f = fixture(Some(SECRET)).await;
    *f.fake.image.lock().unwrap() = Some("https://localhost:9/logo.png".to_owned());
    save_content_sites(&f.app, &["https://localhost:9"]).await;
    let src = enc("https://localhost:9/logo.png");
    for token in [
        render_token(f.owner, PUBLIC_BOARD, 500.0, 120.0),
        "not.a.token".to_owned(),
    ] {
        let (status, body) = get_image(&f.app, &format!("?token={}&src={src}", enc(&token))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "render token is invalid or expired");
    }
    let token = render_token(f.owner, PUBLIC_BOARD, 5.0, 120.0);
    let (status, _) = get_image(&f.app, &format!("?token={}", enc(&token))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = get_image(&f.app, "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
