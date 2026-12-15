//! Integration tests for `lakehouse_store::uploads` and the `file_upload`
//! table (`0057_upload.sql`, `0058_upload_tenant_mode.sql`) against a real
//! Postgres.
//!
//! # Postgres backing
//!
//! These are `#[sqlx::test(migrations = "../../migrations")]` tests: each
//! one gets a freshly migrated, isolated database, which is also how
//! `0058` is proven to apply on a fresh one. The Postgres *server* itself
//! is started once per test binary by the `lakehouse-test-support`
//! dev-dependency (see `tests/connectors.rs`). The two migration tests
//! below start from an EMPTY database and apply `0057` first, then the
//! rest, to prove `0058` applies on a database that already has `0057`.
//!
//! `any_connector_targets` (the other store function T3 adds) is tested in
//! `tests/connectors.rs`, beside the connector helpers it needs.
//!
//! T5a of the plan (review findings B1, B2 and B3) amended the store after
//! these tests were first written: a load is claimed before it is launched,
//! and `content_type` and `sha256` are not on the wire. T6a (finding B4)
//! amended it again: who owns a table name is a record of its own,
//! `upload_table_claim`, keyed by the name, and deleting an upload is a real
//! delete (T5a had made it soft to keep the row as that record). The tests for
//! each are named after what they pin.

#![allow(clippy::unwrap_used, clippy::expect_used)]

// Force-links `lakehouse-test-support` so its `#[ctor]` Postgres
// testcontainer bootstrap actually runs for this test binary.
use lakehouse_test_support as _;

use std::borrow::Cow;

