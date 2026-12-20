//! Integration tests for `AI-38` (`LH-EXTRA-14` / `DATA-67` assistant parity):
//! unified Bronze visibility across the AI Assistant's `DATA MAP`,
//! `list_datasets`, `describe_dataset`, `lakehouse_overview`, and safe SQL
//! querying via `run_sql` (``<ICEBERG_QUERY_DB>.`bronze.<table>` ``) with
//! governance masks, row filters (`__principal_id__`), `"Only these"` table
//! access, and `upload_table_claim` tenant isolation preserved.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::{
    CATALOG_TENANT, TestApp, create_principal_with_permissions, session_cookie_for_user,
    spin_up_with_env,
};
use lakehouse_store::governance::{self, CreatePolicyInput};
use lakehouse_store::uploads::claim_table;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

const OTHER_TENANT: &str = "11111111-1111-4111-8111-000000000002";

fn token_file(name: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(name);
    std::fs::write(&file, "test-token").unwrap();
    std::mem::forget(dir);
    file.to_str().unwrap().to_owned()
}

fn ch_rows(meta: &[(&str, &str)], data: &[Value]) -> ResponseTemplate {
    let meta_json: Vec<Value> = meta
        .iter()
        .map(|(name, ty)| json!({ "name": name, "type": ty }))
        .collect();
    ResponseTemplate::new(200).set_body_json(json!({
        "meta": meta_json,
        "data": data,
        "rows": data.len(),
    }))
}

fn iceberg_table_json(table: &str, fields: &[Value]) -> String {
    let last_column_id = fields.len().max(1);
    json!({
        "metadata-location": format!("s3://lakehouse-warehouse/bronze/{table}/metadata/00001.metadata.json"),
        "metadata": {
            "format-version": 2,
            "table-uuid": "9c12d441-03fe-4bb1-8e5c-b2e7c1a04a3d",
            "location": format!("s3://lakehouse-warehouse/bronze/{table}"),
            "last-sequence-number": 1,
            "last-updated-ms": 1_700_000_000_000_i64,
            "last-column-id": last_column_id,
            "schemas": [
                {
                    "schema-id": 0,
                    "type": "struct",
                    "fields": fields,
                }
            ],
            "current-schema-id": 0,
            "partition-specs": [{ "spec-id": 0, "fields": [] }],
            "default-spec-id": 0,
            "last-partition-id": 999,
            "properties": {},
            "current-snapshot-id": 1,
            "snapshots": [
                {
                    "snapshot-id": 1,
                    "sequence-number": 1,
                    "timestamp-ms": 1_700_000_000_000_i64,
                    "manifest-list": format!("s3://lakehouse-warehouse/bronze/{table}/metadata/snap-1.avro"),
                    "summary": {
                        "operation": "append",
                        "total-records": "2",
                        "total-files-size": "2048",
                    }
                }
            ],
            "metadata-log": [],
            "sort-orders": [{ "order-id": 0, "fields": [] }],
            "default-sort-order-id": 0,
        }
    })
    .to_string()
}

