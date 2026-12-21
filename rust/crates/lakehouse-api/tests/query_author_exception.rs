//! SEC-11, the query-author exception, and the end of it for the console
//! (owner 2026-11-12, LH-QS-2-08).
//!
//! Query Studio (`POST /api/query/run`, `POST /api/query/estimate`) used to
//! show the signed-in author the engine's diagnosis of their own statement
//! (product owner decision, 2026-10-10). It no longer does: an engine
//! failure answers a fixed sentence by cause and a reference id, and the
//! engine's own text goes to the log under that reference. A dashboard tile,
//! the public link and a signed embed that hit the very same engine error
//! still answer with their own fixed message. These tests pin both halves.
//! The assistant keeps the trimmed diagnosis so the model can correct its
//! SQL; its tests live with its tools (`routes/ai/tools/data.rs`,
//! `tests/ai_sql_help.rs`).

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
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

use crate::bronze_inventory::{iceberg_table_json, mount_lakekeeper_config, token_file};

const HOST: &str = "ch-internal.example.net:8123";
const ADDR: &str = "10.9.8.7";
/// Text only `UNNAMED_ENGINE_ERROR` carries; no response may repeat it.
const SNAPSHOT_MARKER: &str = "SNAPSHOT-MARKER-NINE";
const ENGINE_ERROR: &str = "Code: 47. DB::Exception: Unknown identifier 'nope' in scope SELECT nope FROM serving.t, reached via ch-internal.example.net:8123 (10.9.8.7). (UNKNOWN_IDENTIFIER) (version 24.8.1.1)";

/// A `ClickHouse` that fails every query with a planted statement error.
async fn failing_clickhouse() -> MockServer {
    failing_clickhouse_with(ENGINE_ERROR).await
}

async fn app_with(env: &[(&str, String)]) -> TestApp {
    let mut overrides: HashMap<String, String> = env
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect();
    // The shared catalog belongs to one tenant, and the query path is
    // scoped to the tenant: this principal must be the catalog's own.
    overrides.insert(
        "CATALOG_TENANT_ID".to_owned(),
        "11111111-1111-4111-8111-000000000001".to_owned(),
    );
    spin_up_with_env(&overrides).await
}

async fn send(router: &axum::Router, request: Request<Body>) -> (StatusCode, String) {
    let resp = router.clone().oneshot(request).await.expect("a response");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn post_as_author(app: &TestApp, uri: &str, body: &str) -> (StatusCode, String) {
    let user = create_principal_with_permissions(&app.pool, "query:read").await;
    // The shared catalog belongs to one tenant, and the query path is
    // scoped to the tenant: this principal is put in the catalog's own.
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2::uuid)")
        .bind(user)
        .bind("11111111-1111-4111-8111-000000000001")
        .execute(&app.pool)
        .await
        .expect("attach the fixture principal to the catalog's tenant");
    let cookie = session_cookie_for_user(&app.pool, user).await;
    send(
        &app.router,
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("cookie", cookie)
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .expect("build request"),
    )
    .await
}

/// What an engine failure must look like to the console: the fixed sentence
/// for its cause, then a reference id, and nothing of the engine's text.
fn assert_fixed_sentence_and_reference(text: &str, sentence: &str) {
    let reference = text
        .strip_prefix(sentence)
        .and_then(|rest| rest.strip_prefix(" Reference: "))
        .unwrap_or_else(|| panic!("expected `{sentence} Reference: <id>`, got: {text}"));
    assert!(
        reference.len() == 10 && reference.chars().all(|c| c.is_ascii_hexdigit()),
        "the reference is ten hex characters: {text}"
    );
    assert_no_engine_text(text);
}

fn assert_no_engine_text(body: &str) {
    for engine_text in [
        "Unknown identifier",
        "UNKNOWN_IDENTIFIER",
        "mismatched input",
        "Syntax error",
        "DB::Exception",
        "Code: ",
        "version 24.8",
        "ch-internal",
        SNAPSHOT_MARKER,
        HOST,
        ADDR,
    ] {
        assert!(!body.contains(engine_text), "{engine_text} leaked: {body}");
    }
}