use lakehouse_store::StoreError;
use lakehouse_store::identity::{CreateTenantInput, create_tenant};
use lakehouse_store::uploads::{
    ClaimFolder, ClaimedTable, LimitOutcome, LoadClaim, LoadLimits, LoadMode, MarkOutcome,
    NewReceiving, NewTableDrop, NewUpload, TableClaim, Upload, UploadPart, attach_run, claim_table,
    delete, dropped_table, find_by_sha256, forget_table_drop_at, get, get_by_run_id,
    heal_table_drop, insert, list, list_all_dropped_tables, list_claims, list_dropped_tables,
    loading_into, loads_under_limits, mark_finished, mark_finished_with_bad_values,
    mark_group_within_limits, mark_ingesting, mark_ingesting_within_limits, record_table_drop,
    table_being_loaded, table_claim, table_claim_holder, table_claimed, table_claims,
    upload_in_tenants,
};
use lakehouse_store::uploads::{
    LARGE_LOAD_BYTES, count_receiving, find_by_parts_digest, finish_receiving, insert_receiving,
    list_parts, record_part, stale_receiving,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::migrate::Migrator;
use uuid::Uuid;

/// The embedded migration set, to apply in two steps in the migration
/// tests.
static MIGRATOR: Migrator = sqlx::migrate!("../../migrations");

async fn tenant(pool: &PgPool, slug: &str) -> Uuid {
    let created = create_tenant(
        pool,
        &CreateTenantInput {
            name: slug.to_owned(),
            slug: slug.to_owned(),
            plan: "starter".to_owned(),
            residency: "in-region".to_owned(),
        },
    )
    .await
    .unwrap();
    created.id.parse().unwrap()
}

/// Record an upload of `tenant_id` the way the create route does, with a
/// key built from the id so two uploads never share one.
async fn add(pool: &PgPool, id: &str, tenant_id: Uuid, sha256: &str) -> Upload {
    let key = format!("uploads/{tenant_id}/{id}.csv");
    insert(
        pool,
        &NewUpload {
            id,
            original_filename: "stock.csv",
            storage_key: &key,
            content_type: "text/csv",
            size_bytes: 2048,
            sha256,
            uploaded_by: "Test User",
            tenant_id,
        },
    )
    .await
    .unwrap()
}

fn options() -> Value {
    json!({ "encoding": "utf-8", "delimiter": ",", "headerRow": 0 })
}

/// Start a load of `id` into `table`; the row must be loadable.
async fn start(
    pool: &PgPool,
    id: &str,
    table: &str,
    mode: LoadMode,
    run_id: Option<&str>,
) -> Upload {
    mark_ingesting(pool, id, &options(), table, mode, run_id)
        .await
        .unwrap()
        .expect("the upload is loadable")
}

async fn set_created_at(pool: &PgPool, id: &str, hours_ago: i32) {
    sqlx::query(
        "UPDATE file_upload SET created_at = now() - make_interval(hours => $2) WHERE id = $1",
    )
    .bind(id)
    .bind(hours_ago)
    .execute(pool)
    .await
    .unwrap();
}

fn ids(rows: &[Upload]) -> Vec<&str> {
    rows.iter().map(|r| r.id.as_str()).collect()
}

/// How many rows `file_upload` holds under this id, read around the store's
/// own functions.
async fn rows_with_id(pool: &PgPool, id: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM file_upload WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// `(table, upload that asked, file name while the upload is there)` of each
/// claim [`list_claims`] returns, for one assertion per list.
fn names(rows: &[ClaimedTable]) -> Vec<(&str, &str, Option<&str>)> {
    rows.iter()
        .map(|c| {
            (
                c.bronze_table.as_str(),
                c.upload_id.as_str(),
                c.original_filename.as_deref(),
            )
        })
        .collect()
}

/// Claim `table` for `tenant_id` the way the ingest route does before it marks
/// an upload as loading; the claim must be allowed.
async fn claim(pool: &PgPool, tenant_id: Uuid, table: &str, upload_id: &str) {
    assert!(
        claim_table(pool, tenant_id, table, upload_id)
            .await
            .unwrap(),
        "{table} could not be claimed for {tenant_id}"
    );
}

/// `(tenant, upload that asked first)` of the claim on `table`, read around
/// the store's own functions, or `None` when nothing is claimed.
async fn claim_row(pool: &PgPool, table: &str) -> Option<(Option<Uuid>, String)> {
    sqlx::query_as("SELECT tenant_id, upload_id FROM upload_table_claim WHERE bronze_table = $1")
        .bind(table)
        .fetch_optional(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = "../../migrations")]
async fn insert_stores_the_tenant_and_starts_in_the_uploaded_state(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-insert-a").await;
    let up = add(&pool, "up-1", tenant_a, &"a".repeat(64)).await;

    assert_eq!(up.tenant_id, Some(tenant_a));
    assert_eq!(up.status, "uploaded");
    assert_eq!(up.original_filename, "stock.csv");
    assert_eq!(up.size_bytes, 2048);
    assert_eq!(up.storage_key, format!("uploads/{tenant_a}/up-1.csv"));
    assert!(up.parse_options.is_none());
    assert!(up.bronze_table.is_none());
    assert!(up.load_mode.is_none());
    assert!(up.rows.is_none(), "an upload never loaded has no row count");
    assert!(up.run_id.is_none());
    assert!(up.error.is_none());
    Ok(())
}

/// A key that is already registered is the unique violation `insert`
/// documents; so is a repeated id.
#[sqlx::test(migrations = "../../migrations")]
async fn insert_rejects_a_repeated_storage_key_or_id_as_a_conflict(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-conflict").await;
    let first = add(&pool, "up-1", tenant_a, "").await;

    let same_key = insert(
        &pool,
        &NewUpload {
            id: "up-2",
            original_filename: "other.csv",
            storage_key: &first.storage_key,
            content_type: "",
            size_bytes: 1,
            sha256: "",
            uploaded_by: "Test User",
            tenant_id: tenant_a,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(same_key, StoreError::Conflict), "{same_key:?}");

    let same_id = insert(
        &pool,
        &NewUpload {
            id: "up-1",
            original_filename: "other.csv",
            storage_key: "uploads/elsewhere/up-1.csv",
            content_type: "",
            size_bytes: 1,
            sha256: "",
            uploaded_by: "Test User",
            tenant_id: tenant_a,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(same_id, StoreError::Conflict), "{same_id:?}");
    Ok(())
}

/// `tenant_id` is a foreign key: a tenant that does not exist cannot own an
/// upload, so a handler that passed the wrong id cannot create a row nobody
/// can ever see.
#[sqlx::test(migrations = "../../migrations")]
async fn insert_rejects_an_unknown_tenant_as_a_foreign_key_violation(
    pool: PgPool,
) -> sqlx::Result<()> {
    let err = insert(
        &pool,
        &NewUpload {
            id: "up-1",
            original_filename: "stock.csv",
            storage_key: "uploads/nobody/up-1.csv",
            content_type: "",
            size_bytes: 1,
            sha256: "",
            uploaded_by: "Test User",
            tenant_id: Uuid::new_v4(),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, StoreError::ForeignKeyViolation), "{err:?}");
    Ok(())
}

/// What a response built from an `Upload` carries: no object key, tenant,
/// content type or checksum (review finding B3: the console needs none of
/// them), and no `rows` or `loadMode` until a load has set them (a count
/// nobody measured must not read as 0).
#[sqlx::test(migrations = "../../migrations")]
async fn the_serialized_upload_hides_what_the_console_does_not_need_and_omits_what_is_not_set(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-serialize").await;
    let sha = "b".repeat(64);
    let up = add(&pool, "up-1", tenant_a, &sha).await;
    assert_eq!(up.content_type, "text/csv", "still read from the row");
    assert_eq!(up.sha256, sha, "still read from the row");
    let body = serde_json::to_value(&up).unwrap();

    for hidden in ["storageKey", "tenantId", "tenant", "contentType", "sha256"] {
        assert!(
            body.get(hidden).is_none(),
            "{hidden} must not be serialized"
        );
    }
    let raw = body.to_string();
    assert!(!raw.contains("uploads/"), "no object key in {raw}");
    assert!(!raw.contains(&sha), "no checksum in {raw}");
    assert!(!raw.contains("text/csv"), "no content type in {raw}");
    assert!(
        !raw.contains(&tenant_a.to_string()),
        "no tenant id in {raw}"
    );
    for shown in [
        "id",
        "originalFilename",
        "sizeBytes",
        "uploadedBy",
        "status",
        "createdAt",
        "updatedAt",
    ] {
        assert!(body.get(shown).is_some(), "{shown} must be serialized");
    }
    assert!(body["createdAt"].as_str().unwrap().ends_with('Z'));
    for unset in [
        "parseOptions",
        "bronzeTable",
        "loadMode",
        "rows",
        "runId",
        "error",
    ] {
        assert!(body.get(unset).is_none(), "{unset} is absent until set");
    }

    // After a load: the options, the table, the mode and the count are
    // there, under their camelCase names.
    start(&pool, "up-1", "stock_raw", LoadMode::Append, Some("run-1")).await;
    let done = mark_finished(&pool, "up-1", Some("run-1"), None, Some(42))
        .await
        .unwrap()
        .unwrap();
    let body = serde_json::to_value(&done).unwrap();
    assert_eq!(body["status"], "ingested");
    assert_eq!(body["bronzeTable"], "stock_raw");
    assert_eq!(body["loadMode"], "append");
    assert_eq!(body["rows"], 42);
    assert_eq!(body["runId"], "run-1");
    assert_eq!(body["parseOptions"]["delimiter"], ",");
    assert!(body.get("error").is_none());

    // A load whose sink reported no total: `rows` is absent, never 0.
    start(&pool, "up-1", "stock_raw", LoadMode::Replace, Some("run-2")).await;
    let unmeasured = mark_finished(&pool, "up-1", Some("run-2"), None, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unmeasured.status, "ingested");
    assert_eq!(unmeasured.rows, None);
    assert!(
        serde_json::to_value(&unmeasured)
            .unwrap()
            .get("rows")
            .is_none()
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn list_returns_only_the_callers_tenant_newest_first(pool: PgPool) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-list-a").await;
    let tenant_b = tenant(&pool, "uploads-list-b").await;
    let tenant_c = tenant(&pool, "uploads-list-c").await;
    for (id, hours_ago) in [("up-a1", 3), ("up-a2", 2), ("up-a3", 1)] {
        add(&pool, id, tenant_a, "").await;
        set_created_at(&pool, id, hours_ago).await;
    }
    add(&pool, "up-b1", tenant_b, "").await;

    let rows = list(&pool, tenant_a, 100).await.unwrap();
    assert_eq!(ids(&rows), ["up-a3", "up-a2", "up-a1"]);
    assert!(
        !rows.iter().any(|r| r.id == "up-b1"),
        "another tenant's upload must be absent, not merely listed last"
    );
    assert_eq!(ids(&list(&pool, tenant_b, 100).await.unwrap()), ["up-b1"]);
    assert!(
        list(&pool, tenant_c, 100).await.unwrap().is_empty(),
        "a tenant with no uploads gets an empty list"
    );

    assert_eq!(
        ids(&list(&pool, tenant_a, 2).await.unwrap()),
        ["up-a3", "up-a2"]
    );
    assert_eq!(
        list(&pool, tenant_a, 0).await.unwrap().len(),
        1,
        "a limit below 1 is clamped to 1"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn get_returns_the_row_or_none(pool: PgPool) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-get").await;
    add(&pool, "up-1", tenant_a, "").await;

    let found = get(&pool, "up-1").await.unwrap().unwrap();
    assert_eq!(found.id, "up-1");
    assert!(get(&pool, "up-missing").await.unwrap().is_none());
    Ok(())
}

/// The per-id access rule: the upload's own tenant is in; another tenant,
/// no tenant at all, an upload with no tenant and an unknown id are all out.
#[sqlx::test(migrations = "../../migrations")]
async fn upload_in_tenants_is_false_for_another_tenant_for_no_tenant_and_for_an_unknown_id(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-access-a").await;
    let tenant_b = tenant(&pool, "uploads-access-b").await;
    add(&pool, "up-1", tenant_a, "").await;

    assert!(upload_in_tenants(&pool, "up-1", &[tenant_a]).await.unwrap());
    assert!(
        upload_in_tenants(&pool, "up-1", &[tenant_b, tenant_a])
            .await
            .unwrap()
    );
    assert!(!upload_in_tenants(&pool, "up-1", &[tenant_b]).await.unwrap());
    assert!(!upload_in_tenants(&pool, "up-1", &[]).await.unwrap());
    assert!(
        !upload_in_tenants(&pool, "up-unknown", &[tenant_a, tenant_b])
            .await
            .unwrap()
    );

    sqlx::query("UPDATE file_upload SET tenant_id = NULL WHERE id = 'up-1'")
        .execute(&pool)
        .await?;
    assert!(
        !upload_in_tenants(&pool, "up-1", &[tenant_a, tenant_b])
            .await
            .unwrap(),
        "an upload with no tenant belongs to nobody"
    );
    Ok(())
}

/// Duplicate lookup is per tenant: the same bytes in another tenant are not
/// reported, the asking upload never matches itself, and an empty checksum
/// matches nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn find_by_sha256_sees_only_its_own_tenant_and_never_the_excluded_upload(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-dup-a").await;
    let tenant_b = tenant(&pool, "uploads-dup-b").await;
    let sha = "c".repeat(64);
    add(&pool, "up-1", tenant_a, &sha).await;
    set_created_at(&pool, "up-1", 2).await;
    add(&pool, "up-2", tenant_a, &sha).await;
    add(&pool, "up-3", tenant_b, &sha).await;

    let earlier = find_by_sha256(&pool, tenant_a, &sha, "up-2")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(earlier.id, "up-1", "the asking upload is excluded");

    let newest = find_by_sha256(&pool, tenant_a, &sha, "up-unrelated")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(newest.id, "up-2", "the newest match wins");

    assert!(
        find_by_sha256(&pool, tenant_b, &sha, "up-3")
            .await
            .unwrap()
            .is_none(),
        "tenant A's uploads are invisible to tenant B"
    );
    let own = find_by_sha256(&pool, tenant_b, &sha, "up-unrelated")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(own.id, "up-3");

    add(&pool, "up-4", tenant_a, "").await;
    assert!(
        find_by_sha256(&pool, tenant_a, "", "up-unrelated")
            .await
            .unwrap()
            .is_none(),
        "an empty checksum is no checksum"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn mark_ingesting_records_the_options_the_table_the_mode_and_the_run(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-ingesting").await;
    let before = add(&pool, "up-1", tenant_a, "").await;

    let opts = json!({ "encoding": "utf-16", "delimiter": "\t", "headerRow": 4 });
    let after = mark_ingesting(
        &pool,
        "up-1",
        &opts,
        "stock_raw",
        LoadMode::Append,
        Some("run-1"),
    )
    .await
    .unwrap()
    .unwrap();

    assert_eq!(after.status, "ingesting");
    assert_eq!(after.parse_options.as_ref().map(|o| &o.0), Some(&opts));
    assert_eq!(after.bronze_table.as_deref(), Some("stock_raw"));
    assert_eq!(after.load_mode.as_deref(), Some("append"));
    assert_eq!(after.run_id.as_deref(), Some("run-1"));
    assert!(after.error.is_none());
    assert!(after.rows.is_none());
    assert!(after.updated_at > before.updated_at);
    assert_eq!(after.created_at, before.created_at);

    assert!(
        mark_ingesting(
            &pool,
            "up-missing",
            &opts,
            "stock_raw",
            LoadMode::Replace,
            None
        )
        .await
        .unwrap()
        .is_none(),
        "an unknown upload changes nothing"
    );
    Ok(())
}

/// One load per upload at a time, enforced where the row changes: a second
/// request cannot replace the options and the table of a load in flight,
/// whether the first has been given its run yet or not (review finding B2:
/// the claim is what keeps two simultaneous requests from both launching).
#[sqlx::test(migrations = "../../migrations")]
async fn mark_ingesting_refuses_an_upload_that_is_already_loading(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-busy").await;
    add(&pool, "up-1", tenant_a, "").await;
    start(&pool, "up-1", "stock_raw", LoadMode::Replace, None).await;

    let other_options = json!({ "delimiter": ";" });
    let second = |run_id: Option<&'static str>| {
        mark_ingesting(
            &pool,
            "up-1",
            &other_options,
            "other_raw",
            LoadMode::Append,
            run_id,
        )
    };
    assert!(
        second(None).await.unwrap().is_none(),
        "a claim with no run yet is a load in flight"
    );

    attach_run(&pool, "up-1", "run-1").await.unwrap().unwrap();
    assert!(second(None).await.unwrap().is_none());
    assert!(second(Some("run-2")).await.unwrap().is_none());

    let row = get(&pool, "up-1").await.unwrap().unwrap();
    assert_eq!(row.run_id.as_deref(), Some("run-1"));
    assert_eq!(row.bronze_table.as_deref(), Some("stock_raw"));
    assert_eq!(row.load_mode.as_deref(), Some("replace"));
    assert_eq!(row.parse_options.map(|o| o.0), Some(options()));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn mark_finished_without_an_error_ingests_and_keeps_the_count_it_was_given(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-finish-ok").await;
    add(&pool, "up-1", tenant_a, "").await;
    start(&pool, "up-1", "stock_raw", LoadMode::Replace, Some("run-1")).await;

    let done = mark_finished(&pool, "up-1", Some("run-1"), None, Some(1234))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.status, "ingested");
    assert_eq!(done.rows, Some(1234));
    assert!(done.error.is_none());
    assert_eq!(done.bronze_table.as_deref(), Some("stock_raw"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn mark_finished_with_an_error_fails_and_stores_no_row_count(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-finish-err").await;
    add(&pool, "up-1", tenant_a, "").await;
    start(&pool, "up-1", "stock_raw", LoadMode::Replace, Some("run-1")).await;

    // A count handed in with an error is dropped: a failed load measured
    // nothing a console could show.
    let failed = mark_finished(
        &pool,
        "up-1",
        Some("run-1"),
        Some("The load into the table failed."),
        Some(99),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(failed.status, "failed");
    assert_eq!(
        failed.error.as_deref(),
        Some("The load into the table failed.")
    );
    assert_eq!(failed.rows, None);
    Ok(())
}

/// `REL-15`: the report and the terminal status are written by ONE update. A
/// reader cannot observe `failed`/`ingested` with the report still missing,
/// and the row that update returns already carries both.
#[sqlx::test(migrations = "../../migrations")]
async fn settling_a_typed_load_writes_terminal_status_and_bad_values_in_one_update(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-finish-report").await;

    // A `stop` load: failed with the reason, and the report in the same row the
    // update returns. A count handed in with an error is still dropped.
    add(&pool, "up-1", tenant_a, "").await;
    start(&pool, "up-1", "stock_raw", LoadMode::Replace, Some("run-1")).await;
    let stopped = json!({ "count": 1, "byColumn": [{ "column": "qty", "count": 1 }], "rows": [] });
    let failed = mark_finished_with_bad_values(
        &pool,
        "up-1",
        Some("run-1"),
        Some("Some values do not fit their column's type."),
        Some(99),
        Some(&stopped),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(failed.status, "failed");
    assert_eq!(
        failed.error.as_deref(),
        Some("Some values do not fit their column's type.")
    );
    assert_eq!(failed.rows, None, "a failed load stores no count");
    assert_eq!(failed.bad_values.as_ref().map(|j| &j.0), Some(&stopped));
    let reread = get(&pool, "up-1").await.unwrap().unwrap();
    assert_eq!((reread.status.as_str(), reread.rows), ("failed", None));
    assert_eq!(reread.bad_values.as_ref().map(|j| &j.0), Some(&stopped));

    // A `null` load: ingested with its row count and the report.
    add(&pool, "up-2", tenant_a, "").await;
    start(&pool, "up-2", "stock_raw", LoadMode::Replace, Some("run-2")).await;
    let nulled = json!({ "count": 2, "byColumn": [{ "column": "qty", "count": 2 }], "rows": [] });
    let ingested =
        mark_finished_with_bad_values(&pool, "up-2", Some("run-2"), None, Some(7), Some(&nulled))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(ingested.status, "ingested");
    assert_eq!(ingested.rows, Some(7));
    assert!(ingested.error.is_none());
    assert_eq!(ingested.bad_values.as_ref().map(|j| &j.0), Some(&nulled));
    let reread = get(&pool, "up-2").await.unwrap().unwrap();
    assert_eq!(reread.bad_values.as_ref().map(|j| &j.0), Some(&nulled));

    // No report is the common case: the load still settles and bad values stay
    // NULL, rather than inventing an empty report.
    add(&pool, "up-3", tenant_a, "").await;
    start(&pool, "up-3", "stock_raw", LoadMode::Replace, Some("run-3")).await;
    let clean = mark_finished_with_bad_values(&pool, "up-3", Some("run-3"), None, Some(3), None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(clean.status, "ingested");
    assert!(clean.bad_values.is_none());
    assert!(
        get(&pool, "up-3")
            .await
            .unwrap()
            .unwrap()
            .bad_values
            .is_none()
    );

    // A report for a run another reader already settled is not written onto the
    // newer load: the wrong run changes nothing at all.
    let missed = mark_finished_with_bad_values(
        &pool,
        "up-3",
        Some("run-other"),
        None,
        Some(9),
        Some(&nulled),
    )
    .await
    .unwrap();
    assert!(missed.is_none());
    let row = get(&pool, "up-3").await.unwrap().unwrap();
    assert_eq!((row.status.as_str(), row.rows), ("ingested", Some(3)));
    assert!(row.bad_values.is_none());
    Ok(())
}

/// A settle names the run it is about. A reader that learned the outcome of
/// an earlier run, or one that lost the race to settle the same run, changes
/// nothing, and a row that is not loading cannot be "finished".
#[sqlx::test(migrations = "../../migrations")]
async fn mark_finished_settles_only_the_loading_run_it_was_asked_about(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-finish-guard").await;
    add(&pool, "up-1", tenant_a, "").await;

    assert!(
        mark_finished(&pool, "up-1", None, None, Some(1))
            .await
            .unwrap()
            .is_none(),
        "an upload that is not loading cannot be finished"
    );
    assert_eq!(
        get(&pool, "up-1").await.unwrap().unwrap().status,
        "uploaded"
    );

    start(&pool, "up-1", "stock_raw", LoadMode::Replace, Some("run-2")).await;
    assert!(
        mark_finished(&pool, "up-1", Some("run-1"), None, Some(1))
            .await
            .unwrap()
            .is_none(),
        "the outcome of another run does not settle this one"
    );
    assert!(
        mark_finished(&pool, "up-1", None, None, Some(1))
            .await
            .unwrap()
            .is_none(),
        "a missing run id is not a wildcard"
    );
    assert_eq!(
        get(&pool, "up-1").await.unwrap().unwrap().status,
        "ingesting"
    );

    let done = mark_finished(&pool, "up-1", Some("run-2"), None, Some(5))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.status, "ingested");

    assert!(
        mark_finished(&pool, "up-1", Some("run-2"), Some("late"), None)
            .await
            .unwrap()
            .is_none(),
        "a second reader of the same run changes nothing"
    );
    let row = get(&pool, "up-1").await.unwrap().unwrap();
    assert_eq!((row.status.as_str(), row.rows), ("ingested", Some(5)));
    assert!(row.error.is_none());
    Ok(())
}

/// A claim that never got a run (the launch was refused, or the request died
/// before `attach_run`) is settled by the same absence, `run_id = None`, and
/// by nothing else. Once a run is attached, `None` no longer settles it.
#[sqlx::test(migrations = "../../migrations")]
async fn mark_finished_with_no_run_settles_a_claim_that_never_got_one_and_nothing_else(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-finish-norun").await;
    add(&pool, "up-1", tenant_a, "").await;
    start(&pool, "up-1", "stock_raw", LoadMode::Replace, None).await;

    assert!(
        mark_finished(&pool, "up-1", Some("run-1"), None, None)
            .await
            .unwrap()
            .is_none(),
        "a run id that was never attached is not a wildcard"
    );
    let failed = mark_finished(
        &pool,
        "up-1",
        None,
        Some("The load could not be started."),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(failed.status, "failed");
    assert_eq!(
        failed.error.as_deref(),
        Some("The load could not be started.")
    );
    assert_eq!(failed.rows, None);

    // Without an error the same absence settles it as ingested.
    start(&pool, "up-1", "stock_raw", LoadMode::Replace, None).await;
    let done = mark_finished(&pool, "up-1", None, None, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.status, "ingested");

    // With a run attached, `None` is no longer what names it.
    start(&pool, "up-1", "stock_raw", LoadMode::Replace, None).await;
    attach_run(&pool, "up-1", "run-2").await.unwrap().unwrap();
    assert!(
        mark_finished(&pool, "up-1", None, None, Some(1))
            .await
            .unwrap()
            .is_none(),
        "a claim with a run is settled under that run"
    );
    assert!(
        mark_finished(&pool, "up-1", Some("run-2"), None, Some(1))
            .await
            .unwrap()
            .is_some()
    );
    Ok(())
}

/// Claim, then launch (review finding B2): the claim carries no run and
/// `attach_run` gives it the one the launch returned: once, on a loading row,
/// and without moving `updated_at`, which a fast run's end is compared to.
#[sqlx::test(migrations = "../../migrations")]
async fn attach_run_gives_a_claim_its_run_once_and_leaves_updated_at_alone(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-attach").await;
    add(&pool, "up-1", tenant_a, "").await;

    assert!(
        attach_run(&pool, "up-1", "run-1").await.unwrap().is_none(),
        "an upload nobody claimed has no load to give a run to"
    );
    assert!(
        attach_run(&pool, "up-missing", "run-1")
            .await
            .unwrap()
            .is_none()
    );

    let claimed = start(&pool, "up-1", "stock_raw", LoadMode::Replace, None).await;
    assert_eq!(claimed.status, "ingesting");
    assert!(
        claimed.run_id.is_none(),
        "the claim is made before the launch"
    );

    let attached = attach_run(&pool, "up-1", "run-1")
        .await
        .unwrap()
        .expect("a claim with no run takes one");
    assert_eq!(attached.run_id.as_deref(), Some("run-1"));
    assert_eq!(attached.status, "ingesting");
    assert_eq!(attached.bronze_table.as_deref(), Some("stock_raw"));
    assert_eq!(
        attached.updated_at, claimed.updated_at,
        "updated_at is the claim's time and stays it"
    );

    assert!(
        attach_run(&pool, "up-1", "run-2").await.unwrap().is_none(),
        "a run is attached once"
    );
    assert_eq!(
        get(&pool, "up-1").await.unwrap().unwrap().run_id.as_deref(),
        Some("run-1")
    );

    // A claim made with a run id already has one.
    add(&pool, "up-2", tenant_a, "").await;
    start(&pool, "up-2", "other_raw", LoadMode::Replace, Some("run-x")).await;
    assert!(attach_run(&pool, "up-2", "run-y").await.unwrap().is_none());

    // And a settled load has no claim left to attach to.
    mark_finished(&pool, "up-1", Some("run-1"), None, Some(3))
        .await
        .unwrap()
        .unwrap();
    assert!(attach_run(&pool, "up-1", "run-3").await.unwrap().is_none());
    Ok(())
}

/// The transitions the console offers again after a result: `ingested` and
/// `failed` both go back to `ingesting`, and the new attempt starts with no
/// reason and no count of the old one.
#[sqlx::test(migrations = "../../migrations")]
async fn an_ingested_or_failed_upload_can_be_loaded_again_from_a_clean_slate(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-reload").await;
    add(&pool, "up-1", tenant_a, "").await;

    start(&pool, "up-1", "stock_raw", LoadMode::Replace, Some("run-1")).await;
    let done = mark_finished(&pool, "up-1", Some("run-1"), None, Some(10))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((done.status.as_str(), done.rows), ("ingested", Some(10)));

    let again = start(&pool, "up-1", "stock_raw", LoadMode::Append, Some("run-2")).await;
    assert_eq!(again.status, "ingesting");
    assert_eq!(again.rows, None, "the last load's count is not this one's");
    assert_eq!(again.load_mode.as_deref(), Some("append"));
    assert_eq!(again.run_id.as_deref(), Some("run-2"));

    let failed = mark_finished(
        &pool,
        "up-1",
        Some("run-2"),
        Some("The file has no rows below the header row."),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(failed.status, "failed");

    let third = start(&pool, "up-1", "stock_raw", LoadMode::Replace, Some("run-3")).await;
    assert_eq!(third.status, "ingesting");
    assert!(
        third.error.is_none(),
        "the last load's reason is not this one's"
    );
    assert_eq!(third.load_mode.as_deref(), Some("replace"));
    Ok(())
}

// ── Who owns a table name (T6a, review finding B4) ─────────────────────────

/// The first claim on a name is made, the same tenant's is held again, and
/// another tenant's is refused. What `claim_table` answers is whether the claim
/// is the asking tenant's afterwards.
#[sqlx::test(migrations = "../../migrations")]
async fn claim_table_is_true_for_the_first_asker_and_the_holder_again_and_false_for_anyone_else(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-claim-a").await;
    let tenant_b = tenant(&pool, "uploads-claim-b").await;

    assert!(
        claim_table(&pool, tenant_a, "stock_raw", "up-a1")
            .await
            .unwrap(),
        "a name nobody holds is claimed"
    );
    assert!(
        claim_table(&pool, tenant_a, "stock_raw", "up-a2")
            .await
            .unwrap(),
        "held already: still this tenant's, whichever of its uploads asks"
    );
    assert!(
        !claim_table(&pool, tenant_b, "stock_raw", "up-b1")
            .await
            .unwrap(),
        "another tenant holds it"
    );
    assert!(
        !claim_table(&pool, tenant_b, "stock_raw", "up-b2")
            .await
            .unwrap(),
        "and asking again does not change that"
    );

    // The record is the first asker's, and nothing else was made.
    assert_eq!(
        claim_row(&pool, "stock_raw").await,
        Some((Some(tenant_a), "up-a1".to_owned())),
        "the claim keeps the upload that asked first and the tenant that held it"
    );
    let all: i64 = sqlx::query_scalar("SELECT count(*) FROM upload_table_claim")
        .fetch_one(&pool)
        .await?;
    assert_eq!(all, 1, "the refused asks made no claim");

    // A claim is of one name only.
    assert!(
        claim_table(&pool, tenant_b, "other_raw", "up-b1")
            .await
            .unwrap()
    );
    assert!(
        !claim_table(&pool, tenant_a, "other_raw", "up-a1")
            .await
            .unwrap()
    );
    Ok(())
}

/// Review finding B4: two tenants asking for one new name at the same moment
/// cannot both win. `claim_table` is one statement and the primary key is the
/// arbiter, so in every round, each with a name of its own, exactly one of the
/// two gets `true`. A check followed by an insert would let both through in
/// some round, or fail one of them with a unique violation, which `unwrap`
/// turns into a failure of this test.
#[sqlx::test(migrations = "../../migrations")]
async fn two_tenants_claiming_one_new_name_at_the_same_moment_one_wins(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-race-a").await;
    let tenant_b = tenant(&pool, "uploads-race-b").await;

    for round in 0..25 {
        let table = format!("race_{round}");
        let (a, b) = tokio::join!(
            claim_table(&pool, tenant_a, &table, "up-a"),
            claim_table(&pool, tenant_b, &table, "up-b"),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_ne!(a, b, "round {round}: exactly one claim wins (a={a}, b={b})");

        let (winner, loser) = if a {
            (tenant_a, tenant_b)
        } else {
            (tenant_b, tenant_a)
        };
        assert_eq!(
            table_claim(&pool, winner, &table).await.unwrap(),
            TableClaim::Ours,
            "round {round}"
        );
        assert_eq!(
            table_claim(&pool, loser, &table).await.unwrap(),
            TableClaim::Theirs,
            "round {round}"
        );
    }

    // The same tenant asking twice at once is no conflict: both are told it is
    // theirs, and the first asker's upload is the one recorded.
    let (first, second) = tokio::join!(
        claim_table(&pool, tenant_a, "twice_raw", "up-1"),
        claim_table(&pool, tenant_a, "twice_raw", "up-2"),
    );
    assert!(first.unwrap() && second.unwrap());
    let recorded = claim_row(&pool, "twice_raw").await.unwrap();
    assert_eq!(recorded.0, Some(tenant_a));
    assert!(["up-1", "up-2"].contains(&recorded.1.as_str()));
    Ok(())
}

/// `table_claims` is `table_claim` for a whole listing in one read: the same
/// answer for every name (nobody's, the asking tenant's, someone else's, a
/// tenant that is gone's), and a name nobody holds is simply not in the map.
#[sqlx::test(migrations = "../../migrations")]
async fn table_claims_answers_what_table_claim_answers_for_every_name_in_one_read(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-batch-a").await;
    let tenant_b = tenant(&pool, "uploads-batch-b").await;
    let gone = tenant(&pool, "uploads-batch-gone").await;
    claim(&pool, tenant_a, "a_raw", "up-a").await;
    claim(&pool, tenant_b, "b_raw", "up-b").await;
    claim(&pool, gone, "gone_raw", "up-gone").await;
    sqlx::query("DELETE FROM tenant WHERE id = $1")
        .bind(gone)
        .execute(&pool)
        .await?;
    // A listing of 250 tables the asking tenant holds, beside the three above.
    let mut names: Vec<String> = ["a_raw", "b_raw", "gone_raw", "free_raw"]
        .map(str::to_owned)
        .to_vec();
    for n in 0..250 {
        let name = format!("many_{n}");
        claim(&pool, tenant_a, &name, &format!("up-many-{n}")).await;
        names.push(name);
    }

    for asking in [tenant_a, tenant_b] {
        let batch = table_claims(&pool, asking, &names).await.unwrap();
        for name in &names {
            let one = table_claim(&pool, asking, name).await.unwrap();
            assert_eq!(
                batch.get(name).copied().unwrap_or(TableClaim::Unclaimed),
                one,
                "{name} as {asking}"
            );
        }
        assert!(
            !batch.contains_key("free_raw"),
            "a name nobody holds is not in the map"
        );
        assert_eq!(batch.len(), names.len() - 1);
    }
    assert!(
        table_claims(&pool, tenant_a, &[]).await.unwrap().is_empty(),
        "no names, no claims"
    );
    Ok(())
}

/// `table_claim` is the read the route makes before it asks the database to
/// decide: nobody's, the asking tenant's, or someone else's. Reading claims
/// nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn table_claim_answers_unclaimed_ours_or_theirs_and_claims_nothing(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-read-a").await;
    let tenant_b = tenant(&pool, "uploads-read-b").await;

    for asking in [tenant_a, tenant_b] {
        assert_eq!(
            table_claim(&pool, asking, "stock_raw").await.unwrap(),
            TableClaim::Unclaimed
        );
    }
    assert!(
        claim_row(&pool, "stock_raw").await.is_none(),
        "asking made no claim"
    );

    claim(&pool, tenant_a, "stock_raw", "up-a1").await;
    assert_eq!(
        table_claim(&pool, tenant_a, "stock_raw").await.unwrap(),
        TableClaim::Ours
    );
    assert_eq!(
        table_claim(&pool, tenant_b, "stock_raw").await.unwrap(),
        TableClaim::Theirs
    );
    assert_eq!(
        table_claim(&pool, tenant_a, "other_raw").await.unwrap(),
        TableClaim::Unclaimed,
        "a claim is of one name only"
    );
    Ok(())
}

/// What a connector's ingest spec asks (plan task T8): does ANY tenant hold
/// the name. No tenant is asking, so it is not `table_claim`.
#[sqlx::test(migrations = "../../migrations")]
async fn table_claimed_is_true_for_a_claim_of_any_tenant_and_false_for_a_name_nobody_asked_for(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-any-a").await;
    let tenant_b = tenant(&pool, "uploads-any-b").await;

    assert!(!table_claimed(&pool, "stock_raw").await.unwrap());
    claim(&pool, tenant_a, "stock_raw", "up-a1").await;
    claim(&pool, tenant_b, "other_raw", "up-b1").await;
    assert!(table_claimed(&pool, "stock_raw").await.unwrap());
    assert!(
        table_claimed(&pool, "other_raw").await.unwrap(),
        "the question has no tenant: another tenant's claim counts the same"
    );
    assert!(!table_claimed(&pool, "third_raw").await.unwrap());
    Ok(())
}

/// A claim whose tenant was deleted belongs to nobody (`ON DELETE SET NULL`,
/// the shape of `file_upload.tenant_id`), and nobody may take it over: no
/// tenant is told it is theirs, no tenant's claim succeeds, and it still counts
/// as claimed. The name stays reserved for good (fail closed).
#[sqlx::test(migrations = "../../migrations")]
async fn a_claim_whose_tenant_is_gone_belongs_to_nobody_and_stays_reserved(
    pool: PgPool,
) -> sqlx::Result<()> {
    let gone = tenant(&pool, "uploads-gone").await;
    let tenant_b = tenant(&pool, "uploads-gone-b").await;
    let tenant_c = tenant(&pool, "uploads-gone-c").await;
    claim(&pool, gone, "stock_raw", "up-gone").await;

    sqlx::query("DELETE FROM tenant WHERE id = $1")
        .bind(gone)
        .execute(&pool)
        .await?;

    assert_eq!(
        claim_row(&pool, "stock_raw").await,
        Some((None, "up-gone".to_owned())),
        "the claim stays, with no tenant"
    );
    for asking in [tenant_b, tenant_c] {
        assert!(
            !claim_table(&pool, asking, "stock_raw", "up-x")
                .await
                .unwrap(),
            "nobody takes over a claim that has no tenant"
        );
        assert_eq!(
            table_claim(&pool, asking, "stock_raw").await.unwrap(),
            TableClaim::Theirs,
            "it is no asking tenant's"
        );
    }
    assert_eq!(
        table_claim(&pool, gone, "stock_raw").await.unwrap(),
        TableClaim::Theirs,
        "not even the id of the tenant that is gone"
    );
    assert!(table_claimed(&pool, "stock_raw").await.unwrap());
    assert_eq!(
        claim_row(&pool, "stock_raw").await,
        Some((None, "up-gone".to_owned())),
        "and it is unchanged by the asks"
    );
    Ok(())
}

/// A claim is never released (review finding B4): not when the load it was
/// made for fails (the job may have written before it failed), not when the
/// upload is loaded into another table, and not when the upload is deleted.
#[sqlx::test(migrations = "../../migrations")]
async fn a_claim_is_never_released_by_a_failed_load_another_load_or_a_delete(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-keep-a").await;
    add(&pool, "up-1", tenant_a, "").await;

    claim(&pool, tenant_a, "stock_raw", "up-1").await;
    start(&pool, "up-1", "stock_raw", LoadMode::Replace, Some("run-1")).await;
    let failed = mark_finished(
        &pool,
        "up-1",
        Some("run-1"),
        Some("The load into the table failed."),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(failed.status, "failed");
    assert_eq!(
        table_claim(&pool, tenant_a, "stock_raw").await.unwrap(),
        TableClaim::Ours,
        "a failed load still holds the name"
    );

    claim(&pool, tenant_a, "other_raw", "up-1").await;
    start(&pool, "up-1", "other_raw", LoadMode::Replace, Some("run-2")).await;
    mark_finished(&pool, "up-1", Some("run-2"), None, Some(3))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        table_claim(&pool, tenant_a, "stock_raw").await.unwrap(),
        TableClaim::Ours,
        "loading the upload into another table does not release the first"
    );

    assert!(delete(&pool, "up-1").await.unwrap());
    for table in ["stock_raw", "other_raw"] {
        assert_eq!(
            table_claim(&pool, tenant_a, table).await.unwrap(),
            TableClaim::Ours,
            "{table}: deleting the upload does not release it"
        );
        assert!(table_claimed(&pool, table).await.unwrap(), "{table}");
        assert_eq!(
            claim_row(&pool, table).await,
            Some((Some(tenant_a), "up-1".to_owned())),
            "{table}: the record still names the upload that asked"
        );
    }
    Ok(())
}

/// The failure the review found (finding B4): tenant B's load into `t` fails
/// before it writes; tenant A then asks for `t`; B retries. With ownership read
/// from upload rows, A took `t` and B's retry replaced A's rows. With the claim
/// recorded, B's failed claim keeps A out and B's retry still passes.
#[sqlx::test(migrations = "../../migrations")]
async fn a_failed_claim_keeps_another_tenant_out_and_lets_its_own_tenant_retry(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-retry-a").await;
    let tenant_b = tenant(&pool, "uploads-retry-b").await;
    add(&pool, "up-a1", tenant_a, "").await;
    add(&pool, "up-b1", tenant_b, "").await;

    claim(&pool, tenant_b, "t", "up-b1").await;
    start(&pool, "up-b1", "t", LoadMode::Replace, None).await;
    mark_finished(
        &pool,
        "up-b1",
        None,
        Some("The load could not be started."),
        None,
    )
    .await
    .unwrap()
    .unwrap();

    assert!(
        !claim_table(&pool, tenant_a, "t", "up-a1").await.unwrap(),
        "B's claim stands although B's load failed"
    );
    assert_eq!(
        table_claim(&pool, tenant_a, "t").await.unwrap(),
        TableClaim::Theirs
    );

    assert!(
        claim_table(&pool, tenant_b, "t", "up-b1").await.unwrap(),
        "B's retry is B's own claim"
    );
    assert_eq!(
        table_claim(&pool, tenant_b, "t").await.unwrap(),
        TableClaim::Ours
    );
    start(&pool, "up-b1", "t", LoadMode::Replace, None).await;
    Ok(())
}

/// The other failure (finding B4): an upload that loaded `x` and is then
/// loaded into `y` names only `y`, so nothing in its row says an upload made
/// `x`. The claim on `x` does: another upload of the tenant may load into it,
/// another tenant may not, and `table_claimed` says a connector may not either.
#[sqlx::test(migrations = "../../migrations")]
async fn an_upload_loaded_into_one_table_and_then_another_leaves_the_first_claimed(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-two-tables-a").await;
    let tenant_b = tenant(&pool, "uploads-two-tables-b").await;
    add(&pool, "up-1", tenant_a, "").await;
    add(&pool, "up-2", tenant_a, "").await;

    claim(&pool, tenant_a, "x_raw", "up-1").await;
    start(&pool, "up-1", "x_raw", LoadMode::Replace, Some("run-1")).await;
    mark_finished(&pool, "up-1", Some("run-1"), None, Some(5))
        .await
        .unwrap()
        .unwrap();
    claim(&pool, tenant_a, "y_raw", "up-1").await;
    start(&pool, "up-1", "y_raw", LoadMode::Replace, Some("run-2")).await;

    let row = get(&pool, "up-1").await.unwrap().unwrap();
    assert_eq!(
        row.bronze_table.as_deref(),
        Some("y_raw"),
        "the row names only its last load"
    );
    for table in ["x_raw", "y_raw"] {
        assert_eq!(
            table_claim(&pool, tenant_a, table).await.unwrap(),
            TableClaim::Ours,
            "{table}"
        );
        assert!(table_claimed(&pool, table).await.unwrap(), "{table}");
    }

    // Another upload of the same tenant may load into the first table ...
    claim(&pool, tenant_a, "x_raw", "up-2").await;
    start(&pool, "up-2", "x_raw", LoadMode::Append, Some("run-3")).await;
    assert_eq!(
        claim_row(&pool, "x_raw").await,
        Some((Some(tenant_a), "up-1".to_owned())),
        "the claim is still the one the first upload made"
    );
    // ... another tenant may not.
    assert!(
        !claim_table(&pool, tenant_b, "x_raw", "up-b1")
            .await
            .unwrap()
    );
    assert_eq!(
        table_claim(&pool, tenant_b, "x_raw").await.unwrap(),
        TableClaim::Theirs
    );
    Ok(())
}

/// After a delete the claim remains, and a new upload of the tenant loads into
/// the table (finding B4; T5a's soft delete existed to keep this true).
#[sqlx::test(migrations = "../../migrations")]
async fn after_a_delete_the_claim_remains_and_a_new_upload_of_the_tenant_loads_into_the_table(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-after-delete-a").await;
    let tenant_b = tenant(&pool, "uploads-after-delete-b").await;
    add(&pool, "up-1", tenant_a, "").await;
    claim(&pool, tenant_a, "stock_raw", "up-1").await;
    start(&pool, "up-1", "stock_raw", LoadMode::Replace, Some("run-1")).await;
    mark_finished(&pool, "up-1", Some("run-1"), None, Some(3))
        .await
        .unwrap()
        .unwrap();

    assert!(delete(&pool, "up-1").await.unwrap());
    assert_eq!(rows_with_id(&pool, "up-1").await, 0, "the row is gone");

    add(&pool, "up-2", tenant_a, "").await;
    assert_eq!(
        table_claim(&pool, tenant_a, "stock_raw").await.unwrap(),
        TableClaim::Ours
    );
    claim(&pool, tenant_a, "stock_raw", "up-2").await;
    let again = start(&pool, "up-2", "stock_raw", LoadMode::Append, None).await;
    assert_eq!(again.bronze_table.as_deref(), Some("stock_raw"));

    assert!(
        !claim_table(&pool, tenant_b, "stock_raw", "up-b1")
            .await
            .unwrap(),
        "and it is still closed to another tenant"
    );
    Ok(())
}

/// The other half of the table check: another upload, of any tenant, is
/// loading into the name right now. The asking upload never blocks itself.
#[sqlx::test(migrations = "../../migrations")]
async fn table_being_loaded_sees_another_upload_loading_and_never_the_asker(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-busy-a").await;
    let tenant_b = tenant(&pool, "uploads-busy-b").await;
    add(&pool, "up-a1", tenant_a, "").await;
    add(&pool, "up-a2", tenant_a, "").await;
    add(&pool, "up-b1", tenant_b, "").await;

    assert!(
        !table_being_loaded(&pool, "stock_raw", "up-a2")
            .await
            .unwrap()
    );
    start(
        &pool,
        "up-a1",
        "stock_raw",
        LoadMode::Replace,
        Some("run-1"),
    )
    .await;

    assert!(
        table_being_loaded(&pool, "stock_raw", "up-a2")
            .await
            .unwrap()
    );
    assert!(
        table_being_loaded(&pool, "stock_raw", "up-b1")
            .await
            .unwrap(),
        "table names are shared by every tenant"
    );
    assert!(
        !table_being_loaded(&pool, "stock_raw", "up-a1")
            .await
            .unwrap(),
        "an upload's own load does not block itself"
    );
    assert!(
        !table_being_loaded(&pool, "other_raw", "up-a2")
            .await
            .unwrap()
    );

    mark_finished(&pool, "up-a1", Some("run-1"), None, Some(1))
        .await
        .unwrap();
    assert!(
        !table_being_loaded(&pool, "stock_raw", "up-a2")
            .await
            .unwrap(),
        "a finished load no longer holds the name"
    );
    Ok(())
}

/// Deleting is a real delete again (T6a; T5a had made it soft): the row goes,
/// the store reports whether one was deleted, and what the upload became is not
/// its to take back.
#[sqlx::test(migrations = "../../migrations")]
async fn delete_removes_the_row_once_and_leaves_its_table_claim(pool: PgPool) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-delete").await;
    add(&pool, "up-1", tenant_a, "").await;
    add(&pool, "up-2", tenant_a, "").await;
    claim(&pool, tenant_a, "stock_raw", "up-1").await;
    start(&pool, "up-1", "stock_raw", LoadMode::Replace, Some("run-1")).await;
    mark_finished(&pool, "up-1", Some("run-1"), None, Some(3))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rows_with_id(&pool, "up-1").await, 1);

    assert!(delete(&pool, "up-1").await.unwrap());
    assert_eq!(rows_with_id(&pool, "up-1").await, 0, "the row is gone");
    assert!(get(&pool, "up-1").await.unwrap().is_none());
    assert_eq!(
        rows_with_id(&pool, "up-2").await,
        1,
        "another upload is untouched"
    );

    assert!(
        !delete(&pool, "up-1").await.unwrap(),
        "a second delete finds nothing"
    );
    assert!(!delete(&pool, "up-missing").await.unwrap());
    assert_eq!(
        table_claim(&pool, tenant_a, "stock_raw").await.unwrap(),
        TableClaim::Ours,
        "the claim on the table the upload loaded is not the upload's to take back"
    );
    Ok(())
}

/// A delete cannot slip in between a request that has just claimed an upload
/// and its launch: the row is refused in SQL while it is loading.
#[sqlx::test(migrations = "../../migrations")]
async fn delete_refuses_an_upload_that_is_loading(pool: PgPool) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-delete-busy").await;
    add(&pool, "up-1", tenant_a, "").await;
    start(&pool, "up-1", "stock_raw", LoadMode::Replace, None).await;

    assert!(!delete(&pool, "up-1").await.unwrap(), "a bare claim");
    attach_run(&pool, "up-1", "run-1").await.unwrap().unwrap();
    assert!(!delete(&pool, "up-1").await.unwrap(), "a launched run");
    assert_eq!(rows_with_id(&pool, "up-1").await, 1);
    assert_eq!(
        get(&pool, "up-1").await.unwrap().unwrap().status,
        "ingesting"
    );

    mark_finished(&pool, "up-1", Some("run-1"), None, Some(3))
        .await
        .unwrap()
        .unwrap();
    assert!(delete(&pool, "up-1").await.unwrap());
    Ok(())
}

/// What a delete means for the reads the console makes: a deleted upload is
/// not listed, not found by id, in no tenant, not a duplicate and not loading,
/// its neighbours are unaffected, and nothing can be claimed, given a run or
/// settled on it any more.
#[sqlx::test(migrations = "../../migrations")]
async fn a_deleted_upload_is_not_listed_not_found_not_a_duplicate_and_cannot_be_loaded(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-gone-a").await;
    let sha = "e".repeat(64);
    add(&pool, "up-1", tenant_a, &sha).await;
    add(&pool, "up-2", tenant_a, &sha).await;
    set_created_at(&pool, "up-1", 1).await;
    assert_eq!(
        ids(&list(&pool, tenant_a, 100).await.unwrap()),
        ["up-2", "up-1"]
    );
    assert_eq!(
        find_by_sha256(&pool, tenant_a, &sha, "up-2")
            .await
            .unwrap()
            .unwrap()
            .id,
        "up-1"
    );

    assert!(delete(&pool, "up-1").await.unwrap());

    assert_eq!(ids(&list(&pool, tenant_a, 100).await.unwrap()), ["up-2"]);
    assert!(get(&pool, "up-1").await.unwrap().is_none());
    assert!(
        !upload_in_tenants(&pool, "up-1", &[tenant_a]).await.unwrap(),
        "the per-id routes answer 404 for a deleted upload"
    );
    assert!(upload_in_tenants(&pool, "up-2", &[tenant_a]).await.unwrap());
    assert!(
        find_by_sha256(&pool, tenant_a, &sha, "up-2")
            .await
            .unwrap()
            .is_none(),
        "a deleted upload's file is gone, so it is not an earlier copy of anything"
    );
    assert!(
        mark_ingesting(
            &pool,
            "up-1",
            &options(),
            "stock_raw",
            LoadMode::Replace,
            None
        )
        .await
        .unwrap()
        .is_none()
    );
    assert!(attach_run(&pool, "up-1", "run-1").await.unwrap().is_none());
    assert!(
        mark_finished(&pool, "up-1", None, None, Some(1))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !table_being_loaded(&pool, "stock_raw", "up-other")
            .await
            .unwrap(),
        "a deleted upload holds no name"
    );

    add(&pool, "up-3", tenant_a, &sha).await;
    assert_eq!(
        find_by_sha256(&pool, tenant_a, &sha, "up-2")
            .await
            .unwrap()
            .unwrap()
            .id,
        "up-3",
        "a live copy is still found"
    );
    Ok(())
}

/// `tenant_id` is `ON DELETE SET NULL`, the shape connectors have: a row
/// whose tenant is gone stays, and is invisible to every tenant-scoped read.
#[sqlx::test(migrations = "../../migrations")]
async fn deleting_a_tenant_leaves_its_uploads_without_a_tenant_and_invisible(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-orphan-a").await;
    add(&pool, "up-1", tenant_a, &"d".repeat(64)).await;

    sqlx::query("DELETE FROM tenant WHERE id = $1")
        .bind(tenant_a)
        .execute(&pool)
        .await?;

    let row = get(&pool, "up-1").await.unwrap().unwrap();
    assert_eq!(row.tenant_id, None);
    assert!(list(&pool, tenant_a, 100).await.unwrap().is_empty());
    assert!(!upload_in_tenants(&pool, "up-1", &[tenant_a]).await.unwrap());
    Ok(())
}

/// `load_mode` is `replace` or `append` in the database too, not only in the
/// Rust enum a handler goes through.
#[sqlx::test(migrations = "../../migrations")]
async fn the_database_refuses_a_load_mode_other_than_replace_or_append(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-mode-check").await;
    add(&pool, "up-1", tenant_a, "").await;

    for accepted in [LoadMode::Replace, LoadMode::Append] {
        sqlx::query("UPDATE file_upload SET load_mode = $1 WHERE id = 'up-1'")
            .bind(accepted.as_str())
            .execute(&pool)
            .await?;
    }
    let err = sqlx::query("UPDATE file_upload SET load_mode = 'merge' WHERE id = 'up-1'")
        .execute(&pool)
        .await
        .unwrap_err();
    assert!(
        err.as_database_error()
            .is_some_and(sqlx::error::DatabaseError::is_check_violation),
        "expected a CHECK violation, got {err:?}"
    );
    Ok(())
}

/// The first half of "does 0058 apply on a database that has 0057": `0057`
/// applied, no rows, then everything after it. (The other half, a fresh
/// database, is every `#[sqlx::test(migrations = ...)]` in this crate.)
#[sqlx::test(migrations = false)]
async fn migration_0058_applies_on_a_database_that_has_0057_and_no_rows(
    pool: PgPool,
) -> sqlx::Result<()> {
    migrations_up_to(57).run(&pool).await.unwrap();
    let before = file_upload_columns(&pool).await;
    assert!(before.contains(&"tenant".to_owned()));
    assert!(!before.contains(&"tenant_id".to_owned()));

    // Up to 0058 only: later migrations (`0090`, DATA-17) add their own
    // columns, and this test pins what 0058 alone adds and drops.
    migrations_up_to(58).run(&pool).await.unwrap();

    // Exactly what `0058` adds to `file_upload` and exactly what it drops. T5a
    // added a column here that T6a took out again (review finding B4); asking
    // for the exact sets is what says it is not there.
    let after = file_upload_columns(&pool).await;
    let added: Vec<&str> = after
        .iter()
        .filter(|column| !before.contains(column))
        .map(String::as_str)
        .collect();
    let dropped: Vec<&str> = before
        .iter()
        .filter(|column| !after.contains(column))
        .map(String::as_str)
        .collect();
    assert_eq!(added, ["tenant_id", "load_mode", "row_count"]);
    assert_eq!(dropped, ["tenant"], "the free-text tenant column is gone");

    // And the table of claims, empty.
    assert_eq!(
        table_columns(&pool, "upload_table_claim").await,
        ["bronze_table", "tenant_id", "upload_id", "claimed_at"]
    );
    let claims: i64 = sqlx::query_scalar("SELECT count(*) FROM upload_table_claim")
        .fetch_one(&pool)
        .await?;
    assert_eq!(claims, 0);
    Ok(())
}

/// The claim table's own rules, below the store function that uses them
/// (review finding B4): one row per table name, decided by the primary key; an
/// upload id is always recorded; a tenant that does not exist cannot hold a
/// claim, and `claim_table` says so as the foreign-key violation `insert`
/// answers too.
#[sqlx::test(migrations = "../../migrations")]
async fn the_claim_table_has_one_row_per_table_name_and_needs_an_upload_and_a_real_tenant(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-claim-shape").await;
    sqlx::query("INSERT INTO upload_table_claim (bronze_table, tenant_id, upload_id) VALUES ('t', $1, 'up-1')")
        .bind(tenant_a)
        .execute(&pool)
        .await?;

    let twice = sqlx::query(
        "INSERT INTO upload_table_claim (bronze_table, tenant_id, upload_id) VALUES ('t', $1, 'up-2')",
    )
    .bind(tenant_a)
    .execute(&pool)
    .await
    .unwrap_err();
    assert!(
        twice
            .as_database_error()
            .is_some_and(sqlx::error::DatabaseError::is_unique_violation),
        "the table name is the primary key, got {twice:?}"
    );

    let no_upload =
        sqlx::query("INSERT INTO upload_table_claim (bronze_table, tenant_id) VALUES ('u', $1)")
            .bind(tenant_a)
            .execute(&pool)
            .await
            .unwrap_err();
    assert_eq!(
        no_upload
            .as_database_error()
            .map(sqlx::error::DatabaseError::kind),
        Some(sqlx::error::ErrorKind::NotNullViolation),
        "{no_upload:?}"
    );

    let stranger = claim_table(&pool, Uuid::new_v4(), "v_raw", "up-3")
        .await
        .unwrap_err();
    assert!(
        matches!(stranger, StoreError::ForeignKeyViolation),
        "{stranger:?}"
    );
    assert!(claim_row(&pool, "v_raw").await.is_none());
    // A name that is already held answers false without a row of the asking
    // tenant ever being written, so there is no foreign key to violate: this is
    // what `claim_table`'s `# Errors` says.
    assert!(
        !claim_table(&pool, Uuid::new_v4(), "t", "up-4")
            .await
            .unwrap()
    );
    assert_eq!(
        claim_row(&pool, "t").await,
        Some((Some(tenant_a), "up-1".to_owned()))
    );

    let recent: bool = sqlx::query_scalar(
        "SELECT claimed_at <= now() AND claimed_at > now() - interval '1 minute' \
         FROM upload_table_claim WHERE bronze_table = 't'",
    )
    .fetch_one(&pool)
    .await?;
    assert!(recent, "claimed_at defaults to the time of the claim");
    Ok(())
}

/// What `0058` does to a row `0057` could in principle have held: it stays,
/// with no tenant, and every tenant-scoped read ignores it. Nothing wrote
/// such a row (the header of `0058` says why); this pins what would happen.
#[sqlx::test(migrations = false)]
async fn migration_0058_keeps_a_row_written_before_it_but_hides_it_from_every_tenant(
    pool: PgPool,
) -> sqlx::Result<()> {
    migrations_up_to(57).run(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO file_upload (id, original_filename, storage_key, tenant) \
         VALUES ('up-legacy', 'old.csv', 'uploads/legacy/up-legacy.csv', 'some-deployment')",
    )
    .execute(&pool)
    .await?;

    MIGRATOR.run(&pool).await.unwrap();

    let row = get(&pool, "up-legacy").await.unwrap().unwrap();
    assert_eq!(row.tenant_id, None);
    assert_eq!(row.status, "uploaded");
    let tenant_a = tenant(&pool, "uploads-legacy").await;
    assert!(list(&pool, tenant_a, 100).await.unwrap().is_empty());
    assert!(
        !upload_in_tenants(&pool, "up-legacy", &[tenant_a])
            .await
            .unwrap()
    );
    Ok(())
}

/// The migrations a database that stopped at `version` would have applied.
fn migrations_up_to(version: i64) -> Migrator {
    let upto: Vec<_> = MIGRATOR
        .iter()
        .filter(|m| m.version <= version)
        .cloned()
        .collect();
    Migrator {
        migrations: Cow::Owned(upto),
        ..Migrator::DEFAULT
    }
}

async fn file_upload_columns(pool: &PgPool) -> Vec<String> {
    table_columns(pool, "file_upload").await
}

async fn table_columns(pool: &PgPool, table: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT column_name::text FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = $1 \
         ORDER BY ordinal_position",
    )
    .bind(table)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// `uploads::LoadMode` is the one place the wire names live.
#[test]
fn load_mode_parses_exactly_the_two_lowercase_names_and_defaults_to_replace() {
    assert_eq!(LoadMode::parse("replace"), Some(LoadMode::Replace));
    assert_eq!(LoadMode::parse("append"), Some(LoadMode::Append));
    for refused in ["", "Replace", "APPEND", " append", "merge", "incremental"] {
        assert_eq!(LoadMode::parse(refused), None, "{refused:?}");
    }
    assert_eq!(LoadMode::default(), LoadMode::Replace);
    for mode in [LoadMode::Replace, LoadMode::Append] {
        assert_eq!(LoadMode::parse(mode.as_str()), Some(mode));
    }
}

// ── SEC-17: load limits ──────────────────────────────────────────────────

/// Add an upload recorded as uploaded by `uploaded_by`.
async fn add_by(pool: &PgPool, id: &str, tenant_id: Uuid, uploaded_by: &str) -> Upload {
    add(pool, id, tenant_id, "").await;
    sqlx::query("UPDATE file_upload SET uploaded_by = $2 WHERE id = $1")
        .bind(id)
        .bind(uploaded_by)
        .execute(pool)
        .await
        .unwrap();
    get(pool, id).await.unwrap().unwrap()
}

async fn start_limited(pool: &PgPool, id: &str, limits: LoadLimits) -> MarkOutcome {
    mark_ingesting_within_limits(
        pool,
        id,
        &options(),
        "limited_raw",
        LoadMode::Replace,
        limits,
        None,
        None,
    )
    .await
    .unwrap()
}

/// Four loads of one `uploaded_by` refuse a fifth; another `uploaded_by`
/// passes; the refused row is untouched.
#[sqlx::test(migrations = "../../migrations")]
async fn a_fifth_load_of_one_uploader_is_refused_and_another_uploader_passes(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-limit-user").await;
    let limits = LoadLimits {
        per_user: 4,
        total: 16,
        large: 2,
    };
    for n in 0..5 {
        add_by(&pool, &format!("up-mine-{n}"), tenant_a, "Ada").await;
    }
    add_by(&pool, "up-theirs", tenant_a, "Bob").await;

    for n in 0..4 {
        let outcome = start_limited(&pool, &format!("up-mine-{n}"), limits).await;
        assert!(matches!(outcome, MarkOutcome::Marked(_)), "load {n}");
    }
    assert_eq!(
        loads_under_limits(&pool, "up-mine-4", &[], limits)
            .await
            .unwrap(),
        LimitOutcome::LimitReached
    );
    let fifth = start_limited(&pool, "up-mine-4", limits).await;
    assert!(matches!(fifth, MarkOutcome::LimitReached));
    assert_eq!(
        get(&pool, "up-mine-4").await.unwrap().unwrap().status,
        "uploaded",
        "a refused load changes nothing"
    );

    assert_eq!(
        loads_under_limits(&pool, "up-theirs", &[], limits)
            .await
            .unwrap(),
        LimitOutcome::Under
    );
    let other = start_limited(&pool, "up-theirs", limits).await;
    assert!(matches!(other, MarkOutcome::Marked(_)));
    Ok(())
}

/// Sixteen loads in total refuse the next, whoever asks.
#[sqlx::test(migrations = "../../migrations")]
async fn the_seventeenth_load_in_total_is_refused(pool: PgPool) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-limit-total").await;
    let limits = LoadLimits {
        per_user: 4,
        total: 16,
        large: 2,
    };
    for n in 0..17 {
        add_by(
            &pool,
            &format!("up-{n}"),
            tenant_a,
            &format!("User {}", n / 4),
        )
        .await;
    }
    for n in 0..16 {
        let outcome = start_limited(&pool, &format!("up-{n}"), limits).await;
        assert!(matches!(outcome, MarkOutcome::Marked(_)), "load {n}");
    }
    let last = start_limited(&pool, "up-16", limits).await;
    assert!(matches!(last, MarkOutcome::LimitReached));
    Ok(())
}

/// A load that has ended gives its place back.
#[sqlx::test(migrations = "../../migrations")]
async fn a_load_that_ended_no_longer_counts(pool: PgPool) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-limit-ended").await;
    let limits = LoadLimits {
        per_user: 1,
        total: 16,
        large: 2,
    };
    add_by(&pool, "up-1", tenant_a, "Ada").await;
    add_by(&pool, "up-2", tenant_a, "Ada").await;
    assert!(matches!(
        start_limited(&pool, "up-1", limits).await,
        MarkOutcome::Marked(_)
    ));
    assert!(matches!(
        start_limited(&pool, "up-2", limits).await,
        MarkOutcome::LimitReached
    ));
    mark_finished(&pool, "up-1", None, None, Some(1))
        .await
        .unwrap();
    assert!(matches!(
        start_limited(&pool, "up-2", limits).await,
        MarkOutcome::Marked(_)
    ));
    Ok(())
}

/// A row that is already loading is `NotMarked`, as `mark_ingesting` answers
/// `None`, and an unknown id the same.
#[sqlx::test(migrations = "../../migrations")]
async fn marking_a_loading_or_unknown_upload_changes_no_row(pool: PgPool) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-limit-notmarked").await;
    let limits = LoadLimits {
        per_user: 4,
        total: 16,
        large: 2,
    };
    add_by(&pool, "up-1", tenant_a, "Ada").await;
    assert!(matches!(
        start_limited(&pool, "up-1", limits).await,
        MarkOutcome::Marked(_)
    ));
    assert!(matches!(
        start_limited(&pool, "up-1", limits).await,
        MarkOutcome::NotMarked
    ));
    assert!(matches!(
        start_limited(&pool, "up-missing", limits).await,
        MarkOutcome::NotMarked
    ));
    Ok(())
}

/// `SEC-17 review fix (SHOULD-FIX 1)`: a load that has been `ingesting` for
/// more than 6 hours does not count, so dead loads in a neglected tenant
/// cannot refuse everyone; fresh ones still do.
#[sqlx::test(migrations = "../../migrations")]
async fn loads_older_than_six_hours_do_not_count_against_the_limits(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-limit-stale").await;
    let limits = LoadLimits {
        per_user: 4,
        total: 16,
        large: 2,
    };
    for n in 0..16 {
        let id = format!("up-old-{n}");
        add_by(&pool, &id, tenant_a, &format!("User {}", n / 4)).await;
        assert!(matches!(
            start_limited(&pool, &id, limits).await,
            MarkOutcome::Marked(_)
        ));
    }
    add_by(&pool, "up-next", tenant_a, "Newcomer").await;
    assert_eq!(
        loads_under_limits(&pool, "up-next", &[], limits)
            .await
            .unwrap(),
        LimitOutcome::LimitReached
    );

    // `updated_at` has no trigger (0057): a direct UPDATE sticks.
    sqlx::query(
        "UPDATE file_upload SET updated_at = now() - interval '7 hours' WHERE id LIKE 'up-old-%'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        loads_under_limits(&pool, "up-next", &[], limits)
            .await
            .unwrap(),
        LimitOutcome::Under
    );
    assert!(matches!(
        start_limited(&pool, "up-next", limits).await,
        MarkOutcome::Marked(_)
    ));

    // Fresh again: five hours old still counts.
    sqlx::query(
        "UPDATE file_upload SET updated_at = now() - interval '5 hours' WHERE id LIKE 'up-old-%'",
    )
    .execute(&pool)
    .await
    .unwrap();
    add_by(&pool, "up-last", tenant_a, "Another").await;
    assert_eq!(
        loads_under_limits(&pool, "up-last", &[], limits)
            .await
            .unwrap(),
        LimitOutcome::LimitReached
    );
    Ok(())
}

// ── SRC-7 F6: lookup an upload by its run id ─────────────────────────────

/// `SRC-7` F6: the orchestrator reports a run, not an upload; the run id
/// finds the upload that claimed it, and an unknown run finds none.
#[sqlx::test(migrations = "../../migrations")]
async fn get_by_run_id_finds_the_upload_of_a_run_or_none(pool: PgPool) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-by-run").await;
    add(&pool, "up-1", tenant_a, "").await;
    add(&pool, "up-2", tenant_a, "").await;
    start(&pool, "up-1", "t1", LoadMode::Replace, Some("run-1")).await;
    start(&pool, "up-2", "t2", LoadMode::Replace, Some("run-2")).await;

    let found = get_by_run_id(&pool, "run-2").await.unwrap().unwrap();
    assert_eq!(found.id, "up-2");
    assert!(get_by_run_id(&pool, "run-none").await.unwrap().is_none());
    Ok(())
}

/// DATA-19 / D5: `list_claims` is what the lineage graph reads, so it
/// answers three questions at once — whose claims are visible, what the
/// file name still is, and what a claim whose upload was deleted says.
///
/// The tenant rule is `ConnectorFilter`'s, the one every tenant-scoped
/// read in this crate follows: `Some(t)` shows only `t`'s rows, so
/// another tenant's claim is invisible and a claim whose tenant was
/// deleted (`ON DELETE SET NULL`) belongs to nobody and is invisible to
/// EVERY tenant-scoped caller (fail closed, never "showed to everybody");
/// the unscoped `None` read shows every claim, both of those included.
#[sqlx::test(migrations = "../../migrations")]
async fn list_claims_shows_only_the_caller_s_tenant_and_names_the_upload_when_it_is_there(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-claims-a").await;
    let tenant_b = tenant(&pool, "uploads-claims-b").await;
    add(&pool, "up-a", tenant_a, "").await;
    add(&pool, "up-b", tenant_b, "").await;
    add(&pool, "up-orphan", tenant_a, "").await;
    claim(&pool, tenant_a, "a_raw", "up-a").await;
    claim(&pool, tenant_b, "b_raw", "up-b").await;
    claim(&pool, tenant_a, "orphan_raw", "up-orphan").await;
    // A claim whose tenant is gone belongs to nobody.
    sqlx::query("UPDATE upload_table_claim SET tenant_id = NULL WHERE bronze_table = 'b_raw'")
        .execute(&pool)
        .await?;

    assert_eq!(
        names(&list_claims(&pool, Some(tenant_a)).await.unwrap()),
        vec![
            ("a_raw", "up-a", Some("stock.csv")),
            ("orphan_raw", "up-orphan", Some("stock.csv")),
        ],
        "a tenant-scoped read shows this tenant's claims and never another's"
    );
    assert!(
        list_claims(&pool, Some(tenant_b)).await.unwrap().is_empty(),
        "a claim whose tenant was deleted is nobody's claim"
    );

    // The unscoped read shows every claim, including both that a
    // tenant-scoped caller cannot see.
    assert_eq!(
        names(&list_claims(&pool, None).await.unwrap()),
        vec![
            ("a_raw", "up-a", Some("stock.csv")),
            ("b_raw", "up-b", Some("stock.csv")),
            ("orphan_raw", "up-orphan", Some("stock.csv")),
        ]
    );

    // A claim outlives the upload that made it: deleting the upload's row
    // leaves the claim, and the name goes with it rather than a guess.
    delete(&pool, "up-a").await.unwrap();
    let after = list_claims(&pool, Some(tenant_a)).await.unwrap();
    assert_eq!(
        names(&after),
        vec![
            ("a_raw", "up-a", None),
            ("orphan_raw", "up-orphan", Some("stock.csv")),
        ],
        "a deleted upload leaves its claim, with no file name to show"
    );
    Ok(())
}

// ── chunked uploads (DATA-17 T1.1, `0090_upload_parts.sql`) ─────────────

/// Open a session of `tenant_id` the way the sessions route does.
async fn open_session(pool: &PgPool, id: &str, tenant_id: Uuid) -> Upload {
    let key = format!("uploads/{tenant_id}/{id}.csv");
    insert_receiving(
        pool,
        &NewReceiving {
            id,
            original_filename: "big.csv",
            storage_key: &key,
            content_type: "text/csv",
            declared_size: 20_000_000,
            multipart_id: "mp-secret-id",
            uploaded_by: "Test User",
            tenant_id,
        },
    )
    .await
    .unwrap()
}

fn part(number: i32, size: i64, etag: &str) -> UploadPart {
    UploadPart {
        part_number: number,
        size_bytes: size,
        etag: etag.to_owned(),
        sha256: format!("sha-{number}-{etag}"),
    }
}

/// A session is a `receiving` row with its declared size and multipart id;
/// the multipart id and digest never reach the wire.
#[sqlx::test(migrations = "../../migrations")]
async fn a_session_is_a_receiving_row_whose_multipart_id_never_reaches_the_wire(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-session").await;
    let row = open_session(&pool, "up-s1", tenant_a).await;
    assert_eq!(row.status, "receiving");
    assert_eq!(row.declared_size, Some(20_000_000));
    assert_eq!(row.multipart_id.as_deref(), Some("mp-secret-id"));
    assert_eq!(row.size_bytes, 0, "no byte is stored yet");

    let wire = serde_json::to_value(&row).unwrap();
    assert_eq!(wire["status"], "receiving");
    assert_eq!(wire["declaredSize"], 20_000_000);
    assert!(wire.get("multipartId").is_none(), "{wire}");
    assert!(wire.get("multipart_id").is_none(), "{wire}");
    assert!(wire.get("partsDigest").is_none(), "{wire}");
    assert!(!wire.to_string().contains("mp-secret-id"));

    // A file that arrived in one request has no declared size on the wire.
    let plain = add(&pool, "up-plain", tenant_a, "").await;
    assert_eq!(plain.declared_size, None);
    assert!(
        serde_json::to_value(&plain)
            .unwrap()
            .get("declaredSize")
            .is_none()
    );
    // The tenant rule is the same as for any upload.
    assert!(
        upload_in_tenants(&pool, "up-s1", &[tenant_a])
            .await
            .unwrap()
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_database_refuses_a_session_declaring_no_bytes(pool: PgPool) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-session-zero").await;
    let err = insert_receiving(
        &pool,
        &NewReceiving {
            id: "up-zero",
            original_filename: "empty.csv",
            storage_key: "uploads/x/up-zero.csv",
            content_type: "text/csv",
            declared_size: 0,
            multipart_id: "mp",
            uploaded_by: "Test User",
            tenant_id: tenant_a,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, StoreError::Database(_)), "{err:?}");
    // And a repeated id is the usual conflict.
    open_session(&pool, "up-dup", tenant_a).await;
    let err = insert_receiving(
        &pool,
        &NewReceiving {
            id: "up-dup",
            original_filename: "big.csv",
            storage_key: "uploads/x/other.csv",
            content_type: "text/csv",
            declared_size: 5,
            multipart_id: "mp",
            uploaded_by: "Test User",
            tenant_id: tenant_a,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, StoreError::Conflict), "{err:?}");
    Ok(())
}

/// Pieces may arrive in any order; the list is by part number; a piece sent
/// again replaces the earlier record instead of adding a second.
#[sqlx::test(migrations = "../../migrations")]
async fn pieces_are_listed_by_number_and_a_piece_sent_again_replaces_the_earlier_one(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-parts").await;
    open_session(&pool, "up-p1", tenant_a).await;
    assert_eq!(
        list_parts(&pool, "up-p1").await.unwrap(),
        Vec::<UploadPart>::new()
    );

    for p in [
        part(3, 100, "c"),
        part(1, 8_388_608, "a"),
        part(2, 8_388_608, "b"),
    ] {
        assert!(record_part(&pool, "up-p1", &p).await.unwrap());
    }
    let listed = list_parts(&pool, "up-p1").await.unwrap();
    assert_eq!(
        listed.iter().map(|p| p.part_number).collect::<Vec<_>>(),
        [1, 2, 3]
    );

    // Part 2 again, with other bytes: one row, the last copy.
    assert!(
        record_part(&pool, "up-p1", &part(2, 8_388_608, "b2"))
            .await
            .unwrap()
    );
    let listed = list_parts(&pool, "up-p1").await.unwrap();
    assert_eq!(listed.len(), 3);
    assert_eq!(listed[1], part(2, 8_388_608, "b2"));
    Ok(())
}

/// Only a `receiving` upload takes a piece, and the rows are bounded by the
/// table's own checks.
#[sqlx::test(migrations = "../../migrations")]
async fn only_a_receiving_upload_takes_a_piece_and_the_table_bounds_the_numbers(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-parts-state").await;
    add(&pool, "up-whole", tenant_a, "").await;
    assert!(
        !record_part(&pool, "up-whole", &part(1, 10, "a"))
            .await
            .unwrap(),
        "an uploaded file takes no piece"
    );
    assert!(
        !record_part(&pool, "up-missing", &part(1, 10, "a"))
            .await
            .unwrap()
    );

    open_session(&pool, "up-p2", tenant_a).await;
    for bad in [part(0, 10, "a"), part(10_001, 10, "a"), part(1, 0, "a")] {
        let err = record_part(&pool, "up-p2", &bad).await.unwrap_err();
        assert!(matches!(err, StoreError::Database(_)), "{bad:?}: {err:?}");
    }
    assert!(
        record_part(&pool, "up-p2", &part(10_000, 10, "z"))
            .await
            .unwrap()
    );
    Ok(())
}

/// Completing moves the row to `uploaded`, records what the store assembled,
/// clears the multipart id and drops the piece records; it happens once.
#[sqlx::test(migrations = "../../migrations")]
async fn finishing_a_session_makes_an_uploaded_file_and_forgets_its_pieces(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-finish").await;
    open_session(&pool, "up-f1", tenant_a).await;
    record_part(&pool, "up-f1", &part(1, 10, "a"))
        .await
        .unwrap();

    let digest = [7u8; 32];
    let done = finish_receiving(&pool, "up-f1", 10, &digest)
        .await
        .unwrap()
        .expect("a receiving upload finishes");
    assert_eq!(done.status, "uploaded");
    assert_eq!(done.size_bytes, 10);
    assert_eq!(done.multipart_id, None);
    assert_eq!(
        done.sha256, "",
        "no hash of the whole bytes exists, and none is made up"
    );
    assert_eq!(done.parts_digest.as_deref(), Some(&digest[..]));
    assert_eq!(
        list_parts(&pool, "up-f1").await.unwrap(),
        Vec::<UploadPart>::new()
    );
    // A late piece is refused: the file is assembled.
    assert!(
        !record_part(&pool, "up-f1", &part(1, 10, "a"))
            .await
            .unwrap()
    );
    // And it finishes only once.
    assert!(
        finish_receiving(&pool, "up-f1", 10, &digest)
            .await
            .unwrap()
            .is_none()
    );
    Ok(())
}

/// Deleting a session removes its piece records with it.
#[sqlx::test(migrations = "../../migrations")]
async fn deleting_a_session_removes_its_pieces(pool: PgPool) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-session-delete").await;
    open_session(&pool, "up-d1", tenant_a).await;
    record_part(&pool, "up-d1", &part(1, 10, "a"))
        .await
        .unwrap();
    assert!(delete(&pool, "up-d1").await.unwrap());
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM file_upload_part")
        .fetch_one(&pool)
        .await?;
    assert_eq!(left, 0);
    Ok(())
}

/// The sweep's query: only `receiving` rows, only past the age, oldest first.
#[sqlx::test(migrations = "../../migrations")]
async fn stale_receiving_finds_only_old_unfinished_sessions_oldest_first(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-stale").await;
    open_session(&pool, "up-new", tenant_a).await;
    open_session(&pool, "up-old", tenant_a).await;
    open_session(&pool, "up-older", tenant_a).await;
    set_created_at(&pool, "up-old", 25).await;
    set_created_at(&pool, "up-older", 48).await;
    // An old file that is not a session is never swept.
    add(&pool, "up-whole-old", tenant_a, "").await;
    set_created_at(&pool, "up-whole-old", 100).await;

    let stale = stale_receiving(&pool, 24, 100).await.unwrap();
    assert_eq!(
        stale.iter().map(|u| u.id.as_str()).collect::<Vec<_>>(),
        ["up-older", "up-old"]
    );
    assert_eq!(stale[0].multipart_id.as_deref(), Some("mp-secret-id"));
    assert_eq!(stale_receiving(&pool, 24, 1).await.unwrap().len(), 1);
    assert!(stale_receiving(&pool, 72, 100).await.unwrap().is_empty());
    Ok(())
}

/// The duplicate check for files never held whole: same tenant, same
/// digest, never the asker.
#[sqlx::test(migrations = "../../migrations")]
async fn find_by_parts_digest_sees_only_its_own_tenant_and_never_the_excluded_upload(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-digest-a").await;
    let tenant_b = tenant(&pool, "uploads-digest-b").await;
    let digest = [9u8; 32];
    for (id, owner) in [
        ("up-g1", tenant_a),
        ("up-g2", tenant_a),
        ("up-g3", tenant_b),
    ] {
        open_session(&pool, id, owner).await;
        finish_receiving(&pool, id, 10, &digest)
            .await
            .unwrap()
            .unwrap();
    }
    let found = find_by_parts_digest(&pool, tenant_a, &digest, "up-g2")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.id, "up-g1");
    assert!(
        find_by_parts_digest(&pool, tenant_a, &digest, "up-g1")
            .await
            .unwrap()
            .is_some_and(|u| u.id == "up-g2")
    );
    assert!(
        find_by_parts_digest(&pool, tenant_a, &[1u8; 32], "none")
            .await
            .unwrap()
            .is_none()
    );
    Ok(())
}

/// `0090` applies on a database that already holds an upload, leaves it as
/// it was, and the new columns are NULL for it.
#[sqlx::test(migrations = false)]
async fn migration_0090_leaves_an_earlier_upload_as_it_was(pool: PgPool) -> sqlx::Result<()> {
    migrations_up_to(84).run(&pool).await.unwrap();
    let tenant_a = tenant(&pool, "uploads-0090").await;
    // Raw SQL: `insert` returns the new columns, which do not exist yet.
    sqlx::query(
        "INSERT INTO file_upload (id, original_filename, storage_key, sha256, tenant_id) \
         VALUES ('up-before', 'old.csv', 'uploads/before/up-before.csv', 'abc', $1)",
    )
    .bind(tenant_a)
    .execute(&pool)
    .await?;

    MIGRATOR.run(&pool).await.unwrap();

    let row = get(&pool, "up-before").await.unwrap().unwrap();
    assert_eq!(row.status, "uploaded");
    assert_eq!(row.sha256, "abc");
    assert_eq!(row.declared_size, None);
    assert_eq!(row.multipart_id, None);
    assert_eq!(row.parts_digest, None);
    assert_eq!(
        table_columns(&pool, "file_upload_part").await,
        [
            "upload_id",
            "part_number",
            "size_bytes",
            "etag",
            "sha256",
            "received_at"
        ]
    );
    Ok(())
}

/// Phase 3 slice 1 review SHOULD-FIX 1: the count the session cap reads is of
/// `receiving` rows of one uploader, and nothing else.
#[sqlx::test(migrations = "../../migrations")]
async fn count_receiving_counts_only_open_sessions_of_one_uploader(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-count").await;
    assert_eq!(count_receiving(&pool, "Test User").await.unwrap(), 0);
    open_session(&pool, "up-c1", tenant_a).await;
    open_session(&pool, "up-c2", tenant_a).await;
    add(&pool, "up-c3", tenant_a, "").await; // uploaded by "Test User", but not receiving
    assert_eq!(count_receiving(&pool, "Test User").await.unwrap(), 2);
    assert_eq!(count_receiving(&pool, "Someone Else").await.unwrap(), 0);
    finish_receiving(&pool, "up-c1", 10, &[1u8; 32])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(count_receiving(&pool, "Test User").await.unwrap(), 1);
    Ok(())
}

/// DATA-18: the column list is written by the claim, shown on the wire as
/// `columns`, kept with the report, and cleared by the next claim.
#[sqlx::test(migrations = "../../migrations")]
async fn a_column_list_belongs_to_the_load_that_was_told_it_and_the_next_claim_clears_it(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-columns").await;
    add(&pool, "up-col", tenant_a, "").await;
    let spec = json!([{ "source": "Qty", "name": "qty", "type": "integer" }]);
    let limits = LoadLimits {
        per_user: 5,
        total: 5,
        large: 2,
    };

    let MarkOutcome::Marked(loading) = mark_ingesting_within_limits(
        &pool,
        "up-col",
        &options(),
        "stock_raw",
        LoadMode::Replace,
        limits,
        Some(&spec),
        Some("null"),
    )
    .await
    .unwrap() else {
        panic!("the upload is loadable");
    };
    assert_eq!(loading.column_spec.as_ref().map(|j| &j.0), Some(&spec));
    assert_eq!(loading.on_bad_value.as_deref(), Some("null"));
    let wire = serde_json::to_value(&*loading).unwrap();
    assert_eq!(wire["columns"], spec);
    assert_eq!(wire["onBadValue"], "null");
    assert!(wire.get("badValues").is_none());
    attach_run(&pool, "up-col", "run-1").await.unwrap().unwrap();

    let report = json!({ "count": 1, "byColumn": [{ "column": "qty", "count": 1 }], "rows": [] });
    // `REL-15`: the report and the terminal status land in one update. The row
    // that update returns already carries both; no reader can see one first.
    let settled =
        mark_finished_with_bad_values(&pool, "up-col", Some("run-1"), None, Some(3), Some(&report))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(settled.status, "ingested");
    assert_eq!(settled.bad_values.as_ref().map(|j| &j.0), Some(&report));
    let done = get(&pool, "up-col").await.unwrap().unwrap();
    assert_eq!(done.bad_values.as_ref().map(|j| &j.0), Some(&report));
    assert_eq!(serde_json::to_value(&done).unwrap()["badValues"], report);
    assert_eq!(
        done.column_spec.as_ref().map(|j| &j.0),
        Some(&spec),
        "kept for Try again"
    );

    // The next claim starts from a clean slate, with or without a list.
    start(
        &pool,
        "up-col",
        "stock_raw",
        LoadMode::Replace,
        Some("run-2"),
    )
    .await;
    let again = get(&pool, "up-col").await.unwrap().unwrap();
    assert!(
        again.column_spec.is_none() && again.on_bad_value.is_none() && again.bad_values.is_none()
    );

    // The database refuses any other word.
    mark_finished(&pool, "up-col", Some("run-2"), None, None)
        .await
        .unwrap()
        .unwrap();
    let refused = mark_ingesting_within_limits(
        &pool,
        "up-col",
        &options(),
        "stock_raw",
        LoadMode::Replace,
        limits,
        Some(&spec),
        Some("ignore"),
    )
    .await;
    assert!(
        matches!(refused, Err(StoreError::Database(_))),
        "{refused:?}"
    );
    Ok(())
}

// ── several files, one load (DATA-17 slice 5, `0092_upload_loaded_with.sql`) ──

/// Claim `id` with `also` as one load into `table`, under generous limits.
async fn start_group(pool: &PgPool, id: &str, also: &[&str], table: &str) -> MarkOutcome {
    start_group_within(
        pool,
        id,
        also,
        table,
        LoadLimits {
            per_user: 5,
            total: 5,
            large: 2,
        },
    )
    .await
}

async fn start_group_within(
    pool: &PgPool,
    id: &str,
    also: &[&str],
    table: &str,
    limits: LoadLimits,
) -> MarkOutcome {
    let also: Vec<String> = also.iter().map(|id| (*id).to_owned()).collect();
    mark_group_within_limits(
        pool,
        id,
        &also,
        &LoadClaim {
            parse_options: &options(),
            bronze_table: table,
            load_mode: LoadMode::Append,
            column_spec: None,
            on_bad_value: None,
            folder: ClaimFolder::Keep,
        },
        limits,
    )
    .await
    .unwrap()
}

/// `(status, loaded_with, run_id, error, row_count)` of each of `ids`, in order.
async fn states(
    pool: &PgPool,
    ids: &[&str],
) -> Vec<(
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
)> {
    let mut rows = Vec::new();
    for id in ids {
        rows.push(
            sqlx::query_as(
                "SELECT status, loaded_with, run_id, error, row_count FROM file_upload WHERE id = $1",
            )
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap(),
        );
    }
    rows
}

/// The claim takes every file in one transaction: each is loading with the same table,
/// mode and reading, the others point at the primary, and the primary alone has no pointer.
#[sqlx::test(migrations = "../../migrations")]
async fn a_group_claim_marks_every_file_as_loading_and_points_the_others_at_the_primary(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-group-claim").await;
    for id in ["up-1", "up-2", "up-3"] {
        add(&pool, id, tenant_a, "").await;
    }

    let MarkOutcome::Marked(primary) =
        start_group(&pool, "up-1", &["up-2", "up-3"], "stock_raw").await
    else {
        panic!("the group is loadable");
    };
    assert_eq!(primary.id, "up-1");
    assert!(primary.loaded_with.is_none());
    let rows = states(&pool, &["up-1", "up-2", "up-3"]).await;
    assert_eq!(
        rows.iter()
            .map(|r| (r.0.as_str(), r.1.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("ingesting", None),
            ("ingesting", Some("up-1")),
            ("ingesting", Some("up-1"))
        ]
    );
    let second = get(&pool, "up-2").await.unwrap().unwrap();
    assert_eq!(second.bronze_table.as_deref(), Some("stock_raw"));
    assert_eq!(second.load_mode.as_deref(), Some("append"));
    assert_eq!(
        second.parse_options.as_ref().map(|j| &j.0),
        Some(&options())
    );
    assert_eq!(serde_json::to_value(&second).unwrap()["loadedWith"], "up-1");
    assert!(
        serde_json::to_value(&*primary)
            .unwrap()
            .get("loadedWith")
            .is_none(),
        "the primary has no pointer on the wire"
    );
    Ok(())
}

/// A load is one place against the limits however many files it holds: three files are
/// one load, so a limit of one load per person is reached by a second load and not by the
/// files of the first.
#[sqlx::test(migrations = "../../migrations")]
async fn a_group_counts_as_one_load_against_the_limits(pool: PgPool) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-group-limit").await;
    for id in ["up-1", "up-2", "up-3", "up-4"] {
        add(&pool, id, tenant_a, "").await;
    }
    let one = LoadLimits {
        per_user: 2,
        total: 2,
        large: 2,
    };
    assert!(matches!(
        start_group_within(&pool, "up-1", &["up-2", "up-3"], "stock_raw", one).await,
        MarkOutcome::Marked(_)
    ));
    assert_eq!(
        loads_under_limits(&pool, "up-4", &[], one).await.unwrap(),
        LimitOutcome::Under,
        "three files are one load, not three"
    );
    assert!(matches!(
        start_group_within(&pool, "up-4", &[], "other_raw", one).await,
        MarkOutcome::Marked(_)
    ));
    let (all,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM file_upload WHERE status = 'ingesting' AND loaded_with IS NULL",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(all, 2);
    assert_eq!(
        loads_under_limits(&pool, "up-4", &[], one).await.unwrap(),
        LimitOutcome::LimitReached,
        "two loads are the limit"
    );
    Ok(())
}

/// A file that cannot be taken stops the whole claim and leaves every row as it was: one
/// that is loading, one still being received, one that is gone, one of another tenant.
#[sqlx::test(migrations = "../../migrations")]
async fn a_group_claim_with_a_file_that_cannot_be_taken_changes_nothing(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-group-refused-a").await;
    let tenant_b = tenant(&pool, "uploads-group-refused-b").await;
    for id in ["up-1", "up-2", "up-busy"] {
        add(&pool, id, tenant_a, "").await;
    }
    add(&pool, "up-other", tenant_b, "").await;
    start(
        &pool,
        "up-busy",
        "busy_raw",
        LoadMode::Replace,
        Some("run-0"),
    )
    .await;
    insert_receiving(
        &pool,
        &NewReceiving {
            id: "up-sess",
            original_filename: "big.csv",
            storage_key: "uploads/x/up-sess.csv",
            content_type: "text/csv",
            declared_size: 10,
            multipart_id: "mp",
            uploaded_by: "Test User",
            tenant_id: tenant_a,
        },
    )
    .await
    .unwrap();

    for other in ["up-busy", "up-sess", "up-gone", "up-other"] {
        let outcome = start_group(&pool, "up-1", &["up-2", other], "stock_raw").await;
        assert!(
            matches!(outcome, MarkOutcome::GroupNotMarked),
            "{other}: {outcome:?}"
        );
        let rows = states(&pool, &["up-1", "up-2"]).await;
        assert!(
            rows.iter().all(|r| r.0 == "uploaded" && r.1.is_none()),
            "{other}: nothing was claimed: {rows:?}"
        );
    }
    // The primary that is already loading is the old answer.
    assert!(matches!(
        start_group(&pool, "up-busy", &["up-2"], "stock_raw").await,
        MarkOutcome::NotMarked
    ));
    assert_eq!(states(&pool, &["up-2"]).await[0].0, "uploaded");
    Ok(())
}

/// Settling the primary settles the files that loaded with it, in the one transaction and
/// with its reason; their own count is not measured and stays NULL, never 0.
#[sqlx::test(migrations = "../../migrations")]
async fn settling_the_primary_settles_the_files_that_loaded_with_it(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-group-settle").await;
    for id in ["up-1", "up-2", "up-3", "up-4", "up-5"] {
        add(&pool, id, tenant_a, "").await;
    }
    start_group(&pool, "up-1", &["up-2", "up-3"], "stock_raw").await;
    attach_run(&pool, "up-1", "run-1").await.unwrap().unwrap();
    // A group that is not this one is not touched.
    start_group(&pool, "up-4", &["up-5"], "other_raw").await;
    attach_run(&pool, "up-4", "run-4").await.unwrap().unwrap();

    // A run the primary does not hold settles nothing.
    assert!(
        mark_finished(&pool, "up-1", Some("run-other"), None, Some(9))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(states(&pool, &["up-2"]).await[0].0, "ingesting");

    let done = mark_finished(&pool, "up-1", Some("run-1"), None, Some(30))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((done.status.as_str(), done.rows), ("ingested", Some(30)));
    let rows = states(&pool, &["up-2", "up-3", "up-5"]).await;
    assert_eq!(
        rows,
        vec![
            (
                "ingested".to_owned(),
                Some("up-1".to_owned()),
                None,
                None,
                None
            ),
            (
                "ingested".to_owned(),
                Some("up-1".to_owned()),
                None,
                None,
                None
            ),
            (
                "ingesting".to_owned(),
                Some("up-4".to_owned()),
                None,
                None,
                None
            ),
        ]
    );

    // A failure carries its reason to every file, and no count.
    mark_finished(&pool, "up-4", Some("run-4"), Some("The load failed."), None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        states(&pool, &["up-5"]).await[0],
        (
            "failed".to_owned(),
            Some("up-4".to_owned()),
            None,
            Some("The load failed.".to_owned()),
            None
        )
    );
    Ok(())
}

/// A claim of a file, or of its primary, lets go of the files it led before; deleting a
/// primary that finished leaves the others loose; a file that was a member can load alone.
#[sqlx::test(migrations = "../../migrations")]
async fn a_later_claim_lets_go_of_the_earlier_group_and_a_deleted_primary_leaves_no_pointer(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-group-release").await;
    for id in ["up-1", "up-2", "up-3"] {
        add(&pool, id, tenant_a, "").await;
    }
    start_group(&pool, "up-1", &["up-2", "up-3"], "stock_raw").await;
    attach_run(&pool, "up-1", "run-1").await.unwrap().unwrap();
    mark_finished(&pool, "up-1", Some("run-1"), None, Some(3))
        .await
        .unwrap()
        .unwrap();

    // The primary loads alone: the files it led are no longer its own.
    start_group(&pool, "up-1", &[], "stock_raw").await;
    let rows = states(&pool, &["up-1", "up-2", "up-3"]).await;
    assert_eq!(
        rows.iter()
            .map(|r| (r.0.as_str(), r.1.as_deref()))
            .collect::<Vec<_>>(),
        vec![("ingesting", None), ("ingested", None), ("ingested", None)]
    );
    attach_run(&pool, "up-1", "run-2").await.unwrap().unwrap();
    mark_finished(&pool, "up-1", Some("run-2"), None, Some(1))
        .await
        .unwrap()
        .unwrap();

    // A new group, then the primary goes: the others stay and lose the pointer.
    start_group(&pool, "up-2", &["up-3"], "stock_raw").await;
    attach_run(&pool, "up-2", "run-3").await.unwrap().unwrap();
    mark_finished(&pool, "up-2", Some("run-3"), None, Some(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(states(&pool, &["up-3"]).await[0].1.as_deref(), Some("up-2"));
    assert!(delete(&pool, "up-2").await.unwrap());
    let kept = states(&pool, &["up-3"]).await;
    assert_eq!(
        (kept[0].0.as_str(), kept[0].1.as_deref()),
        ("ingested", None)
    );

    // A member loads alone: the single-file claim clears the pointer too.
    start_group(&pool, "up-1", &["up-3"], "stock_raw").await;
    attach_run(&pool, "up-1", "run-4").await.unwrap().unwrap();
    mark_finished(&pool, "up-1", Some("run-4"), None, Some(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(states(&pool, &["up-3"]).await[0].1.as_deref(), Some("up-1"));
    start(&pool, "up-3", "stock_raw", LoadMode::Replace, Some("run-5")).await;
    assert!(states(&pool, &["up-3"]).await[0].1.is_none());
    Ok(())
}

/// Lineage says "<file> and N more" from this count: the files that loaded with the claim's
/// upload, of the claim's own tenant, and only while they still point at it.
#[sqlx::test(migrations = "../../migrations")]
async fn list_claims_counts_the_files_that_loaded_with_the_claiming_upload(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-group-lineage-a").await;
    let tenant_b = tenant(&pool, "uploads-group-lineage-b").await;
    for id in ["up-1", "up-2", "up-3", "up-solo"] {
        add(&pool, id, tenant_a, "").await;
    }
    add(&pool, "up-b", tenant_b, "").await;
    claim(&pool, tenant_a, "stock_raw", "up-1").await;
    claim(&pool, tenant_a, "solo_raw", "up-solo").await;
    start_group(&pool, "up-1", &["up-2", "up-3"], "stock_raw").await;
    // A row of another tenant that says it loaded with up-1 is not counted, whatever it says.
    sqlx::query("UPDATE file_upload SET loaded_with = 'up-1' WHERE id = 'up-b'")
        .execute(&pool)
        .await?;

    let counts = |rows: Vec<ClaimedTable>| -> Vec<(String, i64)> {
        rows.into_iter()
            .map(|c| (c.bronze_table, c.also_loaded))
            .collect()
    };
    assert_eq!(
        counts(list_claims(&pool, Some(tenant_a)).await.unwrap()),
        vec![("solo_raw".to_owned(), 0), ("stock_raw".to_owned(), 2)]
    );
    Ok(())
}

// ── DATA-37: the limit on large loads ─────────────────────────────────────

/// An upload of `size_bytes`, recorded as uploaded by `uploaded_by`.
async fn add_sized(
    pool: &PgPool,
    id: &str,
    tenant_id: Uuid,
    uploaded_by: &str,
    size_bytes: i64,
) -> Upload {
    let key = format!("uploads/{tenant_id}/{id}.csv");
    insert(
        pool,
        &NewUpload {
            id,
            original_filename: "stock.csv",
            storage_key: &key,
            content_type: "text/csv",
            size_bytes,
            sha256: "",
            uploaded_by,
            tenant_id,
        },
    )
    .await
    .unwrap()
}

/// The size of a file that is one byte over the threshold of a large load
/// (`DATA-37` decision D1): the threshold itself is not a large load.
fn over_the_threshold() -> i64 {
    LARGE_LOAD_BYTES + 1
}

/// `DATA-37` decisions D2 and D3: two large loads run at once and the third
/// is refused with the large limit's own answer, and the refused load
/// changes nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn a_third_large_load_is_refused_with_the_large_limit_and_changes_nothing(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-large-third").await;
    let limits = LoadLimits {
        per_user: 4,
        total: 16,
        large: 2,
    };
    for id in ["up-big-1", "up-big-2", "up-big-3"] {
        add_sized(&pool, id, tenant_a, "Ada", over_the_threshold()).await;
    }
    for id in ["up-big-1", "up-big-2"] {
        assert!(
            matches!(
                start_limited(&pool, id, limits).await,
                MarkOutcome::Marked(_)
            ),
            "{id}"
        );
    }
    assert_eq!(
        loads_under_limits(&pool, "up-big-3", &[], limits)
            .await
            .unwrap(),
        LimitOutcome::LargeLimitReached
    );
    let third = start_limited(&pool, "up-big-3", limits).await;
    assert!(
        matches!(&third, MarkOutcome::LargeLimitReached),
        "{third:?}"
    );
    assert_eq!(
        get(&pool, "up-big-3").await.unwrap().unwrap().status,
        "uploaded",
        "a refused load changes nothing"
    );
    Ok(())
}

/// `DATA-37` decision D3: a load that is not large never counts against the
/// large limit and is never refused by it, whatever large loads run.
#[sqlx::test(migrations = "../../migrations")]
async fn a_small_load_is_not_refused_while_two_large_loads_run(pool: PgPool) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-large-small").await;
    let limits = LoadLimits {
        per_user: 4,
        total: 16,
        large: 2,
    };
    for id in ["up-big-1", "up-big-2"] {
        add_sized(&pool, id, tenant_a, "Ada", over_the_threshold()).await;
    }
    add_sized(&pool, "up-small", tenant_a, "Ada", 1024).await;
    for id in ["up-big-1", "up-big-2"] {
        assert!(
            matches!(
                start_limited(&pool, id, limits).await,
                MarkOutcome::Marked(_)
            ),
            "{id}"
        );
    }
    assert_eq!(
        loads_under_limits(&pool, "up-small", &[], limits)
            .await
            .unwrap(),
        LimitOutcome::Under
    );
    assert!(matches!(
        start_limited(&pool, "up-small", limits).await,
        MarkOutcome::Marked(_)
    ));
    Ok(())
}

/// `DATA-37` decision D1: the size of a load is the primary's own plus that
/// of the files it carries, so two files under the threshold are a large load
/// together. Each group is one large load, not two.
#[sqlx::test(migrations = "../../migrations")]
async fn a_load_of_several_files_is_large_by_its_total(pool: PgPool) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-large-group").await;
    let limits = LoadLimits {
        per_user: 4,
        total: 16,
        large: 2,
    };
    let half = LARGE_LOAD_BYTES / 2 + 1;
    for id in ["up-1", "up-2", "up-3", "up-4", "up-5", "up-6"] {
        add_sized(&pool, id, tenant_a, "Ada", half).await;
    }
    // Two groups of two files: each is one large load.
    for (primary, other) in [("up-1", "up-2"), ("up-3", "up-4")] {
        assert!(
            matches!(
                start_group_within(&pool, primary, &[other], "large_raw", limits).await,
                MarkOutcome::Marked(_)
            ),
            "{primary}"
        );
    }
    // A single file is not large, so it starts even now.
    assert!(matches!(
        start_limited(&pool, "up-5", limits).await,
        MarkOutcome::Marked(_)
    ));
    // A third group is large by its total and is refused.
    let refused = start_group_within(&pool, "up-6", &["up-1"], "other_raw", limits).await;
    assert!(
        matches!(&refused, MarkOutcome::LargeLimitReached),
        "{refused:?}"
    );
    Ok(())
}

/// `DATA-37`: the large loads are counted in the same window as the other
/// loads, so a load that has been running for more than six hours does not
/// keep a large place taken.
#[sqlx::test(migrations = "../../migrations")]
async fn a_large_load_older_than_the_window_does_not_count(pool: PgPool) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-large-stale").await;
    let limits = LoadLimits {
        per_user: 4,
        total: 16,
        large: 2,
    };
    for id in ["up-big-1", "up-big-2", "up-big-3"] {
        add_sized(&pool, id, tenant_a, "Ada", over_the_threshold()).await;
    }
    for id in ["up-big-1", "up-big-2"] {
        assert!(
            matches!(
                start_limited(&pool, id, limits).await,
                MarkOutcome::Marked(_)
            ),
            "{id}"
        );
    }
    assert!(matches!(
        start_limited(&pool, "up-big-3", limits).await,
        MarkOutcome::LargeLimitReached
    ));

    // `updated_at` has no trigger (0057): a direct UPDATE sticks.
    sqlx::query(
        "UPDATE file_upload SET updated_at = now() - interval '7 hours' WHERE id = 'up-big-1'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        loads_under_limits(&pool, "up-big-3", &[], limits)
            .await
            .unwrap(),
        LimitOutcome::Under
    );
    assert!(matches!(
        start_limited(&pool, "up-big-3", limits).await,
        MarkOutcome::Marked(_)
    ));
    Ok(())
}

/// A drop written as the drop route writes one (`DATA-55`).
fn new_drop<'a>(
    table: &'a str,
    tenant_id: Uuid,
    asset_id: &'a str,
    dropped_by: &'a str,
    row_count: Option<i64>,
) -> NewTableDrop<'a> {
    NewTableDrop {
        bronze_table: table,
        tenant_id,
        asset_id,
        dropped_by,
        row_count,
        kept_seconds: 604_800,
    }
}

/// `DATA-55` D9: a second drop inside the window must not succeed, or it would
/// name a second person on a drop they did not make. One statement is what
/// makes the primary key the arbiter.
#[sqlx::test(migrations = "../../migrations")]
async fn a_drop_is_recorded_once_and_a_second_one_inside_the_window_is_not(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-drop-once").await;
    claim(&pool, tenant_a, "orders", "up-1").await;

    let first = record_table_drop(
        &pool,
        &new_drop("orders", tenant_a, "orders", "Ada Lovelace", Some(12)),
    )
    .await
    .unwrap()
    .expect("the first drop is recorded");
    assert_eq!(first.bronze_table, "orders");
    assert_eq!(first.tenant_id, Some(tenant_a));
    assert_eq!(first.asset_id, "orders");
    assert_eq!(first.dropped_by, "Ada Lovelace");
    assert_eq!(first.row_count, Some(12));
    assert_eq!(
        (first.expires_at - first.dropped_at).whole_seconds(),
        604_800,
        "the window is the catalog's keep, written by the database clock"
    );

    let second = record_table_drop(
        &pool,
        &new_drop("orders", tenant_a, "orders", "Grace Hopper", Some(99)),
    )
    .await
    .unwrap();
    assert!(second.is_none(), "a drop inside its window is refused");

    let still = dropped_table(&pool, "orders").await.unwrap().unwrap();
    assert_eq!(
        still.dropped_by, "Ada Lovelace",
        "the refused drop changed nothing"
    );
    assert_eq!(still.row_count, Some(12));
    Ok(())
}

/// `DATA-55` D10: after the window the name is free again, and the next drop
/// replaces the stale row.
#[sqlx::test(migrations = "../../migrations")]
async fn a_drop_whose_window_has_passed_no_longer_counts_and_the_next_one_replaces_it(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-drop-expired").await;
    claim(&pool, tenant_a, "orders", "up-1").await;
    record_table_drop(
        &pool,
        &new_drop("orders", tenant_a, "orders", "Ada Lovelace", Some(12)),
    )
    .await
    .unwrap()
    .expect("the first drop is recorded");

    sqlx::query(
        "UPDATE upload_table_drop SET expires_at = now() - interval '1 second' \
         WHERE bronze_table = 'orders'",
    )
    .execute(&pool)
    .await
    .unwrap();

    assert!(
        dropped_table(&pool, "orders").await.unwrap().is_none(),
        "a row past its window no longer says the name is dropped"
    );

    let again = record_table_drop(
        &pool,
        &new_drop("orders", tenant_a, "orders", "Grace Hopper", Some(3)),
    )
    .await
    .unwrap()
    .expect("the name is free after the window");
    assert_eq!(again.dropped_by, "Grace Hopper");
    assert_eq!(again.row_count, Some(3));
    Ok(())
}

/// `DATA-55` review U1 (`DATA-55` D8): the removal a restore and a drop's own
/// task use takes the record it read, and only that one. A record written for a
/// different drop of the same name — the second drop's, after the first was past
/// its window — stays: removing it would leave a dropped table with no record,
/// which is the state this feature must never reach.
#[sqlx::test(migrations = "../../migrations")]
async fn forgetting_a_drop_removes_the_record_it_read_and_no_other(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-drop-forget").await;
    claim(&pool, tenant_a, "orders", "up-1").await;
    record_table_drop(
        &pool,
        &new_drop("orders", tenant_a, "orders", "Ada Lovelace", None),
    )
    .await
    .unwrap()
    .expect("the drop is recorded");

    let read = dropped_table(&pool, "orders").await.unwrap().unwrap();
    assert!(
        forget_table_drop_at(&pool, "orders", read.dropped_at)
            .await
            .unwrap(),
        "the record that was read is removed"
    );
    assert!(dropped_table(&pool, "orders").await.unwrap().is_none());
    assert!(
        !forget_table_drop_at(&pool, "orders", read.dropped_at)
            .await
            .unwrap(),
        "there is no record left to remove"
    );

    // A second drop of the same name, written after `read`: only the
    // `dropped_at` guard can keep it, and it must keep it.
    record_table_drop(
        &pool,
        &new_drop("orders", tenant_a, "orders", "Grace Hopper", Some(2)),
    )
    .await
    .unwrap()
    .expect("the name is free again");
    let second = dropped_table(&pool, "orders").await.unwrap().unwrap();
    assert!(
        !forget_table_drop_at(&pool, "orders", read.dropped_at)
            .await
            .unwrap(),
        "a different record of the same name is not removed"
    );
    let left = dropped_table(&pool, "orders").await.unwrap().unwrap();
    assert_eq!(
        left.dropped_at, second.dropped_at,
        "the record that was not read is the one left"
    );
    Ok(())
}

/// `DATA-55` review S1: healing a record is safe only once the drop it records
/// cannot still be in flight, so the removal is guarded twice — by the record's
/// own `dropped_at` and by a grace. A young record stays (its `DELETE` may still
/// be on its way), an old one goes, and a record replaced since the read stays:
/// the row the caller read is not the row it removes.
#[sqlx::test(migrations = "../../migrations")]
async fn healing_a_drop_removes_only_a_record_older_than_the_grace_and_unchanged_since_it_was_read(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-drop-heal").await;
    claim(&pool, tenant_a, "orders", "up-1").await;
    record_table_drop(
        &pool,
        &new_drop("orders", tenant_a, "orders", "Ada Lovelace", Some(1)),
    )
    .await
    .unwrap()
    .expect("the drop is recorded");

    let young = dropped_table(&pool, "orders").await.unwrap().unwrap();
    assert!(
        !heal_table_drop(&pool, "orders", young.dropped_at, 120)
            .await
            .unwrap(),
        "a record younger than the grace is not removed: its drop may be in flight"
    );
    assert!(dropped_table(&pool, "orders").await.unwrap().is_some());

    // Ten minutes is longer than any drop can be in flight (the route's
    // `HEAL_GRACE` is two minutes).
    sqlx::query(
        "UPDATE upload_table_drop SET dropped_at = now() - interval '10 minutes' \
         WHERE bronze_table = 'orders'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let old = dropped_table(&pool, "orders").await.unwrap().unwrap();
    assert!(
        heal_table_drop(&pool, "orders", old.dropped_at, 120)
            .await
            .unwrap(),
        "a record older than the grace is removed"
    );
    assert!(dropped_table(&pool, "orders").await.unwrap().is_none());

    record_table_drop(
        &pool,
        &new_drop("orders", tenant_a, "orders", "Grace Hopper", Some(2)),
    )
    .await
    .unwrap()
    .expect("the name is free again");
    sqlx::query(
        "UPDATE upload_table_drop SET dropped_at = now() - interval '10 minutes' \
         WHERE bronze_table = 'orders'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let read = dropped_table(&pool, "orders").await.unwrap().unwrap();
    // A different record of the same name, written after `read` and backdated
    // past the grace: only the `dropped_at` guard can keep it.
    sqlx::query(
        "UPDATE upload_table_drop SET dropped_at = now() - interval '20 minutes' \
         WHERE bronze_table = 'orders'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        !heal_table_drop(&pool, "orders", read.dropped_at, 120)
            .await
            .unwrap(),
        "a record replaced since the read is not removed"
    );
    assert!(
        dropped_table(&pool, "orders").await.unwrap().is_some(),
        "the record that was not read is the one left"
    );
    Ok(())
}

/// `DATA-55` D13: the list is the given tenants' unexpired drops, newest
/// first, and an empty tenant list is nobody's rather than everyone's.
#[sqlx::test(migrations = "../../migrations")]
async fn the_dropped_list_is_the_given_tenants_unexpired_drops_newest_first(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-drop-list-a").await;
    let tenant_b = tenant(&pool, "uploads-drop-list-b").await;
    claim(&pool, tenant_a, "orders", "up-1").await;
    claim(&pool, tenant_a, "stock", "up-2").await;
    claim(&pool, tenant_b, "other", "up-3").await;

    record_table_drop(
        &pool,
        &new_drop("orders", tenant_a, "orders", "Ada Lovelace", Some(1)),
    )
    .await
    .unwrap()
    .expect("orders is recorded");
    record_table_drop(
        &pool,
        &new_drop("stock", tenant_a, "stock", "Ada Lovelace", None),
    )
    .await
    .unwrap()
    .expect("stock is recorded");
    record_table_drop(
        &pool,
        &new_drop("other", tenant_b, "other", "Grace Hopper", Some(2)),
    )
    .await
    .unwrap()
    .expect("other is recorded");

    // Explicit timestamps, so "newest first" is a fact of the test and not of
    // how fast two statements ran.
    sqlx::query(
        "UPDATE upload_table_drop SET dropped_at = now() - interval '2 hours' \
         WHERE bronze_table = 'orders'",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE upload_table_drop SET dropped_at = now() - interval '1 hour' \
         WHERE bronze_table = 'stock'",
    )
    .execute(&pool)
    .await
    .unwrap();

    let listed = list_dropped_tables(&pool, &[tenant_a, tenant_b], 100)
        .await
        .unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|r| r.bronze_table.as_str())
            .collect::<Vec<_>>(),
        vec!["other", "stock", "orders"],
        "newest first (other was never backdated), and both tenants' rows are listed"
    );

    let only_a = list_dropped_tables(&pool, &[tenant_a], 100).await.unwrap();
    assert_eq!(
        only_a
            .iter()
            .map(|r| r.bronze_table.as_str())
            .collect::<Vec<_>>(),
        vec!["stock", "orders"]
    );

    assert!(
        list_dropped_tables(&pool, &[], 100)
            .await
            .unwrap()
            .is_empty(),
        "an empty tenant list lists nothing, never everything"
    );

    sqlx::query(
        "UPDATE upload_table_drop SET expires_at = now() - interval '1 second' \
         WHERE bronze_table = 'orders'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let unexpired = list_dropped_tables(&pool, &[tenant_a], 100).await.unwrap();
    assert_eq!(
        unexpired
            .iter()
            .map(|r| r.bronze_table.as_str())
            .collect::<Vec<_>>(),
        vec!["stock"],
        "a row past its window is not in the list"
    );

    let limited = list_dropped_tables(&pool, &[tenant_a, tenant_b], 1)
        .await
        .unwrap();
    assert_eq!(limited.len(), 1, "the limit is the list's bound");
    Ok(())
}

/// `DATA-55` D10: the tenant's deletion hides the row from every list and does
/// not free the name — the table stays restorable and no load may take it.
#[sqlx::test(migrations = "../../migrations")]
async fn a_drop_whose_tenant_is_gone_is_listed_for_nobody_and_still_closes_the_name(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-drop-gone").await;
    claim(&pool, tenant_a, "orders", "up-1").await;
    record_table_drop(
        &pool,
        &new_drop("orders", tenant_a, "orders", "Ada Lovelace", Some(4)),
    )
    .await
    .unwrap()
    .expect("the drop is recorded");

    sqlx::query("UPDATE upload_table_drop SET tenant_id = NULL WHERE bronze_table = 'orders'")
        .execute(&pool)
        .await
        .unwrap();

    assert!(
        list_dropped_tables(&pool, &[tenant_a], 100)
            .await
            .unwrap()
            .is_empty(),
        "a row with no tenant shows to nobody"
    );
    let still = dropped_table(&pool, "orders").await.unwrap();
    assert!(
        still.is_some(),
        "the name stays closed: the table can still be restored"
    );
    Ok(())
}

/// `DATA-55` D4 rule 5: a drop is refused while a load is in progress, and
/// only the uploads actually loading into THAT table count.
#[sqlx::test(migrations = "../../migrations")]
async fn loading_into_lists_only_the_uploads_loading_into_that_table(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-drop-loading").await;
    add(&pool, "up-1", tenant_a, &"a".repeat(64)).await;
    add(&pool, "up-2", tenant_a, &"b".repeat(64)).await;
    add(&pool, "up-3", tenant_a, &"c".repeat(64)).await;

    start(&pool, "up-1", "stock_raw", LoadMode::Replace, Some("run-1")).await;
    start(&pool, "up-2", "stock_raw", LoadMode::Replace, Some("run-2")).await;
    mark_finished(&pool, "up-2", Some("run-2"), None, Some(2))
        .await
        .unwrap()
        .expect("the load is settled");
    start(&pool, "up-3", "other_raw", LoadMode::Replace, Some("run-3")).await;

    assert_eq!(
        ids(&loading_into(&pool, "stock_raw").await.unwrap()),
        vec!["up-1"]
    );
    assert_eq!(
        ids(&loading_into(&pool, "other_raw").await.unwrap()),
        vec!["up-3"]
    );
    assert!(
        loading_into(&pool, "nobody_raw").await.unwrap().is_empty(),
        "a table nothing loads into lists nothing"
    );
    Ok(())
}

/// `DATA-69` (`LH-EXTRA-07`): `table_claim_holder` returns the claiming tenant
/// regardless of who asks, and `None` for an unclaimed name or a claim whose
/// tenant was deleted (`tenant_id IS NULL`).
#[sqlx::test(migrations = "../../migrations")]
async fn table_claim_holder_returns_owning_tenant_or_none(pool: PgPool) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-holder-a").await;
    assert_eq!(table_claim_holder(&pool, "unclaimed").await.unwrap(), None);

    claim(&pool, tenant_a, "orders", "up-1").await;
    assert_eq!(
        table_claim_holder(&pool, "orders").await.unwrap(),
        Some(tenant_a)
    );

    sqlx::query("UPDATE upload_table_claim SET tenant_id = NULL WHERE bronze_table = 'orders'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        table_claim_holder(&pool, "orders").await.unwrap(),
        None,
        "a tenantless claim has no holder"
    );
    Ok(())
}

/// `DATA-69` (`LH-EXTRA-07`): `list_all_dropped_tables` lists unexpired drops
/// across every tenant, newest first, bounded by `limit`.
#[sqlx::test(migrations = "../../migrations")]
async fn list_all_dropped_tables_returns_unexpired_drops_across_all_tenants(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = tenant(&pool, "uploads-all-drops-a").await;
    let tenant_b = tenant(&pool, "uploads-all-drops-b").await;
    claim(&pool, tenant_a, "orders_a", "up-1").await;
    claim(&pool, tenant_b, "orders_b", "up-2").await;
    claim(&pool, tenant_b, "expired_b", "up-3").await;

    record_table_drop(
        &pool,
        &new_drop("orders_a", tenant_a, "orders-a", "Admin", Some(1)),
    )
    .await
    .unwrap()
    .expect("orders_a recorded");
    record_table_drop(
        &pool,
        &new_drop("orders_b", tenant_b, "orders-b", "Admin", Some(2)),
    )
    .await
    .unwrap()
    .expect("orders_b recorded");
    record_table_drop(
        &pool,
        &new_drop("expired_b", tenant_b, "expired-b", "Admin", Some(3)),
    )
    .await
    .unwrap()
    .expect("expired_b recorded");

    sqlx::query(
        "UPDATE upload_table_drop SET dropped_at = now() - interval '1 hour' \
         WHERE bronze_table = 'orders_a'",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE upload_table_drop SET expires_at = now() - interval '1 second' \
         WHERE bronze_table = 'expired_b'",
    )
    .execute(&pool)
    .await
    .unwrap();

    let all = list_all_dropped_tables(&pool, 100).await.unwrap();
    assert_eq!(
        all.iter()
            .map(|r| r.bronze_table.as_str())
            .collect::<Vec<_>>(),
        vec!["orders_b", "orders_a"],
        "unexpired rows across both tenants, newest first"
    );

    let limited = list_all_dropped_tables(&pool, 1).await.unwrap();
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].bronze_table, "orders_b");
    Ok(())
}