async fn mount_lakekeeper_tables(server: &MockServer, tables: &[(&str, Vec<Value>)]) {
    Mock::given(method("GET"))
        .and(path("/v1/config"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(r#"{"defaults":{},"overrides":{}}"#),
        )
        .mount(server)
        .await;

    let identifiers: Vec<Value> = tables
        .iter()
        .map(|(name, _)| json!({ "namespace": ["bronze"], "name": name }))
        .collect();
    Mock::given(method("GET"))
        .and(path("/v1/namespaces/bronze/tables"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "identifiers": identifiers,
        })))
        .mount(server)
        .await;

    for (name, fields) in tables {
        Mock::given(method("GET"))
            .and(path(format!("/v1/namespaces/bronze/tables/{name}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_string(iceberg_table_json(name, fields)),
            )
            .mount(server)
            .await;
    }
}

async fn mount_failing_lakekeeper(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/v1/config"))
        .respond_with(ResponseTemplate::new(500).set_body_string(
            "upstream lakekeeper-internal.corp:8181 SQLSTATE 42P01 relation missing",
        ))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/namespaces/bronze/tables"))
        .respond_with(ResponseTemplate::new(500).set_body_string(
            "upstream lakekeeper-internal.corp:8181 SQLSTATE 42P01 relation missing",
        ))
        .mount(server)
        .await;
}

async fn member_in_tenant(pool: &PgPool, tenant: &str, permissions: &str) -> Uuid {
    let user = create_principal_with_permissions(pool, permissions).await;
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
        .bind(user)
        .bind(Uuid::parse_str(tenant).unwrap())
        .execute(pool)
        .await
        .unwrap();
    user
}

async fn narrow_user(pool: &PgPool, user: Uuid, grants: &[(&str, &str)]) {
    let roles: Vec<Uuid> =
        sqlx::query_scalar("SELECT role_id FROM app_user_role WHERE user_id = $1")
            .bind(user)
            .fetch_all(pool)
            .await
            .unwrap();
    assert_ne!(roles, Vec::<Uuid>::new());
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

async fn role_name_for(pool: &PgPool, user: Uuid) -> String {
    sqlx::query_scalar(
        "SELECT r.name FROM role r JOIN app_user_role ur ON ur.role_id = r.id WHERE ur.user_id = $1 LIMIT 1",
    )
    .bind(user)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn call_tool(router: &axum::Router, cookie: &str, tool: &str, args: Value) -> Value {
    let req = Request::builder()
        .method("POST")
        .uri("/api/ai/tool")
        .header("content-type", "application/json")
        .header("cookie", cookie)
        .body(Body::from(
            serde_json::to_vec(&json!({ "tool": tool, "args": args, "mode": "ask" })).unwrap(),
        ))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), 4 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn capture_system_prompt(router: &axum::Router, llm: &MockServer, cookie: &str) -> String {
    let before = llm.received_requests().await.unwrap().len();
    let req = Request::builder()
        .method("POST")
        .uri("/api/ai/chat")
        .header("content-type", "application/json")
        .header("cookie", cookie)
        .body(Body::from(
            serde_json::to_vec(&json!({
                "messages": [{ "role": "user", "content": "What tables do we have?" }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let requests = llm.received_requests().await.unwrap();
    assert!(
        requests.len() > before,
        "expected an LLM request to be recorded"
    );
    let latest: Value = serde_json::from_slice(&requests[requests.len() - 1].body).unwrap();
    latest["messages"][0]["content"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn base_env(
    catalog: &MockServer,
    ch: &MockServer,
    llm: Option<&MockServer>,
    iceberg_query_db: Option<&str>,
) -> HashMap<String, String> {
    let mut env = HashMap::new();
    env.insert("CH_URL".to_owned(), ch.uri());
    env.insert("CATALOG_TENANT_ID".to_owned(), CATALOG_TENANT.to_owned());
    env.insert("LAKEKEEPER_CATALOG_URI".to_owned(), catalog.uri());
    env.insert("LAKEKEEPER_WAREHOUSE".to_owned(), "default".to_owned());
    env.insert(
        "LAKEKEEPER_READ_TOKEN_FILE".to_owned(),
        token_file("read.jwt"),
    );
    if let Some(llm) = llm {
        env.insert("LLM_URL".to_owned(), llm.uri());
    }
    if let Some(db) = iceberg_query_db {
        env.insert("ICEBERG_QUERY_DB".to_owned(), db.to_owned());
    }
    env
}

/// Minimal `ClickHouse` responder with one Gold table and empty `bronze_meta`,
/// so every Bronze table in these tests is `Lakekeeper`-only.
#[derive(Clone, Default)]
struct SilverGoldOnlyCh;

impl Respond for SilverGoldOnlyCh {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let sql = String::from_utf8_lossy(&request.body);
        if sql.contains("FROM system.tables") {
            return ch_rows(
                &[
                    ("database", "String"),
                    ("name", "String"),
                    ("total_rows", "UInt64"),
                ],
                &[json!({
                    "database": "serving",
                    "name": "mart_sales",
                    "total_rows": "42",
                })],
            );
        }
        if sql.contains("FROM system.columns") {
            return ch_rows(
                &[
                    ("database", "String"),
                    ("table", "String"),
                    ("name", "String"),
                    ("type", "String"),
                ],
                &[
                    json!({ "database": "serving", "table": "mart_sales", "name": "order_date", "type": "Date" }),
                    json!({ "database": "serving", "table": "mart_sales", "name": "revenue", "type": "Float64" }),
                ],
            );
        }
        ch_rows(&[], &[])
    }
}

// ── 1. DATA MAP visibility, custom ICEBERG_QUERY_DB, tenant & table access ──

#[tokio::test]
async fn data_map_exposes_lakekeeper_bronze_tables_with_sql_ident_and_enforces_scope() {
    let catalog = MockServer::start().await;
    mount_lakekeeper_tables(
        &catalog,
        &[
            (
                "raw_invoices",
                vec![
                    json!({ "id": 1, "name": "invoice_id", "required": true, "type": "long" }),
                    json!({ "id": 2, "name": "customer_email", "required": false, "type": "string" }),
                    json!({ "id": 3, "name": "total_amount", "required": false, "type": "double" }),
                    json!({ "id": 4, "name": "_dlt_load_id", "required": false, "type": "string" }),
                ],
            ),
            (
                "shared_raw",
                vec![json!({ "id": 1, "name": "event_id", "required": true, "type": "long" })],
            ),
            (
                "foreign_upload",
                vec![
                    json!({ "id": 1, "name": "secret_foreign_col", "required": true, "type": "string" }),
                ],
            ),
        ],
    )
    .await;

    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(SilverGoldOnlyCh)
        .mount(&ch)
        .await;

    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{ "message": { "role": "assistant", "content": "ok" } }]
        })))
        .mount(&llm)
        .await;

    let env = base_env(&catalog, &ch, Some(&llm), Some("custom_icecat"));
    let TestApp { router, pool } = spin_up_with_env(&env).await;

    assert!(
        claim_table(
            &pool,
            CATALOG_TENANT.parse::<Uuid>().unwrap(),
            "raw_invoices",
            "up-own",
        )
        .await
        .unwrap()
    );
    assert!(
        claim_table(
            &pool,
            OTHER_TENANT.parse::<Uuid>().unwrap(),
            "foreign_upload",
            "up-foreign",
        )
        .await
        .unwrap()
    );

    let owner = member_in_tenant(&pool, CATALOG_TENANT, "assistant:use, catalog:read").await;
    let owner_cookie = session_cookie_for_user(&pool, owner).await;
    let prompt = capture_system_prompt(&router, &llm, &owner_cookie).await;

    assert!(
        prompt.contains("BRONZE (Iceberg raw tables"),
        "DATA MAP should include Bronze heading: {prompt}"
    );
    assert!(
        prompt.contains("custom_icecat.`bronze.raw_invoices`"),
        "DATA MAP should show configured ICEBERG_QUERY_DB identifier: {prompt}"
    );
    assert!(
        prompt.contains("custom_icecat.`bronze.shared_raw`"),
        "DATA MAP should show unclaimed shared Bronze table: {prompt}"
    );
    assert!(
        prompt.contains("invoice_id")
            && prompt.contains("customer_email")
            && prompt.contains("total_amount"),
        "DATA MAP should include Iceberg columns: {prompt}"
    );
    assert!(
        !prompt.contains("_dlt_load_id"),
        "DATA MAP must strip internal _dlt_* columns: {prompt}"
    );
    assert!(
        !prompt.contains("foreign_upload") && !prompt.contains("secret_foreign_col"),
        "DATA MAP must never leak another tenant's Bronze table: {prompt}"
    );

    // Narrowed "Only these" caller allowed only `serving.mart_sales`.
    let narrowed = member_in_tenant(&pool, CATALOG_TENANT, "assistant:use, catalog:read").await;
    narrow_user(&pool, narrowed, &[("serving", "mart_sales")]).await;
    let narrowed_cookie = session_cookie_for_user(&pool, narrowed).await;
    let narrowed_prompt = capture_system_prompt(&router, &llm, &narrowed_cookie).await;

    assert!(
        narrowed_prompt.contains("serving.mart_sales"),
        "allowed Gold table remains visible: {narrowed_prompt}"
    );
    for hidden in ["raw_invoices", "shared_raw", "foreign_upload"] {
        assert!(
            !narrowed_prompt.contains(hidden),
            "Only-these role must not see Bronze table {hidden}: {narrowed_prompt}"
        );
    }
}

/// `GOV-29` (`LH-GOV-7-02`, `LH-GOV-7-04`): a caller behind a row filter on
/// `serving.mart_sales` sees no physical `total_rows` in the DATA MAP or in
/// the assistant's mart/list tools; an unfiltered caller would still see the
/// measured count.
#[tokio::test]
async fn data_map_and_mart_tools_withhold_a_row_filtered_marts_count() {
    let catalog = MockServer::start().await;
    mount_lakekeeper_tables(&catalog, &[]).await;

    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(SilverGoldOnlyCh)
        .mount(&ch)
        .await;

    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{ "message": { "role": "assistant", "content": "ok" } }]
        })))
        .mount(&llm)
        .await;

    let env = base_env(&catalog, &ch, Some(&llm), None);
    let TestApp { router, pool } = spin_up_with_env(&env).await;

    let analyst = member_in_tenant(
        &pool,
        CATALOG_TENANT,
        "assistant:use, catalog:read, dashboard:read, query:read",
    )
    .await;
    narrow_user(&pool, analyst, &[("serving", "mart_sales")]).await;
    let analyst_role = role_name_for(&pool, analyst).await;
    governance::create_policy(
        &pool,
        &CreatePolicyInput {
            name: "gov29-mart-row-filter".to_owned(),
            kind: "Row filter".to_owned(),
            subjects: analyst_role.clone(),
            resources: "serving.mart_sales".to_owned(),
            effect: "Permit with obligation".to_owned(),
            conditions: Some(
                json!({
                    "roles": [analyst_role],
                    "table": "serving.mart_sales",
                    "rowFilter": "revenue > 0",
                })
                .to_string(),
            ),
            activate: true,
            owner: None,
        },
    )
    .await
    .unwrap();
    let cookie = session_cookie_for_user(&pool, analyst).await;

    let prompt = capture_system_prompt(&router, &llm, &cookie).await;
    assert!(
        prompt.contains("serving.mart_sales (row count hidden (a row filter applies))"),
        "DATA MAP must withhold the pre-filter row count: {prompt}"
    );
    assert!(
        !prompt.contains("42 rows"),
        "DATA MAP must not reveal the raw row count: {prompt}"
    );

    let described = call_tool(&router, &cookie, "describe_mart", json!({})).await;
    assert_eq!(
        described["result"]["marts"][0]["mart"],
        json!("mart_sales"),
        "{described}"
    );
    assert_eq!(
        described["result"]["marts"][0]["rows"],
        Value::Null,
        "{described}"
    );
    assert_eq!(
        described["result"]["marts"][0]["countsWithheld"],
        json!("row_filter"),
        "{described}"
    );

    let suggested = call_tool(&router, &cookie, "suggest_dashboard", json!({})).await;
    assert_eq!(
        suggested["result"]["marts"][0]["mart"],
        json!("mart_sales"),
        "{suggested}"
    );
    assert_eq!(
        suggested["result"]["marts"][0]["rows"],
        Value::Null,
        "{suggested}"
    );
    assert_eq!(
        suggested["result"]["marts"][0]["countsWithheld"],
        json!("row_filter"),
        "{suggested}"
    );

    let overview = call_tool(&router, &cookie, "lakehouse_overview", json!({})).await;
    let gold = overview["result"]["gold"]["tables"]
        .as_array()
        .expect("gold tables");
    let mart = gold
        .iter()
        .find(|t| t["table"] == json!("serving.mart_sales"))
        .unwrap_or_else(|| panic!("serving.mart_sales missing from overview: {overview}"));
    assert_eq!(mart["rows"], Value::Null, "{overview}");
    assert_eq!(mart["countsWithheld"], json!("row_filter"), "{overview}");
}

// ── 2. DATA MAP graceful degradation (SEC-11 safe) ──────────────────────────

#[tokio::test]
async fn data_map_degrades_gracefully_when_lakekeeper_is_unreachable() {
    let catalog = MockServer::start().await;
    mount_failing_lakekeeper(&catalog).await;

    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(SilverGoldOnlyCh)
        .mount(&ch)
        .await;

    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{ "message": { "role": "assistant", "content": "ok" } }]
        })))
        .mount(&llm)
        .await;

    let env = base_env(&catalog, &ch, Some(&llm), None);
    let TestApp { router, pool } = spin_up_with_env(&env).await;

    let owner = member_in_tenant(&pool, CATALOG_TENANT, "assistant:use, catalog:read").await;
    let cookie = session_cookie_for_user(&pool, owner).await;
    let prompt = capture_system_prompt(&router, &llm, &cookie).await;

    assert!(
        prompt.contains("serving.mart_sales"),
        "Silver/Gold map stays intact when Lakekeeper is unreachable: {prompt}"
    );
    assert!(
        prompt.contains("Bronze Iceberg catalog could not be reached"),
        "DATA MAP should disclose partial Bronze listing honestly: {prompt}"
    );
    for leaked in ["lakekeeper-internal.corp", "SQLSTATE", "42P01"] {
        assert!(
            !prompt.contains(leaked),
            "SEC-11: upstream error text {leaked} must not leak into prompt: {prompt}"
        );
    }
}