/// A `ClickHouse` that fails every query with the given statement error.
async fn failing_clickhouse_with(error: &str) -> MockServer {
    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(404).set_body_string(error.to_owned()))
        .mount(&ch)
        .await;
    ch
}

async fn run_error(error: &str, sql: &str) -> String {
    let ch = failing_clickhouse_with(error).await;
    let app = app_with(&[("CH_URL", ch.uri())]).await;
    let (status, body) =
        post_as_author(&app, "/api/query/run", &json!({ "sql": sql }).to_string()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let json: Value = serde_json::from_str(&body).expect("json");
    json["error"].as_str().expect("an error message").to_owned()
}

#[tokio::test]
async fn a_run_with_an_unknown_column_answers_its_sentence_and_a_reference() {
    let shown = run_error(ENGINE_ERROR, "SELECT nope FROM serving.t").await;
    assert_fixed_sentence_and_reference(&shown, "This query names a column that does not exist.");
}

#[tokio::test]
async fn a_run_with_a_syntax_error_answers_its_sentence_and_a_reference() {
    let shown = run_error(
        "Code: 62. DB::Exception: Syntax error: failed at position 8 ('FORM'): FORM serving.t. Expected one of: FROM, ... (SYNTAX_ERROR) (version 24.8.1.1)",
        "SELECT x FROM serving.t",
    )
    .await;
    assert_fixed_sentence_and_reference(
        &shown,
        "The statement could not be read: check its syntax.",
    );
}

#[tokio::test]
async fn a_run_over_an_unknown_table_answers_its_sentence_and_a_reference() {
    let shown = run_error(
        "Code: 60. DB::Exception: Unknown table expression identifier 'serving.no_such_table' in scope SELECT * FROM serving.no_such_table. (UNKNOWN_TABLE) (version 24.8.1.1)",
        "SELECT * FROM serving.no_such_table",
    )
    .await;
    assert_fixed_sentence_and_reference(
        &shown,
        "This query reads a table that does not exist or that you cannot read.",
    );
    assert!(!shown.contains("no_such_table"), "{shown}");
}

#[tokio::test]
async fn a_statement_error_without_a_named_cause_answers_the_default_sentence() {
    let shown = run_error(
        "Code: 999. DB::Exception: Something odd. (KEEPER_EXCEPTION) (version 24.8.1.1)",
        "SELECT 1",
    )
    .await;
    assert_fixed_sentence_and_reference(&shown, "The engine could not run this statement.");
}

#[tokio::test]
async fn the_cost_estimate_of_a_syntax_error_answers_its_sentence_and_a_reference() {
    let ch = failing_clickhouse_with(
        "Code: 62. DB::Exception: Syntax error: failed at position 8 ('FORM'): FORM serving.t. (SYNTAX_ERROR) (version 24.8.1.1)",
    )
    .await;
    let app = app_with(&[("CH_URL", ch.uri())]).await;
    let (status, body) = post_as_author(
        &app,
        "/api/query/estimate",
        r#"{"sql":"SELECT x FROM serving.t"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: Value = serde_json::from_str(&body).expect("json");
    assert_fixed_sentence_and_reference(
        json["error"].as_str().expect("an error message"),
        "The statement could not be read: check its syntax.",
    );
}

#[tokio::test]
async fn the_cost_estimate_of_an_unknown_column_answers_its_sentence_and_a_reference() {
    let ch = failing_clickhouse().await;
    let app = app_with(&[("CH_URL", ch.uri())]).await;
    let (status, body) = post_as_author(
        &app,
        "/api/query/estimate",
        r#"{"sql":"SELECT nope FROM serving.t"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: Value = serde_json::from_str(&body).expect("json");
    assert_fixed_sentence_and_reference(
        json["error"].as_str().expect("an error message"),
        "This query names a column that does not exist.",
    );
}

#[tokio::test]
async fn an_unreachable_engine_still_answers_the_fixed_message() {
    // Nothing listens here, so this is a transport failure, not a statement error.
    let app = app_with(&[("CH_URL", "http://127.0.0.1:1".to_owned())]).await;
    let (status, body) = post_as_author(&app, "/api/query/run", r#"{"sql":"SELECT 1"}"#).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        body.contains("The database is unavailable. Reference: "),
        "{body}"
    );
    assert!(!body.contains("127.0.0.1"), "{body}");
}

#[tokio::test]
async fn an_engine_failure_that_is_not_a_query_error_stays_fixed() {
    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(502)
                .set_body_string("<html>bad gateway ch-internal.example.net</html>"),
        )
        .mount(&ch)
        .await;
    let app = app_with(&[("CH_URL", ch.uri())]).await;
    let (status, body) = post_as_author(&app, "/api/query/run", r#"{"sql":"SELECT 1"}"#).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body.contains("The database request failed. Reference: "),
        "{body}"
    );
    assert!(!body.contains("gateway"), "{body}");
}

#[tokio::test]
async fn a_public_link_tile_with_the_same_engine_error_stays_fixed() {
    let ch = failing_clickhouse().await;
    let app = app_with(&[("CH_URL", ch.uri())]).await;
    // PR #235 CI: an unknown token is a 404 before `ClickHouse` is asked
    // (BI-19), so the old "some-token" made these assertions vacuous. A live
    // link sends the request on to the board read, which fails over the
    // stand-in with the planted engine error.
    let token = "p_author_exception_live_link";
    let creator =
        create_principal_with_permissions(&app.pool, "dashboard:read,dashboard:write").await;
    lakehouse_store::public_links::replace(
        &app.pool,
        "b_author_exception",
        token,
        time::OffsetDateTime::now_utc() + time::Duration::days(1),
        None,
        Some(creator),
        None,
    )
    .await
    .expect("store a live public link");
    let (status, body) = send(
        &app.router,
        Request::builder()
            .uri(format!("/api/public/dashboard/{token}"))
            .body(Body::empty())
            .expect("build request"),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(!body.contains("Unknown identifier"), "{body}");
    assert!(!body.contains("UNKNOWN_IDENTIFIER"), "{body}");
    assert!(!body.contains("ch-internal"), "{body}");
}

/// A `ClickHouse` that serves one embed-enabled board holding one chart and
/// fails every other query (the tile's own) with the planted engine error.
struct EmbedClickhouse;

impl Respond for EmbedClickhouse {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let sql = String::from_utf8_lossy(&request.body).into_owned();
        let rows = |data: Vec<Value>| {
            let n = data.len();
            ResponseTemplate::new(200).set_body_json(json!({
                "meta": [], "data": data, "rows": n
            }))
        };
        if sql.starts_with("CREATE") || sql.starts_with("ALTER") || sql.starts_with("INSERT") {
            return ResponseTemplate::new(200);
        }
        // PR #201 review G BLOCKER 1: the DDL bootstrap asks `system.columns`
        // whether the legacy embed columns are still on `console.bi_board`.
        // This database has none (a fresh one), so the answer is empty and
        // the one-time copy of the legacy state is skipped. Answering the
        // question with an engine error instead made the whole bootstrap
        // fail, and the request answered `500` — but only while this test
        // was the first to reach the bootstrap, because the DDL guard is
        // process-wide.
        if sql.contains("FROM system.columns") {
            return rows(Vec::new());
        }
        // The embed access state is read by aggregating the append-only event
        // table (SEC-12). This board has no events: nothing is withdrawn and
        // no site may frame it.
        if sql.contains("FROM console.bi_board_embed_event") {
            return rows(Vec::new());
        }
        // The board itself. The table name is matched exactly: the event
        // table's name starts with `console.bi_board` too, and a match on
        // the prefix answered the aggregate read with a board row.
        // A chart read names the boards table too (its sub-selects keep another
        // user's personal board and a deleted board out, BI-18 part C part 2),
        // so a statement that reads charts is not the board read.
        if sql.contains("FROM console.bi_board FINAL") && !sql.contains("FROM console.bi_chart") {
            return rows(vec![json!({
                "id": "b_embed", "name": "Embedded", "description": "", "created_by": "t",
                "layout_json": "", "filters_json": "", "public_token": "", "embed_enabled": "1",
                "folder_id": "", "created_at": "2026-10-10 00:00:00"
            })]);
        }
        if sql.contains("FROM console.bi_chart") {
            let spec = r#"{"spec":{"id":"u_1","title":"T","kind":"bar","mart":"mart_x","sql":"SELECT 1","x":"place","y":"visitors"},"def":{"title":"T","mart":"mart_x","kind":"bar","dimension":"place","measures":["visitors"]}}"#;
            return rows(vec![json!({
                "id": "u_1", "spec_json": spec, "board": "b_embed", "created_by": "t",
                "created_at": "2026-10-10 00:00:00"
            })]);
        }
        ResponseTemplate::new(404).set_body_string(ENGINE_ERROR)
    }
}

#[tokio::test]
async fn a_failing_tile_inside_a_signed_embed_is_the_fixed_message_with_a_reference() {
    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(EmbedClickhouse)
        .mount(&ch)
        .await;
    let secret = "test-embed-secret";
    let app = app_with(&[("CH_URL", ch.uri()), ("EMBED_SECRET", secret.to_owned())]).await;
    let now = lakehouse_embed::unix_now().floor();
    let token = lakehouse_embed::sign_embed(
        &lakehouse_embed::EmbedClaims {
            resource: Some(lakehouse_embed::EmbedResource {
                chart: None,
                dashboard: Some("b_embed".to_owned()),
            }),
            params: None,
            // SEC-12: a token must carry `iat` and `exp`.
            exp: Some(now + 3600.0),
            iat: Some(now),
            jti: None,
        },
        secret,
    );

    let (status, body) = send(
        &app.router,
        Request::builder()
            .method("POST")
            .uri("/api/embed/data")
            .header("content-type", "application/json")
            .body(Body::from(json!({ "jwt": token }).to_string()))
            .expect("build request"),
    )
    .await;

    assert_eq!(
        status,
        StatusCode::OK,
        "the token must get past verification: {body}"
    );
    for marker in [
        "Unknown identifier",
        "UNKNOWN_IDENTIFIER",
        "ch-internal",
        ADDR,
        "version 24.8",
    ] {
        assert!(!body.contains(marker), "{marker} leaked: {body}");
    }
    let json: Value = serde_json::from_str(&body).expect("json");
    let tile = &json["results"]["u_1"];
    assert_eq!(tile["error"], "This chart could not be loaded.", "{body}");
    assert!(tile["errorId"].is_string(), "{body}");
}

/// `BI-13`: a `ClickHouse` that serves one embed-enabled board holding one
/// combined chart: the base question answers, and the other question's table
/// fails with the planted engine error (or, with `sources_fail`, the list of
/// SQL sources the other question needs cannot be read).
struct CombinedEmbedClickhouse {
    layer: Value,
}

impl Respond for CombinedEmbedClickhouse {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let sql = String::from_utf8_lossy(&request.body).into_owned();
        let rows = |data: Vec<Value>| {
            let n = data.len();
            ResponseTemplate::new(200).set_body_json(json!({ "meta": [], "data": data, "rows": n }))
        };
        if sql.starts_with("CREATE") || sql.starts_with("ALTER") || sql.starts_with("INSERT") {
            return ResponseTemplate::new(200);
        }
        // PR #201 review G BLOCKER 1: the board is read from `console.bi_board`
        // exactly; the append-only event table's name starts with the same
        // prefix, and a match on the prefix answered the aggregate read with
        // a board row.
        // A chart read names the boards table too (its sub-selects keep another
        // user's personal board and a deleted board out, BI-18 part C part 2),
        // so a statement that reads charts is not the board read.
        if sql.contains("FROM console.bi_board FINAL") && !sql.contains("FROM console.bi_chart") {
            return rows(vec![json!({
                "id": "b_embed", "name": "Embedded", "description": "", "created_by": "t",
                "layout_json": "", "filters_json": "", "public_token": "", "embed_enabled": "1",
                "folder_id": "", "created_at": "2026-10-10 00:00:00"
            })]);
        }
        // The embed access state: this board has no events.
        if sql.contains("FROM console.bi_board_embed_event") {
            return rows(Vec::new());
        }
        if sql.contains("FROM console.bi_chart") {
            let spec = json!({
                "spec": { "id": "u_1", "title": "T", "kind": "bar", "mart": "mart_x",
                    "sql": "SELECT place, visitors FROM serving.mart_x",
                    "x": "place", "y": "visitors" },
                "def": { "title": "T", "mart": "mart_x", "kind": "bar", "dimension": "place",
                    "measures": ["visitors"], "layers": [self.layer] }
            });
            return rows(vec![json!({
                "id": "u_1", "spec_json": spec.to_string(), "board": "b_embed",
                "created_by": "t", "created_at": "2026-10-10 00:00:00"
            })]);
        }
        // PR #201 review G BLOCKER 1: the DDL bootstrap asks `system.columns`
        // whether the legacy embed columns are still on `console.bi_board`.
        // This database has none (a fresh one), so the answer is empty and
        // the one-time copy of the legacy state is skipped. The other
        // `system.columns` read — a serving mart's columns — is answered
        // below.
        if sql.contains("FROM system.columns") && sql.contains("'console'") {
            return rows(Vec::new());
        }
        if sql.contains("FROM system.columns") {
            return rows(
                [
                    ("mart_x", "place", "String"),
                    ("mart_x", "visitors", "UInt32"),
                    ("mart_y", "place", "String"),
                    ("mart_y", "rooms", "UInt32"),
                ]
                .iter()
                .map(|(t, n, ty)| json!({ "table": t, "name": n, "type": ty }))
                .collect(),
            );
        }
        // The base question's own statement.
        if sql.contains("serving.mart_x") && !sql.contains("serving.mart_y") {
            return rows(vec![json!({ "place": "A", "visitors": 5 })]);
        }
        ResponseTemplate::new(404).set_body_string(ENGINE_ERROR)
    }
}

async fn combined_embed(layer: Value) -> Value {
    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(CombinedEmbedClickhouse { layer })
        .mount(&ch)
        .await;
    let secret = "test-embed-secret";
    let app = app_with(&[("CH_URL", ch.uri()), ("EMBED_SECRET", secret.to_owned())]).await;
    let now = lakehouse_embed::unix_now().floor();
    let token = lakehouse_embed::sign_embed(
        &lakehouse_embed::EmbedClaims {
            resource: Some(lakehouse_embed::EmbedResource {
                chart: None,
                dashboard: Some("b_embed".to_owned()),
            }),
            params: None,
            exp: Some(now + 3600.0),
            iat: Some(now),
            jti: None,
        },
        secret,
    );
    let (status, body) = send(
        &app.router,
        Request::builder()
            .method("POST")
            .uri("/api/embed/data")
            .header("content-type", "application/json")
            .body(Body::from(json!({ "jwt": token }).to_string()))
            .expect("build request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for marker in [
        "Unknown identifier",
        "UNKNOWN_IDENTIFIER",
        "ch-internal",
        ADDR,
        "version 24.8",
    ] {
        assert!(!body.contains(marker), "{marker} leaked: {body}");
    }
    serde_json::from_str(&body).expect("json")
}

#[tokio::test]
async fn a_failing_layer_in_a_signed_embed_fails_alone_and_the_board_still_renders() {
    let json = combined_embed(json!({
        "mart": "mart_y", "dimension": "place", "measures": ["rooms"],
        "draw": "line", "axis": "right"
    }))
    .await;
    let tile = &json["results"]["u_1"];
    assert_eq!(
        tile["rows"],
        json!([{ "place": "A", "visitors": 5 }]),
        "{json}"
    );
    let layer = &tile["layers"][0];
    assert_eq!(layer["error"], "This chart could not be loaded.", "{json}");
    assert!(layer["errorId"].is_string(), "{json}");
    assert_eq!(layer["rows"], json!([]));
}

#[tokio::test]
async fn a_layer_whose_sql_sources_cannot_be_read_fails_alone_in_a_signed_embed() {
    // The mock fails the `console.bi_source` read like every other unknown one.
    let json = combined_embed(json!({
        "sqlSource": "s_other", "dimension": "place", "measures": ["rooms"],
        "draw": "bar", "axis": "left"
    }))
    .await;
    let tile = &json["results"]["u_1"];
    assert_eq!(
        tile["rows"],
        json!([{ "place": "A", "visitors": 5 }]),
        "{json}"
    );
    assert_eq!(
        tile["layers"][0]["error"], "this question's SQL source could not be read.",
        "{json}"
    );
}

// `DATA-85`: a statement pinned to a table version the table does not have
// says so, on both engines, after the Iceberg catalog showed it. The engine's
// own answer is a code this API does not name (`ClickHouse`) or has no code
// at all (`Trino`), so the default sentence used to be all a person read.

/// `DATA-85` D2: the sentence, written out here on purpose.
const VERSION_MISSING_SENTENCE: &str =
    "This version of the table does not exist or has expired. Choose another version.";
const DEFAULT_SENTENCE: &str = "The engine could not run this statement.";
/// A version id `bronze.orders` does not hold (it holds `1`).
const GONE_VERSION: &str = "1234567890123456789";
/// A version id of digits that does not fit 64 bits.
const OVERSIZED_VERSION: &str = "99999999999999999999";
/// A statement error with a code this API does not name, and the marker.
const UNNAMED_ENGINE_ERROR: &str = "Code: 1000. DB::Exception: Snapshot SNAPSHOT-MARKER-NINE was not found, reached via ch-internal.example.net:8123 (10.9.8.7). (POCO_EXCEPTION) (version 24.8.1.1)";
/// A catalog that cannot be reached.
const DEAD_CATALOG: &str = "http://127.0.0.1:1";

/// A Lakekeeper that holds `bronze.orders` with one version, `1`.
async fn catalog_holding_orders() -> MockServer {
    let lakekeeper = MockServer::start().await;
    mount_lakekeeper_config(&lakekeeper).await;
    let fields = vec![json!({ "id": 1, "name": "id", "required": true, "type": "long" })];
    Mock::given(method("GET"))
        .and(path("/v1/namespaces/bronze/tables/orders"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(iceberg_table_json("orders", &fields, 4096)),
        )
        .mount(&lakekeeper)
        .await;
    lakekeeper
}

/// The two engines, each failing every statement with `error`, as the
/// engine words it. `ClickHouse` answers the rewrite's own `system.` lookups
/// with an empty table first.
async fn failing_engines(error: &str) -> (MockServer, MockServer) {
    let clickhouse = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_string_contains("system."))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "meta": [
                { "name": "name", "type": "String" },
                { "name": "type", "type": "String" },
                { "name": "default_kind", "type": "String" },
                { "name": "default_expression", "type": "String" },
            ],
            "data": [],
            "rows": 0,
        })))
        .mount(&clickhouse)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(404).set_body_string(error.to_owned()))
        .mount(&clickhouse)
        .await;
    let trino = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/statement"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "q1",
            "error": { "message": error, "errorCode": 65_536, "errorName": "GENERIC" },
        })))
        .mount(&trino)
        .await;
    (clickhouse, trino)
}

