//! Integration tests for `DATA-67` (Track B, Root Cause B of `LH-GOV-6-04` /
//! `LH-EXTRA-14`): `Lakekeeper`'s `bronze` namespace is the authoritative
//! inventory of Bronze `Iceberg` tables rather than `ClickHouse`'s
//! `bronze_meta.dataset_catalog` registry.
//!
//! Covers:
//! 1. An unregistered `Lakekeeper` table (no `bronze_meta` row) appears in
//!    `GET /api/catalog`, `GET /api/catalog/query`, search (`?q=` by table name
//!    and by `Iceberg` column name), `GET /api/catalog/{slug}` and
//!    `GET /api/catalog/bronze.{table}` (with `rows: null` and `Iceberg` schema
//!    columns minus `_dlt_*`), `/sample`, and `/profile`, and respects narrowed
//!    role table access (`GOV-7`).
//! 2. When `Lakekeeper` is unreachable, catalog list/query/search degrade
//!    gracefully to `bronze_meta` rows and emit `"bronzeListing": "partial"`.
//! 3. `upload_table_claim` tenant scoping hides another tenant's claimed
//!    unregistered `Lakekeeper` table from non-`*:*` callers across list,
//!    query, search, detail, and sample, while `*:*` sees all tables.
//! 4. Settling a completed file upload invalidates the catalog search cache
//!    immediately so newly loaded tables appear in `?q=` search without
//!    waiting for the 30-second TTL.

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
use lakehouse_store::uploads::{self, LoadMode, NewUpload};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

const OTHER_TENANT: &str = "11111111-1111-4111-8111-000000000002";