// ── 3. list_datasets & describe_dataset for Lakekeeper-only Bronze ──────────

#[tokio::test]
async fn list_datasets_and_describe_dataset_include_lakekeeper_bronze_and_enforce_scope() {
    let catalog = MockServer::start().await;
    mount_lakekeeper_tables(
        &catalog,
        &[
            (
                "raw_invoices",
                vec![
                    json!({ "id": 1, "name": "invoice_id", "required": true, "type": "long" }),
                    json!({ "id": 2, "name": "customer_email", "required": false, "type": "string" }),
                    json!({ "id": 3, "name": "_dlt_id", "required": false, "type": "string" }),
                ],
            ),
            (
                "foreign_upload",
                vec![
                    json!({ "id": 1, "name": "secret_foreign_col", "required": true, "type": "string" }),
                ],
            ),
        ],
    )
    .await;

    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(SilverGoldOnlyCh)
        .mount(&ch)
        .await;

    let env = base_env(&catalog, &ch, None, None);
    let TestApp { router, pool } = spin_up_with_env(&env).await;

    assert!(
        claim_table(
            &pool,
            CATALOG_TENANT.parse::<Uuid>().unwrap(),
            "raw_invoices",
            "up-own",
        )
        .await
        .unwrap()
    );
    assert!(
        claim_table(
            &pool,
            OTHER_TENANT.parse::<Uuid>().unwrap(),
            "foreign_upload",
            "up-foreign",
        )
        .await
        .unwrap()
    );

    let owner = member_in_tenant(&pool, CATALOG_TENANT, "assistant:use, catalog:read").await;
    let owner_cookie = session_cookie_for_user(&pool, owner).await;

    // list_datasets shows Lakekeeper-only Bronze table with default icecat_api sqlTable.
    let listed = call_tool(&router, &owner_cookie, "list_datasets", json!({})).await;
    let datasets = listed["result"]["datasets"].as_array().unwrap();
    let inv = datasets
        .iter()
        .find(|d| d["slug"] == json!("raw-invoices"))
        .unwrap_or_else(|| panic!("raw-invoices missing from list_datasets: {listed}"));
    assert_eq!(inv["tableName"], json!("raw_invoices"));
    assert_eq!(inv["layer"], json!("bronze"));
    assert_eq!(inv["sqlTable"], json!("icecat_api.`bronze.raw_invoices`"));
    assert!(
        !listed.to_string().contains("foreign_upload")
            && !listed.to_string().contains("foreign-upload"),
        "foreign tenant upload must not appear in list_datasets: {listed}"
    );

    // Keyword filter matches Lakekeeper-only Bronze table.
    let filtered = call_tool(
        &router,
        &owner_cookie,
        "list_datasets",
        json!({ "query": "invoices" }),
    )
    .await;
    assert_eq!(filtered["result"]["total"], json!(1), "{filtered}");
    assert_eq!(
        filtered["result"]["datasets"][0]["slug"],
        json!("raw-invoices")
    );

    // describe_dataset resolves by slug, `bronze.<table>`, and raw table name.
    for ident in ["raw-invoices", "bronze.raw_invoices", "raw_invoices"] {
        let described = call_tool(
            &router,
            &owner_cookie,
            "describe_dataset",
            json!({ "slug": ident }),
        )
        .await;
        assert_eq!(
            described["result"]["tableName"],
            json!("raw_invoices"),
            "ident={ident}: {described}"
        );
        assert_eq!(
            described["result"]["sqlTable"],
            json!("icecat_api.`bronze.raw_invoices`"),
            "ident={ident}: {described}"
        );
        assert_eq!(
            described["result"]["layers"]["bronze"]["sqlTable"],
            json!("icecat_api.`bronze.raw_invoices`"),
            "ident={ident}: {described}"
        );
        let col_names: Vec<&str> = described["result"]["columns"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["name"].as_str())
            .collect();
        assert_eq!(col_names, vec!["invoice_id", "customer_email"]);
        assert!(
            !described.to_string().contains("_dlt_id"),
            "internal _dlt_* columns must be omitted: {described}"
        );
    }

    // Wrong-tenant Bronze table is refused with the same "no dataset ..."
    // message as a nonexistent dataset (no existence oracle, no column leak).
    for foreign_ident in ["foreign-upload", "bronze.foreign_upload", "foreign_upload"] {
        let refused = call_tool(
            &router,
            &owner_cookie,
            "describe_dataset",
            json!({ "slug": foreign_ident }),
        )
        .await;
        assert_eq!(
            refused["result"]["error"],
            json!(format!(
                "no dataset with slug '{foreign_ident}'; call list_datasets for the slugs"
            )),
            "foreign_ident={foreign_ident}: {refused}"
        );
        assert!(
            !refused.to_string().contains("secret_foreign_col"),
            "must never leak foreign columns: {refused}"
        );
    }

    // Narrowed "Only these" caller without bronze grant gets the exact same refusal
    // as a non-existent dataset (no existence oracle).
    let narrowed = member_in_tenant(&pool, CATALOG_TENANT, "assistant:use, catalog:read").await;
    narrow_user(&pool, narrowed, &[("serving", "mart_sales")]).await;
    let narrowed_cookie = session_cookie_for_user(&pool, narrowed).await;

    let narrowed_list = call_tool(&router, &narrowed_cookie, "list_datasets", json!({})).await;
    assert_eq!(
        narrowed_list["result"]["total"],
        json!(0),
        "{narrowed_list}"
    );

    let hidden_desc = call_tool(
        &router,
        &narrowed_cookie,
        "describe_dataset",
        json!({ "slug": "raw-invoices" }),
    )
    .await;
    let missing_desc = call_tool(
        &router,
        &narrowed_cookie,
        "describe_dataset",
        json!({ "slug": "no-such-table" }),
    )
    .await;
    assert_eq!(
        hidden_desc["result"]["error"]
            .as_str()
            .map(|s| s.replace("raw-invoices", "<id>")),
        missing_desc["result"]["error"]
            .as_str()
            .map(|s| s.replace("no-such-table", "<id>")),
        "hidden and nonexistent Bronze datasets must return identical error shape: hidden={hidden_desc} missing={missing_desc}"
    );
    assert!(!hidden_desc.to_string().contains("customer_email"));
}