/// `bronze.orders` read at `version`, in the form `engine` reads it.
fn pinned_sql(engine: &str, version: &str) -> String {
    if engine == "trino" {
        format!("SELECT * FROM bronze.orders FOR VERSION AS OF {version}")
    } else {
        format!("SELECT * FROM bronze.orders SETTINGS iceberg_snapshot_id = {version}")
    }
}

/// Runs `sql` on `engine`, which fails it with `error`, in a deployment whose
/// catalog is at `catalog_uri`. Returns what the response said and what the
/// History row kept.
async fn run_failing(
    engine: &str,
    sql: &str,
    error: &str,
    catalog_uri: &str,
) -> (String, Option<String>) {
    let (clickhouse, trino) = failing_engines(error).await;
    let app = app_with(&[
        ("CH_URL", clickhouse.uri()),
        ("TRINO_URL", trino.uri()),
        ("LAKEKEEPER_CATALOG_URI", catalog_uri.to_owned()),
        ("LAKEKEEPER_WAREHOUSE", "default".to_owned()),
        ("LAKEKEEPER_READ_TOKEN_FILE", token_file("read-data-85.jwt")),
    ])
    .await;
    let (status, body) = post_as_author(
        &app,
        "/api/query/run",
        &json!({ "sql": sql, "engine": engine }).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{engine}: {body}");
    let json: Value = serde_json::from_str(&body).expect("json");
    let shown = json["error"].as_str().expect("an error message").to_owned();
    let recorded: Option<String> =
        sqlx::query_scalar("SELECT message FROM query_history ORDER BY at DESC LIMIT 1")
            .fetch_one(&app.pool)
            .await
            .expect("the run's row is recorded");
    (shown, recorded)
}

/// How many requests the catalog received.
async fn requests_to(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .expect("the mock records requests")
        .len()
}

#[tokio::test]
async fn a_run_pinned_to_a_version_the_table_lacks_says_so_on_both_engines() {
    for engine in ["clickhouse", "trino"] {
        let catalog = catalog_holding_orders().await;
        let (shown, recorded) = run_failing(
            engine,
            &pinned_sql(engine, GONE_VERSION),
            UNNAMED_ENGINE_ERROR,
            &catalog.uri(),
        )
        .await;
        assert_fixed_sentence_and_reference(&shown, VERSION_MISSING_SENTENCE);
        assert!(!shown.contains(GONE_VERSION), "{engine}: {shown}");
        assert_eq!(
            recorded.as_deref(),
            Some(shown.as_str()),
            "{engine}: the row says what the response said"
        );
    }
}

#[tokio::test]
async fn a_run_pinned_to_a_version_the_table_holds_keeps_the_default_sentence() {
    for engine in ["clickhouse", "trino"] {
        let catalog = catalog_holding_orders().await;
        let (shown, recorded) = run_failing(
            engine,
            &pinned_sql(engine, "1"),
            UNNAMED_ENGINE_ERROR,
            &catalog.uri(),
        )
        .await;
        assert_fixed_sentence_and_reference(&shown, DEFAULT_SENTENCE);
        assert_eq!(recorded.as_deref(), Some(shown.as_str()), "{engine}");
        assert!(
            requests_to(&catalog).await > 0,
            "{engine}: the catalog was asked"
        );
    }
}

#[tokio::test]
async fn a_run_pinned_while_the_catalog_is_down_keeps_the_default_sentence() {
    for engine in ["clickhouse", "trino"] {
        let (shown, recorded) = run_failing(
            engine,
            &pinned_sql(engine, GONE_VERSION),
            UNNAMED_ENGINE_ERROR,
            DEAD_CATALOG,
        )
        .await;
        assert_fixed_sentence_and_reference(&shown, DEFAULT_SENTENCE);
        assert_eq!(recorded.as_deref(), Some(shown.as_str()), "{engine}");
    }
}

#[tokio::test]
async fn a_run_pinned_to_an_id_over_sixty_four_bits_says_so_without_the_catalog() {
    for engine in ["clickhouse", "trino"] {
        let (shown, recorded) = run_failing(
            engine,
            &pinned_sql(engine, OVERSIZED_VERSION),
            UNNAMED_ENGINE_ERROR,
            DEAD_CATALOG,
        )
        .await;
        assert_fixed_sentence_and_reference(&shown, VERSION_MISSING_SENTENCE);
        assert_eq!(recorded.as_deref(), Some(shown.as_str()), "{engine}");
    }
}

#[tokio::test]
async fn an_unknown_column_with_a_missing_version_keeps_the_column_sentence() {
    let catalog = catalog_holding_orders().await;
    let (shown, recorded) = run_failing(
        "clickhouse",
        &format!("SELECT nope FROM bronze.orders SETTINGS iceberg_snapshot_id = {GONE_VERSION}"),
        ENGINE_ERROR,
        &catalog.uri(),
    )
    .await;
    assert_fixed_sentence_and_reference(&shown, "This query names a column that does not exist.");
    assert_eq!(recorded.as_deref(), Some(shown.as_str()));
    assert_eq!(
        requests_to(&catalog).await,
        0,
        "a cause already named is not checked against the catalog"
    );
}

#[tokio::test]
async fn a_failed_run_with_no_pin_does_not_ask_the_catalog() {
    for engine in ["clickhouse", "trino"] {
        let catalog = catalog_holding_orders().await;
        let (shown, recorded) = run_failing(
            engine,
            "SELECT * FROM bronze.orders",
            UNNAMED_ENGINE_ERROR,
            &catalog.uri(),
        )
        .await;
        assert_fixed_sentence_and_reference(&shown, DEFAULT_SENTENCE);
        assert_eq!(recorded.as_deref(), Some(shown.as_str()), "{engine}");
        assert_eq!(requests_to(&catalog).await, 0, "{engine}");
    }
}