pub(crate) fn token_file(name: &str) -> String {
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

pub(crate) fn iceberg_table_json(table: &str, fields: &[Value], total_files_size: u64) -> String {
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
                        "total-files-size": total_files_size.to_string(),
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

pub(crate) async fn mount_lakekeeper_config(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/v1/config"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(r#"{"defaults":{},"overrides":{}}"#),
        )
        .mount(server)
        .await;
}

async fn get_json(
    router: &axum::Router,
    uri: &str,
    cookie: &str,
    tenant: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("GET")
        .uri(uri)
        .header("cookie", cookie);
    if let Some(t) = tenant {
        builder = builder.header("x-tenant", t);
    }
    let resp = router
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 4 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn admin_cookie(pool: &PgPool) -> String {
    let user = create_principal_with_permissions(pool, "*:*").await;
    session_cookie_for_user(pool, user).await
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

fn asset_ids(body: &Value) -> Vec<String> {
    body["assets"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|a| a["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

// ── 1. Unregistered Lakekeeper table end-to-end ──────────────────────────

struct UnregisteredCh;

impl Respond for UnregisteredCh {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let sql = String::from_utf8_lossy(&request.body);
        if sql.contains("DESCRIBE TABLE") && sql.contains("bronze.raw_invoices") {
            return ch_rows(
                &[("name", "String"), ("type", "String")],
                &[
                    json!({ "name": "id", "type": "Int64" }),
                    json!({ "name": "invoice_code", "type": "String" }),
                    json!({ "name": "total_amount", "type": "Float64" }),
                ],
            );
        }
        if sql.contains("AS __rows") && sql.contains("bronze.raw_invoices") {
            return ch_rows(
                &[
                    ("__rows", "UInt64"),
                    ("c0_nulls", "UInt64"),
                    ("c0_distinct", "UInt64"),
                    ("c0_min", "String"),
                    ("c0_max", "String"),
                    (
                        "c0_top",
                        "Array(Tuple(item Int64, count UInt64, error UInt64))",
                    ),
                    ("c1_nulls", "UInt64"),
                    ("c1_distinct", "UInt64"),
                    (
                        "c1_top",
                        "Array(Tuple(item String, count UInt64, error UInt64))",
                    ),
                    ("c2_nulls", "UInt64"),
                    ("c2_distinct", "UInt64"),
                    ("c2_min", "String"),
                    ("c2_max", "String"),
                    (
                        "c2_top",
                        "Array(Tuple(item Float64, count UInt64, error UInt64))",
                    ),
                ],
                &[json!({
                    "__rows": "2",
                    "c0_nulls": "0",
                    "c0_distinct": "2",
                    "c0_min": "1",
                    "c0_max": "2",
                    "c0_top": [],
                    "c1_nulls": "0",
                    "c1_distinct": "2",
                    "c1_top": [{ "item": "INV-001", "count": 1, "error": 0 }],
                    "c2_nulls": "0",
                    "c2_distinct": "2",
                    "c2_min": "10.5",
                    "c2_max": "25.0",
                    "c2_top": [],
                })],
            );
        }
        if sql.contains("FROM icecat_api.`bronze.raw_invoices`") {
            return ch_rows(
                &[
                    ("id", "Int64"),
                    ("invoice_code", "String"),
                    ("total_amount", "Float64"),
                ],
                &[
                    json!({ "id": "1", "invoice_code": "INV-001", "total_amount": 10.5 }),
                    json!({ "id": "2", "invoice_code": "INV-002", "total_amount": 25.0 }),
                ],
            );
        }
        ch_rows(&[], &[])
    }
}

async fn start_unregistered_stack() -> (MockServer, MockServer, TestApp) {
    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(UnregisteredCh)
        .mount(&ch)
        .await;

    let lk = MockServer::start().await;
    mount_lakekeeper_config(&lk).await;
    Mock::given(method("GET"))
        .and(path("/v1/namespaces/bronze/tables"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "identifiers": [{ "namespace": ["bronze"], "name": "raw_invoices" }]
        })))
        .mount(&lk)
        .await;
    let fields = vec![
        json!({ "id": 1, "name": "id", "required": true, "type": "long" }),
        json!({ "id": 2, "name": "invoice_code", "required": false, "type": "string" }),
        json!({ "id": 3, "name": "total_amount", "required": false, "type": "double" }),
        json!({ "id": 4, "name": "_dlt_load_id", "required": false, "type": "string" }),
    ];
    Mock::given(method("GET"))
        .and(path("/v1/namespaces/bronze/tables/raw_invoices"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(iceberg_table_json(
                "raw_invoices",
                &fields,
                4096,
            )),
        )
        .mount(&lk)
        .await;

    let env = HashMap::from([
        ("CH_URL".to_owned(), ch.uri()),
        ("LAKEKEEPER_CATALOG_URI".to_owned(), lk.uri()),
        ("LAKEKEEPER_WAREHOUSE".to_owned(), "default".to_owned()),
        (
            "LAKEKEEPER_READ_TOKEN_FILE".to_owned(),
            token_file("read-unreg.jwt"),
        ),
        ("CATALOG_TENANT_ID".to_owned(), CATALOG_TENANT.to_owned()),
        ("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned()),
    ]);
    let app = spin_up_with_env(&env).await;
    (ch, lk, app)
}

async fn assert_narrowed_role_gating(router: &axum::Router, pool: &PgPool) {
    let allowed_user = member_in_tenant(pool, CATALOG_TENANT, "catalog:read, query:read").await;
    narrow_user(pool, allowed_user, &[("bronze", "raw_invoices")]).await;
    let allowed_cookie = session_cookie_for_user(pool, allowed_user).await;

    let (status, allowed_list) = get_json(
        router,
        "/api/catalog",
        &allowed_cookie,
        Some(CATALOG_TENANT),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{allowed_list}");
    assert!(asset_ids(&allowed_list).contains(&"raw-invoices".to_owned()));

    for allowed_uri in [
        "/api/catalog/raw-invoices",
        "/api/catalog/raw-invoices/sample",
        "/api/catalog/raw-invoices/profile",
    ] {
        let (status, _) =
            get_json(router, allowed_uri, &allowed_cookie, Some(CATALOG_TENANT)).await;
        assert_eq!(status, StatusCode::OK, "expected 200 on {allowed_uri}");
    }

    let denied_user = member_in_tenant(pool, CATALOG_TENANT, "catalog:read, query:read").await;
    narrow_user(pool, denied_user, &[("bronze", "other_table")]).await;
    let denied_cookie = session_cookie_for_user(pool, denied_user).await;

    let (status, denied_list) =
        get_json(router, "/api/catalog", &denied_cookie, Some(CATALOG_TENANT)).await;
    assert_eq!(status, StatusCode::OK, "{denied_list}");
    assert!(!asset_ids(&denied_list).contains(&"raw-invoices".to_owned()));

    for denied_uri in [
        "/api/catalog/raw-invoices",
        "/api/catalog/bronze.raw_invoices",
        "/api/catalog/raw-invoices/sample",
        "/api/catalog/raw-invoices/profile",
    ] {
        let (status, _) = get_json(router, denied_uri, &denied_cookie, Some(CATALOG_TENANT)).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "expected 404 on {denied_uri}"
        );
    }
}

#[tokio::test]
async fn unregistered_lakekeeper_table_is_listed_searchable_detailed_profiled_sampled_and_role_gated()
 {
    let (_ch, _lk, TestApp { router, pool }) = start_unregistered_stack().await;
    let admin = admin_cookie(&pool).await;

    // 1. Catalog listing includes the unregistered Lakekeeper table with rows: null.
    let (status, listed) = get_json(&router, "/api/catalog", &admin, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert!(listed.get("bronzeListing").is_none(), "{listed}");
    let inv = listed["assets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "raw-invoices")
        .unwrap_or_else(|| panic!("raw-invoices missing from catalog list: {listed}"));
    assert_eq!(inv["tableKey"], json!("bronze.raw_invoices"));
    assert_eq!(inv["layer"], json!("raw"));
    assert_eq!(inv["namespace"], json!("primer"));
    assert_eq!(
        inv["rows"],
        Value::Null,
        "never fabricate 0 for unmeasured rows"
    );
    assert_eq!(inv["columnCount"], json!(3));
    assert_eq!(inv["sizeBytes"], json!(4096));

    // 2. Paginated catalog query endpoint also returns it.
    let (status, queried) = get_json(&router, "/api/catalog/query", &admin, None).await;
    assert_eq!(status, StatusCode::OK, "{queried}");
    assert!(
        queried["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["id"] == "raw-invoices" && a["rows"].is_null()),
        "raw-invoices missing from /api/catalog/query: {queried}"
    );

    // 3. Search finds it by table name and by Iceberg schema column name.
    for query_uri in ["/api/catalog?q=raw_invoices", "/api/catalog?q=invoice_code"] {
        let (status, found) = get_json(&router, query_uri, &admin, None).await;
        assert_eq!(status, StatusCode::OK, "{query_uri}: {found}");
        assert!(
            asset_ids(&found).contains(&"raw-invoices".to_owned()),
            "{query_uri} did not match raw-invoices: {found}"
        );
    }

    // 4. Asset detail works by slug and by bronze.<table>, returning rows: null + Iceberg columns.
    for path_id in ["raw-invoices", "bronze.raw_invoices"] {
        let (status, detail) =
            get_json(&router, &format!("/api/catalog/{path_id}"), &admin, None).await;
        assert_eq!(status, StatusCode::OK, "detail for {path_id}: {detail}");
        assert_eq!(detail["id"], json!("raw-invoices"));
        assert_eq!(detail["tableKey"], json!("bronze.raw_invoices"));
        assert_eq!(detail["rows"], Value::Null);
        let col_names: Vec<&str> = detail["schema"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["name"].as_str())
            .collect();
        assert_eq!(col_names, vec!["id", "invoice_code", "total_amount"]);
    }

    // 5. Sample and profile resolve the unregistered table via bronze_inventory::resolve.
    let (status, sample) =
        get_json(&router, "/api/catalog/raw-invoices/sample", &admin, None).await;
    assert_eq!(status, StatusCode::OK, "{sample}");
    assert_eq!(sample["rows"].as_array().unwrap().len(), 2);

    let (status, profile) =
        get_json(&router, "/api/catalog/raw-invoices/profile", &admin, None).await;
    assert_eq!(status, StatusCode::OK, "{profile}");
    assert_eq!(profile["supported"], json!(true));
    assert_eq!(profile["source"], json!("bronze.raw_invoices"));
    assert_eq!(profile["sourceKind"], json!("iceberg"));
    assert_eq!(profile["rowsProfiled"], json!(2));

    // 6. Narrowed role table-access gating (`ensure_asset_readable`).
    assert_narrowed_role_gating(&router, &pool).await;
}

// ── 2. Graceful degradation when Lakekeeper is unreachable ───────────────

#[tokio::test]
async fn lakekeeper_unreachable_falls_back_to_bronze_meta_with_partial_signal() {
    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_string_contains("bronze_meta.dataset_catalog"))
        .respond_with(ch_rows(
            &[
                ("slug", "String"),
                ("title", "String"),
                ("description", "String"),
                ("tier", "String"),
                ("table_name", "String"),
                ("source_system", "String"),
                ("owner", "String"),
                ("tags", "Array(String)"),
            ],
            &[json!({
                "slug": "registered-orders",
                "title": "Registered Orders",
                "description": "Fallback Bronze registry row",
                "tier": "primer",
                "table_name": "registered_orders",
                "source_system": "erp",
                "owner": "Data Team",
                "tags": ["orders"],
            })],
        ))
        .with_priority(1)
        .mount(&ch)
        .await;
    Mock::given(method("POST"))
        .respond_with(ch_rows(&[], &[]))
        .mount(&ch)
        .await;

    let lk = MockServer::start().await;
    mount_lakekeeper_config(&lk).await;
    Mock::given(method("GET"))
        .and(path("/v1/namespaces/bronze/tables"))
        .respond_with(ResponseTemplate::new(503).set_body_string("upstream unavailable"))
        .mount(&lk)
        .await;

    let env = HashMap::from([
        ("CH_URL".to_owned(), ch.uri()),
        ("LAKEKEEPER_CATALOG_URI".to_owned(), lk.uri()),
        ("LAKEKEEPER_WAREHOUSE".to_owned(), "default".to_owned()),
        (
            "LAKEKEEPER_READ_TOKEN_FILE".to_owned(),
            token_file("read-partial.jwt"),
        ),
        ("CATALOG_TENANT_ID".to_owned(), CATALOG_TENANT.to_owned()),
    ]);
    let TestApp { router, pool } = spin_up_with_env(&env).await;
    let admin = admin_cookie(&pool).await;

    let (status, listed) = get_json(&router, "/api/catalog", &admin, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["bronzeListing"], json!("partial"));
    assert!(
        asset_ids(&listed).contains(&"registered-orders".to_owned()),
        "bronze_meta fallback row missing: {listed}"
    );

    let (status, queried) = get_json(&router, "/api/catalog/query", &admin, None).await;
    assert_eq!(status, StatusCode::OK, "{queried}");
    assert_eq!(queried["bronzeListing"], json!("partial"));
    assert!(
        queried["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["id"] == "registered-orders"),
        "bronze_meta fallback row missing from /api/catalog/query: {queried}"
    );

    let (status, searched) = get_json(&router, "/api/catalog?q=registered", &admin, None).await;
    assert_eq!(status, StatusCode::OK, "{searched}");
    assert_eq!(searched["bronzeListing"], json!("partial"));
    assert!(asset_ids(&searched).contains(&"registered-orders".to_owned()));
}

// ── 3. Tenant scoping via upload_table_claim ─────────────────────────────

async fn start_tenant_scoped_stack() -> (MockServer, MockServer, TestApp) {
    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ch_rows(&[], &[]))
        .mount(&ch)
        .await;

    let lk = MockServer::start().await;
    mount_lakekeeper_config(&lk).await;
    let tables = ["group_invoices", "retail_invoices", "shared_invoices"];
    let identifiers: Vec<Value> = tables
        .iter()
        .map(|name| json!({ "namespace": ["bronze"], "name": name }))
        .collect();
    Mock::given(method("GET"))
        .and(path("/v1/namespaces/bronze/tables"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "identifiers": identifiers })),
        )
        .mount(&lk)
        .await;
    let fields = vec![json!({ "id": 1, "name": "id", "required": true, "type": "long" })];
    for table in tables {
        Mock::given(method("GET"))
            .and(path(format!("/v1/namespaces/bronze/tables/{table}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(iceberg_table_json(table, &fields, 1024)),
            )
            .mount(&lk)
            .await;
    }

    let env = HashMap::from([
        ("CH_URL".to_owned(), ch.uri()),
        ("LAKEKEEPER_CATALOG_URI".to_owned(), lk.uri()),
        ("LAKEKEEPER_WAREHOUSE".to_owned(), "default".to_owned()),
        (
            "LAKEKEEPER_READ_TOKEN_FILE".to_owned(),
            token_file("read-tenant.jwt"),
        ),
        ("CATALOG_TENANT_ID".to_owned(), CATALOG_TENANT.to_owned()),
    ]);
    let app = spin_up_with_env(&env).await;
    assert!(
        uploads::claim_table(
            &app.pool,
            Uuid::parse_str(CATALOG_TENANT).unwrap(),
            "group_invoices",
            "up-group-1",
        )
        .await
        .unwrap()
    );
    assert!(
        uploads::claim_table(
            &app.pool,
            Uuid::parse_str(OTHER_TENANT).unwrap(),
            "retail_invoices",
            "up-retail-1",
        )
        .await
        .unwrap()
    );
    (ch, lk, app)
}

#[tokio::test]
async fn tenant_scoping_via_upload_table_claim_scopes_unregistered_lakekeeper_tables() {
    let (_ch, _lk, TestApp { router, pool }) = start_tenant_scoped_stack().await;
    let tenant_user = member_in_tenant(&pool, CATALOG_TENANT, "catalog:read, query:read").await;
    let tenant_cookie = session_cookie_for_user(&pool, tenant_user).await;

    // Non-*:* caller in CATALOG_TENANT sees group-invoices and shared-invoices, never retail-invoices.
    for uri in ["/api/catalog", "/api/catalog?q=invoices"] {
        let (status, body) = get_json(&router, uri, &tenant_cookie, Some(CATALOG_TENANT)).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        let ids = asset_ids(&body);
        assert!(ids.contains(&"group-invoices".to_owned()), "{ids:?}");
        assert!(ids.contains(&"shared-invoices".to_owned()), "{ids:?}");
        assert!(
            !ids.contains(&"retail-invoices".to_owned()),
            "other tenant's claimed table leaked into {uri}: {ids:?}"
        );
    }

    let (status, queried) = get_json(
        &router,
        "/api/catalog/query",
        &tenant_cookie,
        Some(CATALOG_TENANT),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{queried}");
    let query_ids: Vec<&str> = queried["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["id"].as_str())
        .collect();
    assert!(query_ids.contains(&"group-invoices"));
    assert!(query_ids.contains(&"shared-invoices"));
    assert!(!query_ids.contains(&"retail-invoices"));

    // Direct detail & sample requests to another tenant's table return 404.
    for blocked in [
        "/api/catalog/retail-invoices",
        "/api/catalog/bronze.retail_invoices",
        "/api/catalog/retail-invoices/sample",
    ] {
        let (status, _) = get_json(&router, blocked, &tenant_cookie, Some(CATALOG_TENANT)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "expected 404 on {blocked}");
    }

    // Own claimed table returns 200.
    let (status, own_detail) = get_json(
        &router,
        "/api/catalog/group-invoices",
        &tenant_cookie,
        Some(CATALOG_TENANT),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{own_detail}");

    // Unrestricted *:* admin sees all three tables.
    let admin = admin_cookie(&pool).await;
    let (status, admin_list) = get_json(&router, "/api/catalog", &admin, None).await;
    assert_eq!(status, StatusCode::OK, "{admin_list}");
    let admin_ids = asset_ids(&admin_list);
    for expected in ["group-invoices", "retail-invoices", "shared-invoices"] {
        assert!(admin_ids.contains(&expected.to_owned()), "{admin_ids:?}");
    }
}

// ── 4. Upload completion invalidates catalog search cache immediately ────

#[derive(Clone)]
struct DynamicLakekeeperTables(Arc<Mutex<Vec<String>>>);

impl Respond for DynamicLakekeeperTables {
    fn respond(&self, _request: &MockRequest) -> ResponseTemplate {
        let identifiers: Vec<Value> = self
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|name| json!({ "namespace": ["bronze"], "name": name }))
            .collect();
        ResponseTemplate::new(200).set_body_json(json!({ "identifiers": identifiers }))
    }
}

async fn start_upload_cache_stack() -> (
    MockServer,
    MockServer,
    MockServer,
    Arc<Mutex<Vec<String>>>,
    TestApp,
) {
    let ch = MockServer::start().await;
    let ended = (OffsetDateTime::now_utc() + time::Duration::hours(1))
        .format(&Rfc3339)
        .unwrap();
    Mock::given(method("POST"))
        .and(body_string_contains("bronze_meta.ingest_run"))
        .respond_with(ch_rows(
            &[
                ("connector_id", "String"),
                ("job", "String"),
                ("object", "String"),
                ("rows", "UInt64"),
                ("started_at", "String"),
                ("ended_at", "String"),
                ("status", "String"),
                ("error", "String"),
            ],
            &[json!({
                "connector_id": "upload:up-fresh-1",
                "job": "file_ingest_job",
                "object": "fresh_upload",
                "rows": 42,
                "started_at": ended,
                "ended_at": ended,
                "status": "succeeded",
                "error": "",
            })],
        ))
        .with_priority(1)
        .mount(&ch)
        .await;
    Mock::given(method("POST"))
        .respond_with(ch_rows(&[], &[]))
        .mount(&ch)
        .await;

    let dagster = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("pipelineRunOrError"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "pipelineRunOrError": {
                    "__typename": "Run",
                    "status": "SUCCESS",
                    "startTime": 1_790_670_111.0,
                    "endTime": 1_790_670_120.0,
                    "stepStats": [],
                }
            }
        })))
        .mount(&dagster)
        .await;

    let lk = MockServer::start().await;
    mount_lakekeeper_config(&lk).await;
    let lk_tables = Arc::new(Mutex::new(Vec::<String>::new()));
    Mock::given(method("GET"))
        .and(path("/v1/namespaces/bronze/tables"))
        .respond_with(DynamicLakekeeperTables(Arc::clone(&lk_tables)))
        .mount(&lk)
        .await;
    let fields = vec![json!({ "id": 1, "name": "id", "required": true, "type": "long" })];
    Mock::given(method("GET"))
        .and(path("/v1/namespaces/bronze/tables/fresh_upload"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(iceberg_table_json(
                "fresh_upload",
                &fields,
                2048,
            )),
        )
        .mount(&lk)
        .await;

    let env = HashMap::from([
        ("CH_URL".to_owned(), ch.uri()),
        (
            "DAGSTER_URL".to_owned(),
            format!("{}/graphql", dagster.uri()),
        ),
        ("LAKEKEEPER_CATALOG_URI".to_owned(), lk.uri()),
        ("LAKEKEEPER_WAREHOUSE".to_owned(), "default".to_owned()),
        (
            "LAKEKEEPER_READ_TOKEN_FILE".to_owned(),
            token_file("read-cache.jwt"),
        ),
        ("CATALOG_TENANT_ID".to_owned(), CATALOG_TENANT.to_owned()),
    ]);
    let app = spin_up_with_env(&env).await;
    (ch, dagster, lk, lk_tables, app)
}

async fn seed_ingesting_upload(
    pool: &PgPool,
    tenant_id: Uuid,
    id: &str,
    table: &str,
    run_id: &str,
) {
    uploads::insert(
        pool,
        &NewUpload {
            id,
            original_filename: "fresh_upload.csv",
            storage_key: "uploads/fresh_upload.csv",
            content_type: "text/csv",
            size_bytes: 128,
            sha256: "0000000000000000000000000000000000000000000000000000000000000000",
            uploaded_by: "Uploader",
            tenant_id,
        },
    )
    .await
    .unwrap();
    assert!(
        uploads::claim_table(pool, tenant_id, table, id)
            .await
            .unwrap()
    );
    let options = json!({ "encoding": "utf-8", "delimiter": ",", "headerRow": 0 });
    uploads::mark_ingesting(pool, id, &options, table, LoadMode::Replace, None)
        .await
        .unwrap()
        .unwrap();
    uploads::attach_run(pool, id, run_id)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn upload_load_completion_invalidates_catalog_search_cache_immediately() {
    let (_ch, _dagster, _lk, lk_tables, TestApp { router, pool }) =
        start_upload_cache_stack().await;
    let admin = admin_cookie(&pool).await;

    // 1. Prime the 30-second catalog search cache while fresh_upload does not exist yet.
    let (status, before) = get_json(&router, "/api/catalog?q=fresh_upload", &admin, None).await;
    assert_eq!(status, StatusCode::OK, "{before}");
    assert_eq!(asset_ids(&before), Vec::<String>::new(), "{before}");

    // 2. Add fresh_upload to Lakekeeper — while the search cache is still warm, search still misses.
    lk_tables.lock().unwrap().push("fresh_upload".to_owned());
    let (status, still_cached) =
        get_json(&router, "/api/catalog?q=fresh_upload", &admin, None).await;
    assert_eq!(status, StatusCode::OK, "{still_cached}");
    assert_eq!(
        asset_ids(&still_cached),
        Vec::<String>::new(),
        "expected cached search snapshot before upload settles: {still_cached}"
    );

    // 3. Seed an ingesting upload and settle it via GET /api/uploads/{id}.
    let tenant_id = Uuid::parse_str(CATALOG_TENANT).unwrap();
    seed_ingesting_upload(
        &pool,
        tenant_id,
        "up-fresh-1",
        "fresh_upload",
        "run-fresh-1",
    )
    .await;

    let uploader = member_in_tenant(&pool, CATALOG_TENANT, "*:*").await;
    let uploader_cookie = session_cookie_for_user(&pool, uploader).await;
    let (status, settled) = get_json(
        &router,
        "/api/uploads/up-fresh-1",
        &uploader_cookie,
        Some(CATALOG_TENANT),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    assert_eq!(settled["status"], json!("ingested"));

    // 4. Immediately after upload settlement, search cache is invalidated and finds fresh-upload!
    let (status, after) = get_json(&router, "/api/catalog?q=fresh_upload", &admin, None).await;
    assert_eq!(status, StatusCode::OK, "{after}");
    assert!(
        asset_ids(&after).contains(&"fresh-upload".to_owned()),
        "search cache was not invalidated upon upload completion: {after}"
    );
}

// ── 5. Drop & restore an unregistered Lakekeeper Bronze table (DATA-67 review fix BLOCKER B1, S3) ──

async fn post_json(
    router: &axum::Router,
    uri: &str,
    cookie: &str,
    tenant: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header("cookie", cookie);
    if let Some(t) = tenant {
        builder = builder.header("x-tenant", t);
    }
    let resp = router
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 4 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

struct StatefulBronzeList(Arc<Mutex<bool>>);

impl Respond for StatefulBronzeList {
    fn respond(&self, _request: &MockRequest) -> ResponseTemplate {
        let live = *self.0.lock().unwrap();
        let identifiers = if live {
            vec![json!({ "namespace": ["bronze"], "name": "raw_invoices" })]
        } else {
            Vec::new()
        };
        ResponseTemplate::new(200).set_body_json(json!({ "identifiers": identifiers }))
    }
}

struct StatefulBronzeTable {
    live: Arc<Mutex<bool>>,
    body: String,
}

impl Respond for StatefulBronzeTable {
    fn respond(&self, _request: &MockRequest) -> ResponseTemplate {
        if *self.live.lock().unwrap() {
            ResponseTemplate::new(200).set_body_string(self.body.clone())
        } else {
            ResponseTemplate::new(404).set_body_string(
                r#"{"error":{"message":"no such table","type":"NoSuchTableException","code":404}}"#,
            )
        }
    }
}

struct StatefulDropResponder(Arc<Mutex<bool>>);

impl Respond for StatefulDropResponder {
    fn respond(&self, _request: &MockRequest) -> ResponseTemplate {
        *self.0.lock().unwrap() = false;
        ResponseTemplate::new(204)
    }
}

struct StatefulDeletedList(Arc<Mutex<bool>>);

impl Respond for StatefulDeletedList {
    fn respond(&self, _request: &MockRequest) -> ResponseTemplate {
        let mut tabulars = vec![json!({
            "id": "t-other-1",
            "name": "other_tenant_raw",
            "namespace": ["bronze"],
            "typ": "table",
            "warehouse-id": "wh-1",
            "created-at": "2026-10-01T00:00:00Z",
            "deleted-at": "2026-10-16T08:00:00Z",
            "expiration-date": "2099-01-01T00:00:00Z"
        })];
        if !*self.0.lock().unwrap() {
            tabulars.push(json!({
                "id": "t-unreg-1",
                "name": "raw_invoices",
                "namespace": ["bronze"],
                "typ": "table",
                "warehouse-id": "wh-1",
                "created-at": "2026-10-01T00:00:00Z",
                "deleted-at": "2026-10-16T08:00:00Z",
                "expiration-date": "2099-01-01T00:00:00Z"
            }));
        }
        ResponseTemplate::new(200).set_body_json(json!({ "tabulars": tabulars }))
    }
}

struct StatefulUndropResponder(Arc<Mutex<bool>>);

impl Respond for StatefulUndropResponder {
    fn respond(&self, _request: &MockRequest) -> ResponseTemplate {
        *self.0.lock().unwrap() = true;
        ResponseTemplate::new(204)
    }
}

async fn start_drop_restore_unregistered_stack() -> (MockServer, MockServer, TestApp) {
    let ch = MockServer::start().await;
    // Empty bronze_meta registry: `raw_invoices` exists ONLY in Lakekeeper.
    Mock::given(method("POST"))
        .respond_with(ch_rows(&[], &[]))
        .mount(&ch)
        .await;

    let lk = MockServer::start().await;
    mount_lakekeeper_config(&lk).await;
    let live = Arc::new(Mutex::new(true));
    let fields = vec![
        json!({ "id": 1, "name": "id", "required": true, "type": "long" }),
        json!({ "id": 2, "name": "invoice_code", "required": false, "type": "string" }),
        json!({ "id": 3, "name": "_dlt_load_id", "required": false, "type": "string" }),
    ];
    let table_body = iceberg_table_json("raw_invoices", &fields, 4096);

    Mock::given(method("GET"))
        .and(path("/v1/namespaces/bronze/tables"))
        .respond_with(StatefulBronzeList(Arc::clone(&live)))
        .mount(&lk)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/namespaces/bronze/tables/raw_invoices"))
        .respond_with(StatefulBronzeTable {
            live: Arc::clone(&live),
            body: table_body,
        })
        .mount(&lk)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/namespaces/bronze/tables/other_tenant_raw"))
        .respond_with(ResponseTemplate::new(404).set_body_string(
            r#"{"error":{"message":"no such table","type":"NoSuchTableException","code":404}}"#,
        ))
        .mount(&lk)
        .await;
    Mock::given(method("GET"))
        .and(path("/management/v1/warehouse"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "warehouses": [{ "id": "wh-1", "name": "default" }]
        })))
        .mount(&lk)
        .await;
    Mock::given(method("POST"))
        .and(path("/management/v1/warehouse/wh-1/delete-profile"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&lk)
        .await;
    Mock::given(method("DELETE"))
        .and(path(
            "/catalog/v1/wh-1/namespaces/bronze/tables/raw_invoices",
        ))
        .respond_with(StatefulDropResponder(Arc::clone(&live)))
        .mount(&lk)
        .await;
    Mock::given(method("GET"))
        .and(path("/management/v1/warehouse/wh-1/deleted-tabulars"))
        .respond_with(StatefulDeletedList(Arc::clone(&live)))
        .mount(&lk)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/management/v1/warehouse/wh-1/deleted-tabulars/undrop",
        ))
        .respond_with(StatefulUndropResponder(Arc::clone(&live)))
        .mount(&lk)
        .await;

    let env = HashMap::from([
        ("CH_URL".to_owned(), ch.uri()),
        ("LAKEKEEPER_CATALOG_URI".to_owned(), lk.uri()),
        ("LAKEKEEPER_BASE_URI".to_owned(), lk.uri()),
        ("LAKEKEEPER_WAREHOUSE".to_owned(), "default".to_owned()),
        (
            "LAKEKEEPER_READ_TOKEN_FILE".to_owned(),
            token_file("read-drop-restore.jwt"),
        ),
        (
            "LAKEKEEPER_ADMIN_TOKEN_FILE".to_owned(),
            token_file("admin-drop-restore.jwt"),
        ),
        ("CATALOG_TENANT_ID".to_owned(), CATALOG_TENANT.to_owned()),
        ("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned()),
    ]);
    let app = spin_up_with_env(&env).await;
    (ch, lk, app)
}

async fn seed_drop_restore_tenants(pool: &sqlx::PgPool) {
    let tenant_a = Uuid::parse_str(CATALOG_TENANT).unwrap();
    let tenant_b = Uuid::parse_str(OTHER_TENANT).unwrap();
    sqlx::query(
        "INSERT INTO tenant (id, name, slug, plan, residency) \
         VALUES ($1, 'Tenant B', 'tenant-b', 'standard', 'id') ON CONFLICT DO NOTHING",
    )
    .bind(tenant_b)
    .execute(pool)
    .await
    .unwrap();
    assert!(
        uploads::claim_table(pool, tenant_a, "raw_invoices", "up-unreg-1")
            .await
            .unwrap()
    );
    assert!(
        uploads::claim_table(pool, tenant_b, "other_tenant_raw", "up-other-1")
            .await
            .unwrap()
    );
    uploads::record_table_drop(
        pool,
        &uploads::NewTableDrop {
            bronze_table: "other_tenant_raw",
            tenant_id: tenant_b,
            asset_id: "other-tenant-raw",
            dropped_by: "Other User",
            row_count: None,
            kept_seconds: 604_800,
        },
    )
    .await
    .unwrap()
    .expect("foreign drop recorded");
}

async fn assert_dropped_restore_guards(
    router: &axum::Router,
    pool: &sqlx::PgPool,
    governor_cookie: &str,
) {
    // Narrowed `"Only these"` role WITH grant can inspect; WITHOUT grant gets 404.
    let allowed_user =
        member_in_tenant(pool, CATALOG_TENANT, "catalog:read, governance:write").await;
    narrow_user(pool, allowed_user, &[("bronze", "raw_invoices")]).await;
    let allowed_cookie = session_cookie_for_user(pool, allowed_user).await;
    let (status, allowed_body) = get_json(
        router,
        "/api/catalog/raw-invoices/restore",
        &allowed_cookie,
        Some(CATALOG_TENANT),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{allowed_body}");
    assert_eq!(allowed_body["restorable"], json!(true));

    let denied_user =
        member_in_tenant(pool, CATALOG_TENANT, "catalog:read, governance:write").await;
    narrow_user(pool, denied_user, &[("bronze", "other_table")]).await;
    let denied_cookie = session_cookie_for_user(pool, denied_user).await;
    let (status, body) = get_json(
        router,
        "/api/catalog/raw-invoices/restore",
        &denied_cookie,
        Some(CATALOG_TENANT),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = post_json(
        router,
        "/api/catalog/raw-invoices/restore",
        &denied_cookie,
        Some(CATALOG_TENANT),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Tenant isolation: another tenant's dropped unregistered table answers 404.
    for uri in [
        "/api/catalog/other-tenant-raw/restore",
        "/api/catalog/bronze.other_tenant_raw/restore",
    ] {
        let (status, body) = get_json(router, uri, governor_cookie, Some(CATALOG_TENANT)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "GET {uri}: {body}");
        let (status, body) = post_json(router, uri, governor_cookie, Some(CATALOG_TENANT)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "POST {uri}: {body}");
    }
}

/// `DATA-67` review fix (`BLOCKER B1`, `SHOULD-FIX S3`): an unregistered
/// `Lakekeeper`-only Bronze table claimed by an upload can be dropped,
/// inspected for restore (by both canonical slug and `bronze.<table>`),
/// and restored cleanly while enforcing tenant reach and `"Only these"` role
/// table access and invalidating the catalog search cache on both drop and
/// restore.
#[tokio::test]
async fn unregistered_lakekeeper_table_can_be_dropped_inspected_and_restored_with_cache_invalidation_and_guards()
 {
    let (_ch, _lk, TestApp { router, pool }) = start_drop_restore_unregistered_stack().await;
    seed_drop_restore_tenants(&pool).await;

    let governor = member_in_tenant(&pool, CATALOG_TENANT, "catalog:read, governance:write").await;
    let governor_cookie = session_cookie_for_user(&pool, governor).await;

    // 1. Prime the 30 s catalog search cache while `raw_invoices` is live.
    let (status, before_drop) = get_json(
        &router,
        "/api/catalog?q=raw_invoices",
        &governor_cookie,
        Some(CATALOG_TENANT),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{before_drop}");
    assert!(
        asset_ids(&before_drop).contains(&"raw-invoices".to_owned()),
        "expected raw-invoices in catalog search before drop: {before_drop}"
    );

    // 2. Drop the unregistered Bronze table.
    let (status, dropped) = post_json(
        &router,
        "/api/catalog/raw-invoices/drop",
        &governor_cookie,
        Some(CATALOG_TENANT),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{dropped}");
    assert_eq!(dropped["ok"], json!(true));
    assert_eq!(dropped["table"], json!("bronze.raw_invoices"));

    // 3. SHOULD-FIX S3: search cache was invalidated immediately on drop.
    let (status, after_drop) = get_json(
        &router,
        "/api/catalog?q=raw_invoices",
        &governor_cookie,
        Some(CATALOG_TENANT),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{after_drop}");
    assert!(
        !asset_ids(&after_drop).contains(&"raw-invoices".to_owned()),
        "dropped table must vanish from search immediately without waiting for TTL: {after_drop}"
    );

    // 4. BLOCKER B1: restore status works by BOTH canonical slug and `bronze.<table>`.
    for uri in [
        "/api/catalog/raw-invoices/restore",
        "/api/catalog/bronze.raw_invoices/restore",
    ] {
        let (status, restore_status) =
            get_json(&router, uri, &governor_cookie, Some(CATALOG_TENANT)).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {restore_status}");
        assert_eq!(
            restore_status["restorable"],
            json!(true),
            "{uri}: {restore_status}"
        );
    }

    // 5. Enforce narrowed `"Only these"` role table access + cross-tenant isolation.
    assert_dropped_restore_guards(&router, &pool, &governor_cookie).await;

    // 6. BLOCKER B1: POST /api/catalog/raw-invoices/restore restores cleanly (200 OK).
    let (status, restored) = post_json(
        &router,
        "/api/catalog/raw-invoices/restore",
        &governor_cookie,
        Some(CATALOG_TENANT),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{restored}");
    assert_eq!(restored["ok"], json!(true));

    // 7. SHOULD-FIX S3: search cache was invalidated immediately on restore.
    let (status, after_restore) = get_json(
        &router,
        "/api/catalog?q=raw_invoices",
        &governor_cookie,
        Some(CATALOG_TENANT),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{after_restore}");
    assert!(
        asset_ids(&after_restore).contains(&"raw-invoices".to_owned()),
        "restored table must reappear in search immediately without waiting for TTL: {after_restore}"
    );

    // 8. After restore, status reports that the table exists again.
    let (status, post_restore_status) = get_json(
        &router,
        "/api/catalog/raw-invoices/restore",
        &governor_cookie,
        Some(CATALOG_TENANT),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{post_restore_status}");
    assert_eq!(post_restore_status["restorable"], json!(false));
    assert_eq!(post_restore_status["reason"], json!("the table exists"));
}

/// `DATA-67` Opus R2 review fix (unify restore reach guard with `DATA-69`):
/// a `*:*` (`TenantReach::All`) admin can inspect (`GET`) and restore (`POST`)
/// another tenant's dropped unregistered Bronze table via the slug fallback
/// (`resolve_with_dropped_fallback`), preserving the owning tenant's claim;
/// an owning-tenant user belonging to both `CATALOG_TENANT` and `OTHER_TENANT`
/// can also inspect it; while a narrow user from a different tenant gets `404`
/// for both another tenant's claimed drop and an orphaned unclaimed drop.
#[tokio::test]
async fn full_reach_admin_can_inspect_and_restore_other_tenants_dropped_unregistered_table_while_narrow_caller_gets_404()
 {
    let (_ch, _lk, TestApp { router, pool }) = start_drop_restore_unregistered_stack().await;
    seed_drop_restore_tenants(&pool).await;

    let tenant_b = Uuid::parse_str(OTHER_TENANT).unwrap();
    // Seed an orphaned drop record with NO `upload_table_claim` row to verify
    // `ensure_restore_in_reach` fails closed (`404`) for narrow callers.
    uploads::record_table_drop(
        &pool,
        &uploads::NewTableDrop {
            bronze_table: "orphan_unclaimed_raw",
            tenant_id: tenant_b,
            asset_id: "orphan-unclaimed-raw",
            dropped_by: "Other User",
            row_count: None,
            kept_seconds: 604_800,
        },
    )
    .await
    .unwrap()
    .expect("orphan drop recorded");

    // 1. Narrow tenant-A caller gets 404 on both GET and POST for tenant B's
    //    dropped unregistered table (slug + qualified key) and for the
    //    unclaimed orphan drop.
    let narrow_a = member_in_tenant(&pool, CATALOG_TENANT, "catalog:read, governance:write").await;
    let narrow_a_cookie = session_cookie_for_user(&pool, narrow_a).await;
    for uri in [
        "/api/catalog/other-tenant-raw/restore",
        "/api/catalog/bronze.other_tenant_raw/restore",
        "/api/catalog/orphan-unclaimed-raw/restore",
    ] {
        let (status, body) = get_json(&router, uri, &narrow_a_cookie, Some(CATALOG_TENANT)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "GET {uri}: {body}");
        assert_eq!(body["error"], json!("Asset not found"));
        let (status, body) = post_json(&router, uri, &narrow_a_cookie, Some(CATALOG_TENANT)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "POST {uri}: {body}");
        assert_eq!(body["error"], json!("Asset not found"));
    }

    // 2. Non-`*:*` user belonging to both `CATALOG_TENANT` and `OTHER_TENANT`
    //    can inspect tenant B's dropped unregistered table via slug fallback.
    let owner_b = member_in_tenant(&pool, CATALOG_TENANT, "catalog:read, governance:write").await;
    common::in_tenant(&pool, owner_b, OTHER_TENANT).await;
    let owner_b_cookie = session_cookie_for_user(&pool, owner_b).await;
    let (status, owner_body) = get_json(
        &router,
        "/api/catalog/other-tenant-raw/restore",
        &owner_b_cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{owner_body}");
    assert_eq!(owner_body["restorable"], json!(true), "{owner_body}");

    // 3. `*:*` (`TenantReach::All`) admin in `CATALOG_TENANT` can inspect and
    //    restore tenant B's dropped unregistered table via slug fallback.
    let admin = member_in_tenant(&pool, CATALOG_TENANT, "*:*").await;
    let admin_cookie = session_cookie_for_user(&pool, admin).await;

    let (status, status_body) = get_json(
        &router,
        "/api/catalog/other-tenant-raw/restore",
        &admin_cookie,
        Some(CATALOG_TENANT),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{status_body}");
    assert_eq!(status_body["restorable"], json!(true), "{status_body}");

    let (status, restore_body) = post_json(
        &router,
        "/api/catalog/other-tenant-raw/restore",
        &admin_cookie,
        Some(CATALOG_TENANT),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{restore_body}");
    assert_eq!(restore_body["ok"], json!(true), "{restore_body}");

    assert!(
        uploads::dropped_table(&pool, "other_tenant_raw")
            .await
            .unwrap()
            .is_none(),
        "drop record must be cleared after admin restore"
    );
    assert_eq!(
        uploads::table_claim_holder(&pool, "other_tenant_raw")
            .await
            .unwrap(),
        Some(tenant_b),
        "table claim must remain owned by tenant B after admin restore"
    );
}