// ── 4. lakehouse_overview unified Bronze + partial degradation ──────────────

#[tokio::test]
async fn lakehouse_overview_reflects_unified_bronze_and_degrades_honestly() {
    let catalog = MockServer::start().await;
    mount_lakekeeper_tables(
        &catalog,
        &[
            (
                "raw_invoices",
                vec![json!({ "id": 1, "name": "invoice_id", "required": true, "type": "long" })],
            ),
            (
                "foreign_upload",
                vec![json!({ "id": 1, "name": "secret_col", "required": true, "type": "string" })],
            ),
        ],
    )
    .await;

    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(SilverGoldOnlyCh)
        .mount(&ch)
        .await;

    let env = base_env(&catalog, &ch, None, Some("icecat_api"));
    let TestApp { router, pool } = spin_up_with_env(&env).await;

    assert!(
        claim_table(
            &pool,
            CATALOG_TENANT.parse::<Uuid>().unwrap(),
            "raw_invoices",
            "up-own",
        )
        .await
        .unwrap()
    );
    assert!(
        claim_table(
            &pool,
            OTHER_TENANT.parse::<Uuid>().unwrap(),
            "foreign_upload",
            "up-foreign",
        )
        .await
        .unwrap()
    );

    let owner = member_in_tenant(&pool, CATALOG_TENANT, "assistant:use, catalog:read").await;
    let owner_cookie = session_cookie_for_user(&pool, owner).await;
    let overview = call_tool(&router, &owner_cookie, "lakehouse_overview", json!({})).await;
    assert_eq!(
        overview["result"]["bronze"]["count"],
        json!(1),
        "{overview}"
    );
    assert_eq!(
        overview["result"]["bronze"]["datasets"][0]["slug"],
        json!("raw-invoices")
    );
    assert_eq!(
        overview["result"]["bronze"]["datasets"][0]["sqlTable"],
        json!("icecat_api.`bronze.raw_invoices`")
    );
    assert!(!overview.to_string().contains("foreign_upload"));

    // Narrowed caller without Bronze grant sees count 0.
    let narrowed = member_in_tenant(&pool, CATALOG_TENANT, "assistant:use, catalog:read").await;
    narrow_user(&pool, narrowed, &[("serving", "mart_sales")]).await;
    let narrowed_cookie = session_cookie_for_user(&pool, narrowed).await;
    let narrowed_overview =
        call_tool(&router, &narrowed_cookie, "lakehouse_overview", json!({})).await;
    assert_eq!(
        narrowed_overview["result"]["bronze"]["count"],
        json!(0),
        "{narrowed_overview}"
    );

    // Partial degradation when Lakekeeper fails.
    let dead_catalog = MockServer::start().await;
    mount_failing_lakekeeper(&dead_catalog).await;
    let env_dead = base_env(&dead_catalog, &ch, None, Some("icecat_api"));
    let TestApp {
        router: dead_router,
        pool: dead_pool,
    } = spin_up_with_env(&env_dead).await;
    let dead_owner =
        member_in_tenant(&dead_pool, CATALOG_TENANT, "assistant:use, catalog:read").await;
    let dead_cookie = session_cookie_for_user(&dead_pool, dead_owner).await;
    let partial = call_tool(&dead_router, &dead_cookie, "lakehouse_overview", json!({})).await;
    assert_eq!(
        partial["result"]["bronze"]["bronzeListing"],
        json!("partial"),
        "{partial}"
    );
    assert!(
        partial["result"]["bronze"]["note"]
            .as_str()
            .unwrap_or_default()
            .contains("Bronze Iceberg catalog could not be reached"),
        "partial overview should include honest note: {partial}"
    );
    assert!(!partial.to_string().contains("lakekeeper-internal.corp"));
    assert!(!partial.to_string().contains("SQLSTATE"));
}

// ── 5. run_sql on icecat_api.`bronze.<table>` with masks, RLS, access, tenant

#[derive(Clone, Default)]
struct RecordingIcebergCh {
    statements: Arc<Mutex<Vec<String>>>,
}

impl RecordingIcebergCh {
    fn statements(&self) -> Vec<String> {
        self.statements.lock().unwrap().clone()
    }

    fn clear(&self) {
        self.statements.lock().unwrap().clear();
    }
}

impl Respond for RecordingIcebergCh {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let sql = String::from_utf8_lossy(&request.body).into_owned();
        self.statements.lock().unwrap().push(sql.clone());

        if sql.starts_with("EXPLAIN AST") {
            return ResponseTemplate::new(200)
                .set_body_string("SelectWithUnionQuery (children 1)\n ExpressionList\n");
        }
        if sql.contains("DESCRIBE TABLE icecat_api.`bronze.raw_invoices`") {
            return ch_rows(
                &[("name", "String"), ("type", "String")],
                &[
                    json!({ "name": "id", "type": "Int64" }),
                    json!({ "name": "customer_email", "type": "String" }),
                    json!({ "name": "owner_user_id", "type": "String" }),
                    json!({ "name": "total_amount", "type": "Float64" }),
                ],
            );
        }
        if sql.contains("FROM system.columns") || sql.contains("FROM system.tables") {
            return ch_rows(&[], &[]);
        }
        if sql.contains("icecat_api.`bronze.raw_invoices`") {
            return ch_rows(
                &[
                    ("id", "Int64"),
                    ("customer_email", "String"),
                    ("owner_user_id", "String"),
                    ("total_amount", "Float64"),
                ],
                &[json!({
                    "id": 1,
                    "customer_email": "a***@example.com",
                    "owner_user_id": "self",
                    "total_amount": 120.5,
                })],
            );
        }
        ch_rows(&[], &[])
    }
}

#[tokio::test]
async fn run_sql_on_iceberg_bronze_enforces_masks_rls_table_access_and_tenant_scope() {
    let catalog = MockServer::start().await;
    mount_lakekeeper_tables(&catalog, &[]).await;

    let ch_mock = RecordingIcebergCh::default();
    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ch_mock.clone())
        .mount(&ch)
        .await;

    let env = base_env(&catalog, &ch, None, Some("icecat_api"));
    let TestApp { router, pool } = spin_up_with_env(&env).await;

    assert!(
        claim_table(
            &pool,
            CATALOG_TENANT.parse::<Uuid>().unwrap(),
            "raw_invoices",
            "up-own",
        )
        .await
        .unwrap()
    );
    assert!(
        claim_table(
            &pool,
            OTHER_TENANT.parse::<Uuid>().unwrap(),
            "foreign_upload",
            "up-foreign",
        )
        .await
        .unwrap()
    );

    // Case A: Authorized analyst with explicit grant on `bronze.raw_invoices`,
    // plus BOTH a column mask on `customer_email` AND a row filter using `__principal_id__`.
    let analyst = member_in_tenant(&pool, CATALOG_TENANT, "assistant:use, query:read").await;
    narrow_user(&pool, analyst, &[("bronze", "raw_invoices")]).await;
    let analyst_role = role_name_for(&pool, analyst).await;

    governance::create_policy(
        &pool,
        &CreatePolicyInput {
            name: "ai38-bronze-mask-and-rls".to_owned(),
            kind: "Row filter".to_owned(),
            subjects: analyst_role.clone(),
            resources: "bronze.raw_invoices".to_owned(),
            effect: "Permit with obligation".to_owned(),
            conditions: Some(
                json!({
                    "roles": [analyst_role],
                    "table": "bronze.raw_invoices",
                    "mask": ["customer_email"],
                    "rowFilter": "owner_user_id = __principal_id__",
                })
                .to_string(),
            ),
            activate: true,
            owner: None,
        },
    )
    .await
    .unwrap();

    let analyst_cookie = session_cookie_for_user(&pool, analyst).await;
    ch_mock.clear();

    let res = call_tool(
        &router,
        &analyst_cookie,
        "run_sql",
        json!({ "sql": "SELECT * FROM icecat_api.`bronze.raw_invoices`" }),
    )
    .await;
    assert_eq!(res["outcome"], json!("executed"), "{res}");
    assert!(
        res["result"].get("error").is_none(),
        "authorized Bronze run_sql must succeed: {res}"
    );

    let executed: Vec<String> = ch_mock
        .statements()
        .into_iter()
        .filter(|s| {
            !s.starts_with("EXPLAIN AST") && !s.contains("DESCRIBE TABLE") && !s.contains("system.")
        })
        .collect();
    assert!(
        !executed.is_empty(),
        "expected final SELECT sent to ClickHouse: {:?}",
        ch_mock.statements()
    );
    let final_sql = &executed[0];
    assert!(
        final_sql.contains("icecat_api.`bronze.raw_invoices`"),
        "must query Iceberg Bronze table: {final_sql}"
    );
    assert!(
        final_sql.contains("replaceRegexpOne(toString(`customer_email`)"),
        "column mask must be enforced on Bronze Iceberg query: {final_sql}"
    );
    assert!(
        final_sql.contains(&analyst.to_string()),
        "__principal_id__ row filter must be expanded to caller UUID ({analyst}): {final_sql}"
    );

    // Case B: Narrowed "Only these" caller WITHOUT `bronze.raw_invoices` grant
    // is refused BEFORE any ClickHouse query is sent.
    let blocked = member_in_tenant(&pool, CATALOG_TENANT, "assistant:use, query:read").await;
    narrow_user(&pool, blocked, &[("serving", "mart_sales")]).await;
    let blocked_cookie = session_cookie_for_user(&pool, blocked).await;
    ch_mock.clear();

    let blocked_res = call_tool(
        &router,
        &blocked_cookie,
        "run_sql",
        json!({ "sql": "SELECT * FROM icecat_api.`bronze.raw_invoices`" }),
    )
    .await;
    assert_eq!(
        blocked_res["result"]["error"],
        json!("Table not found or not available to your organisation: bronze.raw_invoices"),
        "{blocked_res}"
    );
    assert!(
        ch_mock.statements().is_empty(),
        "forbidden table_access read must send ZERO queries to ClickHouse: {:?}",
        ch_mock.statements()
    );

    // Case C: Wrong-tenant caller querying another tenant's claimed Bronze table
    // is refused BEFORE any ClickHouse query is sent.
    let tenant_reader = member_in_tenant(&pool, CATALOG_TENANT, "assistant:use, query:read").await;
    let tenant_cookie = session_cookie_for_user(&pool, tenant_reader).await;
    ch_mock.clear();

    let foreign_res = call_tool(
        &router,
        &tenant_cookie,
        "run_sql",
        json!({ "sql": "SELECT * FROM icecat_api.`bronze.foreign_upload`" }),
    )
    .await;
    assert_eq!(
        foreign_res["result"]["error"],
        json!("Table not found or not available to your organisation: bronze.foreign_upload"),
        "{foreign_res}"
    );
    assert!(
        ch_mock.statements().is_empty(),
        "wrong-tenant Bronze query must send ZERO queries to ClickHouse: {:?}",
        ch_mock.statements()
    );
}
