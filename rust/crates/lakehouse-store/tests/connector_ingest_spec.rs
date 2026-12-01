//! Integration tests for `0033_connector_ingest_spec.sql` against a real
//! Postgres.
//!
//! # Postgres backing
//!
//! These are `#[sqlx::test(migrations = "../../migrations")]` tests: each
//! one gets a freshly migrated, isolated database. The Postgres *server*
//! itself is started once per test binary by the `lakehouse-test-support`
//! dev-dependency, which spins up a `testcontainers`-managed Postgres and
//! points `DATABASE_URL` at it before any test runs — no manual
//! `docker compose up`, no external database required. Docker must be
//! reachable from the environment running `cargo test`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

// Force-links `lakehouse-test-support` so its `#[ctor]` Postgres
// testcontainer bootstrap actually runs for this test binary (an
// unreferenced dev-dependency's rlib member can otherwise be dropped
// by the linker before its ctor section is ever considered).
use lakehouse_test_support as _;

use lakehouse_store::StoreError;
use lakehouse_store::connectors::{
    CreateConnectorInput, CredentialKind, CredentialSource, CredentialSpec, IngestSpecInput,
    SecretRefSwap, SecretSlot, create_connector, get_ingest_spec, repoint_ingest_spec,
    set_ingest_spec,
};
use sqlx::PgPool;

/// `0033_connector_ingest_spec.sql` grants `ingest:read` to the seeded Data
/// Engineer role so `GET /api/connectors/{id}/ingest-spec` can be gated on
/// a narrow, real permission (WS3 plan review X7) instead of reusing
/// `connector:manage`.
#[sqlx::test(migrations = "../../migrations")]
async fn data_engineer_role_gains_ingest_read(pool: PgPool) -> sqlx::Result<()> {
    let (perms,): (String,) =
        sqlx::query_as("SELECT permissions FROM role WHERE name = 'Data Engineer'")
            .fetch_one(&pool)
            .await?;
    assert!(
        perms.contains("ingest:read"),
        "expected Data Engineer's permissions to contain ingest:read, got: {perms}"
    );
    Ok(())
}

/// `0033`'s `UPDATE` is keyed on `ingest:read`'s absence (following
/// `0020_extend_role_grants.sql`'s guard shape), not an exact-value match
/// on the whole permission string, so it never double-appends the token
/// even though the migration chain applies once per fresh test database.
/// This pins down the observable effect of that guard: exactly one
/// `ingest:read` token in the final string.
#[sqlx::test(migrations = "../../migrations")]
async fn ingest_read_is_granted_exactly_once(pool: PgPool) -> sqlx::Result<()> {
    let (perms,): (String,) =
        sqlx::query_as("SELECT permissions FROM role WHERE name = 'Data Engineer'")
            .fetch_one(&pool)
            .await?;
    let occurrences = perms.matches("ingest:read").count();
    assert_eq!(
        occurrences, 1,
        "expected ingest:read exactly once in Data Engineer's permissions, got: {perms}"
    );
    Ok(())
}

/// The five additive columns from `0033` exist with the documented
/// defaults, so a connector row that has never had an ingest spec set
/// keeps parsing with `adapter = NULL` ("not ingestible yet") rather than
/// failing to migrate.
///
/// This test previously queried `WHERE id NOT IN ('conn-pg-lakehouse',
/// 'conn-s3-warehouse')` over the seeded rows and looped over the result.
/// After the migration chain that query returns zero rows:
/// `0014_seed_connectors.sql` inserts 28 connector rows and
/// `0022_prune_connector_seed.sql` deletes exactly those 28 and
/// re-inserts only `conn-pg-lakehouse`/`conn-s3-warehouse` — the two IDs
/// the `NOT IN` excludes. So the loop body never ran and the test asserted
/// nothing (WS3 item 10). There is no third seeded row left to observe the
/// defaults on, so this test now creates its own connector row (which
/// `0034_seed_connector_ingest_spec.sql` never touches, since it only
/// updates the two dialable rows by id) and reads the defaults off that
/// via `get_ingest_spec`, the same store function
/// `tests/connectors.rs`'s ingest-spec tests use.
#[sqlx::test(migrations = "../../migrations")]
async fn a_freshly_created_connector_has_null_adapter_and_empty_dial(
    pool: PgPool,
) -> sqlx::Result<()> {
    let (created, _credential_names) = create_connector(
        &pool,
        &CreateConnectorInput {
            name: "ingest spec column defaults".to_owned(),
            kind: "REST API".to_owned(),
            direction: "source".to_owned(),
            host: "api.example.internal".to_owned(),
            credential: CredentialSpec {
                source: CredentialSource::Env,
                primary: CredentialKind::Token,
                secondary: None,
            },
            environment: "staging".to_owned(),
            tenant: "Meridian Group".to_owned(),
            residency: "in-region".to_owned(),
            capabilities: vec![],
            owner: None,
        },
    )
    .await
    .unwrap();

    let spec = get_ingest_spec(&pool, &created.id).await.unwrap().unwrap();
    assert_eq!(spec.adapter, None);
    assert_eq!(spec.ingest_mode, None);
    assert_eq!(spec.dial, serde_json::json!({}));
    assert_eq!(spec.source_objects, serde_json::json!([]));
    assert_eq!(spec.schedule_cron, None);
    Ok(())
}

/// `0034_seed_connector_ingest_spec.sql` fills in `adapter`/`dial`/
/// `source_objects` on the two connectors this compose stack can actually
/// dial (`conn-pg-lakehouse`, `conn-s3-warehouse`); this pins that BOTH
/// rows moved off the column defaults, complementing
/// `tests/connector_ingest_spec_seed.rs`'s per-field assertions on each
/// row.
#[sqlx::test(migrations = "../../migrations")]
async fn seeded_connectors_no_longer_have_null_adapter(pool: PgPool) -> sqlx::Result<()> {
    let rows: Vec<(Option<String>,)> = sqlx::query_as(
        "SELECT adapter FROM connector WHERE id IN ('conn-pg-lakehouse', 'conn-s3-warehouse') \
         ORDER BY id",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(rows.len(), 2, "expected both seeded connectors to exist");
    for (adapter,) in rows {
        assert!(adapter.is_some(), "expected 0034 to have set adapter");
    }
    Ok(())
}

/// `connector_adapter_check` rejects any value outside the five documented
/// adapters.
#[sqlx::test(migrations = "../../migrations")]
async fn adapter_check_constraint_rejects_an_unknown_adapter(pool: PgPool) -> sqlx::Result<()> {
    let result = sqlx::query(
        "UPDATE connector SET adapter = 'ftp' WHERE id = \
         (SELECT id FROM connector LIMIT 1)",
    )
    .execute(&pool)
    .await;
    assert!(
        result.is_err(),
        "expected the CHECK constraint to reject 'ftp'"
    );
    Ok(())
}

/// `connector_ingest_mode_check` rejects any value outside `batch`/`cdc`.
#[sqlx::test(migrations = "../../migrations")]
async fn ingest_mode_check_constraint_rejects_an_unknown_mode(pool: PgPool) -> sqlx::Result<()> {
    let result = sqlx::query(
        "UPDATE connector SET ingest_mode = 'streaming' WHERE id = \
         (SELECT id FROM connector LIMIT 1)",
    )
    .execute(&pool)
    .await;
    assert!(
        result.is_err(),
        "expected the CHECK constraint to reject 'streaming'"
    );
    Ok(())
}

/// `0043` widens `connector_adapter_check` to admit `mongodb`/`kafka`/
/// `sftp` and `connector_ingest_mode_check` to admit `stream`. A row
/// inserted with one of the three new `adapter` values, and an `UPDATE`
/// stamping `ingest_mode = 'stream'` on the Kafka row, both succeed
/// against the migrated constraint set. Insert + update use the same
/// column shapes the route's own `set_ingest_spec` would write
/// (`ingest_spec.rs`'s `Dial::parse` checks the JSON shape separately;
/// this migration-level test only proves the database-side allowlist
/// was widened correctly).
#[sqlx::test(migrations = "../../migrations")]
async fn connector_accepts_the_three_new_adapter_values_and_stream_mode(
    pool: PgPool,
) -> sqlx::Result<()> {
    for (id, type_, adapter) in [
        ("ws9-tier2-mongo", "MongoDB", "mongodb"),
        ("ws9-tier2-kafka", "Kafka", "kafka"),
        ("ws9-tier2-sftp", "SFTP", "sftp"),
    ] {
        sqlx::query(
            "INSERT INTO connector (id, name, type, direction, health, environment, tenant, \
             host, secret_ref, adapter) VALUES ($1, $2, $3, 'source', 'unknown', 'staging', \
             'Meridian Group', 'h', 'env:X', $4)",
        )
        .bind(id)
        .bind(format!("{type_} tier-2 connector"))
        .bind(type_)
        .bind(adapter)
        .execute(&pool)
        .await
        .unwrap_or_else(|err| panic!("expected adapter={adapter} to be accepted, got {err}"));
    }

    sqlx::query("UPDATE connector SET ingest_mode = 'stream' WHERE id = 'ws9-tier2-kafka'")
        .execute(&pool)
        .await
        .expect("expected ingest_mode = 'stream' to be accepted");

    Ok(())
}

/// `0043` flips the four Tier 2 `connector_type` rows
/// (`Kafka`/`MongoDB`/`SFTP`/`Oracle`) from `supported = false` to
/// `supported = true` with their now-real `adapter` value. Oracle
/// reuses the existing `sql` adapter (`SqlDriver::Oracle` dispatches
/// into the same `sql` `dial`/`Dial::parse` shape as the other SQL
/// drivers — see `ingest_spec.rs`); Kafka/MongoDB/SFTP each get their
/// own named adapter value. The UPDATE is guarded by
/// `adapter IS NULL AND supported = false`, mirroring
/// `0020_extend_role_grants.sql`'s idempotence shape, so a deployment
/// that has since hand-edited a row keeps its edit.
#[sqlx::test(migrations = "../../migrations")]
async fn connector_type_kafka_mongodb_sftp_oracle_are_flipped_supported(
    pool: PgPool,
) -> sqlx::Result<()> {
    let rows: Vec<(String, Option<String>, bool)> = sqlx::query_as(
        "SELECT name, adapter, supported FROM connector_type \
         WHERE name IN ('Kafka','MongoDB','SFTP','Oracle') ORDER BY name",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        rows,
        vec![
            ("Kafka".to_owned(), Some("kafka".to_owned()), true),
            ("MongoDB".to_owned(), Some("mongodb".to_owned()), true),
            ("Oracle".to_owned(), Some("sql".to_owned()), true),
            ("SFTP".to_owned(), Some("sftp".to_owned()), true),
        ]
    );
    Ok(())
}

/// `0043` creates `bronze_meta.ingest_offset` keyed on
/// `(connector_id, topic, partition_id)` with the documented column
/// set, and the constraints named in the migration (positive
/// `partition_id` and `committed_offset`, alphanumeric
/// `connector_id`/`topic`). The same primary key an upsert would
/// produce in `ClickHouse`'s `ReplacingMergeTree ORDER BY (...)` (see
/// `bronze_catalog.py::_INGEST_OFFSET_SCHEMA`).
#[sqlx::test(migrations = "../../migrations")]
async fn bronze_meta_ingest_offset_exists_with_the_documented_shape(
    pool: PgPool,
) -> sqlx::Result<()> {
    let columns: Vec<(String, String)> = sqlx::query_as(
        "SELECT column_name, data_type FROM information_schema.columns \
         WHERE table_schema = 'bronze_meta' AND table_name = 'ingest_offset' \
         ORDER BY ordinal_position",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        columns,
        vec![
            ("connector_id".to_owned(), "text".to_owned()),
            ("topic".to_owned(), "text".to_owned()),
            ("partition_id".to_owned(), "integer".to_owned()),
            ("committed_offset".to_owned(), "bigint".to_owned()),
            (
                "committed_at".to_owned(),
                "timestamp with time zone".to_owned()
            ),
        ]
    );

    // Upsert shape: a second INSERT for the same primary key must fail,
    // exactly like a `ReplacingMergeTree` upsert leaves one row, never
    // two. The route does not enforce this — `partition_id` is positive
    // and the PRIMARY KEY is the table's only correctness invariant —
    // but the test pins the shape.
    sqlx::query(
        "INSERT INTO bronze_meta.ingest_offset (connector_id, topic, partition_id, committed_offset) \
         VALUES ('c', 't', 0, 100)",
    )
    .execute(&pool)
    .await?;
    let duplicate = sqlx::query(
        "INSERT INTO bronze_meta.ingest_offset (connector_id, topic, partition_id, committed_offset) \
         VALUES ('c', 't', 0, 200)",
    )
    .execute(&pool)
    .await;
    assert!(
        duplicate.is_err(),
        "PRIMARY KEY (connector_id, topic, partition_id) must reject a duplicate row"
    );
    Ok(())
}

// ── SEC-14: a change of target needs the credentials in the same write ───

/// The seeded `conn-pg-lakehouse` row, as `0034` left it: `sql`/`postgres`,
/// host `postgres`, port 5432, database `lakehouse`.
fn seeded_pg_spec(host: &str, user: &str) -> IngestSpecInput {
    IngestSpecInput {
        adapter: "sql".to_owned(),
        ingest_mode: "batch".to_owned(),
        dial: serde_json::json!({
            "driver": "postgres", "host": host, "port": 5432,
            "database": "lakehouse", "user": user,
        }),
        source_objects: serde_json::json!([]),
        schedule_cron: None,
    }
}

async fn refs_of(pool: &PgPool, id: &str) -> (String, Option<String>) {
    sqlx::query_as("SELECT secret_ref, secret_ref_secondary FROM connector WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// SEC-14: the guard in `set_ingest_spec` is what stops every other caller
/// (the assistant's tool, a future route) from re-pointing a connector that
/// keeps its stored credential. Nothing is written when it refuses.
#[sqlx::test(migrations = "../../migrations")]
async fn set_ingest_spec_refuses_a_change_of_host_and_writes_nothing(
    pool: PgPool,
) -> sqlx::Result<()> {
    let before = get_ingest_spec(&pool, "conn-pg-lakehouse")
        .await
        .unwrap()
        .unwrap();

    let err = set_ingest_spec(
        &pool,
        "conn-pg-lakehouse",
        &seeded_pg_spec("elsewhere.example.internal", "lakehouse"),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, StoreError::Conflict), "got {err:?}");

    let after = get_ingest_spec(&pool, "conn-pg-lakehouse")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after, before, "a refused re-point must leave the row alone");
    Ok(())
}

/// A change that is not a change of target (user, objects, schedule, a host
/// written in another case) still goes through `set_ingest_spec`.
#[sqlx::test(migrations = "../../migrations")]
async fn set_ingest_spec_accepts_a_save_that_keeps_the_target(pool: PgPool) -> sqlx::Result<()> {
    let mut spec = seeded_pg_spec("POSTGRES", "someone_else");
    spec.source_objects = serde_json::json!([{"name": "public.orders", "target": "orders"}]);
    spec.schedule_cron = Some("0 * * * *".to_owned());
    set_ingest_spec(&pool, "conn-pg-lakehouse", &spec)
        .await
        .unwrap();

    let read = get_ingest_spec(&pool, "conn-pg-lakehouse")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.dial, spec.dial);
    assert_eq!(read.schedule_cron.as_deref(), Some("0 * * * *"));
    Ok(())
}

/// A connector as the console's create leaves it: credentialed, with `host`
/// as given, no adapter and an empty dial.
async fn create_unconfigured(pool: &PgPool, name: &str, host: &str) -> String {
    let (created, _names) = create_connector(
        pool,
        &CreateConnectorInput {
            name: name.to_owned(),
            kind: "PostgreSQL".to_owned(),
            direction: "source".to_owned(),
            host: host.to_owned(),
            credential: CredentialSpec {
                source: CredentialSource::Env,
                primary: CredentialKind::Password,
                secondary: None,
            },
            environment: "staging".to_owned(),
            tenant: "Meridian Group".to_owned(),
            residency: "in-region".to_owned(),
            capabilities: vec![],
            owner: None,
        },
    )
    .await
    .unwrap();
    created.id
}

/// The first-configuration boundary: a connector that has never had an
/// ingest spec (`adapter` NULL, `dial` `{}`) takes its first dial through
/// `set_ingest_spec` when that dial names the host the connector was created
/// for (`SEC-86`). A second save to a different host is then a re-point and
/// is refused.
#[sqlx::test(migrations = "../../migrations")]
async fn the_first_dial_of_a_new_connector_is_not_a_re_point(pool: PgPool) -> sqlx::Result<()> {
    let id =
        create_unconfigured(&pool, "sec14 first configuration", "first.example.internal").await;
    let created = get_ingest_spec(&pool, &id).await.unwrap().unwrap();
    assert!(created.adapter.is_none(), "a created connector has no spec");

    set_ingest_spec(&pool, &id, &seeded_pg_spec("first.example.internal", "u"))
        .await
        .expect("the first dial is saved without credentials");

    let err = set_ingest_spec(&pool, &id, &seeded_pg_spec("second.example.internal", "u"))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::Conflict), "got {err:?}");
    Ok(())
}

/// `SEC-86`, the locked re-check: the first dial of a credentialed connector
/// that names another host than the connector's own is a re-point, so
/// `set_ingest_spec` (no credentials to offer) refuses it and writes nothing.
/// Callers that skip the route's own check, such as the assistant's tool,
/// reach exactly this.
#[sqlx::test(migrations = "../../migrations")]
async fn a_first_dial_to_another_host_than_the_connectors_is_a_conflict(
    pool: PgPool,
) -> sqlx::Result<()> {
    let id = create_unconfigured(&pool, "sec86 first elsewhere", "own.example.internal").await;

    let err = set_ingest_spec(
        &pool,
        &id,
        &seeded_pg_spec("elsewhere.example.internal", "u"),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, StoreError::Conflict), "got {err:?}");
    let after = get_ingest_spec(&pool, &id).await.unwrap().unwrap();
    assert!(
        after.adapter.is_none(),
        "a refused first save writes nothing"
    );

    // With the credential slot the new dial reads, the same first save is the
    // SEC-14 re-point and goes through.
    let (primary, _) = refs_of(&pool, &id).await;
    let written = repoint_ingest_spec(
        &pool,
        &id,
        &seeded_pg_spec("elsewhere.example.internal", "u"),
        &[SecretRefSwap {
            slot: SecretSlot::Primary,
            expected_old: Some(primary.as_str()),
            new_ref: "file:/run/secrets/connector_managed_sec86_first_elsewhere_password",
        }],
    )
    .await
    .expect("a first save to another host with its credentials is a re-point");
    assert_eq!(written.dial["host"], "elsewhere.example.internal");
    Ok(())
}

/// A connector that holds no credential has none to send, so its first dial
/// is free whatever the host.
#[sqlx::test(migrations = "../../migrations")]
async fn a_first_dial_of_a_connector_with_no_credential_is_free(pool: PgPool) -> sqlx::Result<()> {
    let id = create_unconfigured(&pool, "sec86 first no credential", "own.example.internal").await;
    sqlx::query("UPDATE connector SET secret_ref = '' WHERE id = $1")
        .bind(&id)
        .execute(&pool)
        .await?;

    set_ingest_spec(
        &pool,
        &id,
        &seeded_pg_spec("elsewhere.example.internal", "u"),
    )
    .await
    .expect("no credential, nothing to send elsewhere");
    Ok(())
}

/// `repoint_ingest_spec` writes the spec and the new ref together.
#[sqlx::test(migrations = "../../migrations")]
async fn repoint_ingest_spec_writes_the_spec_and_the_ref_together(
    pool: PgPool,
) -> sqlx::Result<()> {
    let (old_primary, _) = refs_of(&pool, "conn-pg-lakehouse").await;
    let new_ref = "file:/run/secrets/connector_managed_conn_pg_lakehouse_password";

    let spec = seeded_pg_spec("elsewhere.example.internal", "lakehouse");
    let written = repoint_ingest_spec(
        &pool,
        "conn-pg-lakehouse",
        &spec,
        &[SecretRefSwap {
            slot: SecretSlot::Primary,
            expected_old: Some(old_primary.as_str()),
            new_ref,
        }],
    )
    .await
    .unwrap();

    assert_eq!(written.dial, spec.dial);
    assert_eq!(written.secret_refs.primary, new_ref);
    let (stored_primary, _) = refs_of(&pool, "conn-pg-lakehouse").await;
    assert_eq!(stored_primary, new_ref);
    Ok(())
}

/// A caller that skips the route-level check and passes no swaps still
/// cannot re-point: the store refuses and leaves the row as it was.
#[sqlx::test(migrations = "../../migrations")]
async fn repoint_ingest_spec_without_the_credential_slot_is_a_conflict(
    pool: PgPool,
) -> sqlx::Result<()> {
    let before = get_ingest_spec(&pool, "conn-pg-lakehouse")
        .await
        .unwrap()
        .unwrap();

    let err = repoint_ingest_spec(
        &pool,
        "conn-pg-lakehouse",
        &seeded_pg_spec("elsewhere.example.internal", "lakehouse"),
        &[],
    )
    .await
    .unwrap_err();
    assert!(matches!(err, StoreError::Conflict), "got {err:?}");

    let after = get_ingest_spec(&pool, "conn-pg-lakehouse")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after, before);
    Ok(())
}

/// A swap whose `expected_old` is stale fails the whole write: the spec is
/// not written either.
#[sqlx::test(migrations = "../../migrations")]
async fn repoint_ingest_spec_with_a_stale_ref_rolls_everything_back(
    pool: PgPool,
) -> sqlx::Result<()> {
    let before = get_ingest_spec(&pool, "conn-pg-lakehouse")
        .await
        .unwrap()
        .unwrap();

    let err = repoint_ingest_spec(
        &pool,
        "conn-pg-lakehouse",
        &seeded_pg_spec("elsewhere.example.internal", "lakehouse"),
        &[SecretRefSwap {
            slot: SecretSlot::Primary,
            expected_old: Some("env:SOMEONE_ELSE_CHANGED_THIS"),
            new_ref: "file:/run/secrets/connector_managed_conn_pg_lakehouse_password",
        }],
    )
    .await
    .unwrap_err();
    assert!(matches!(err, StoreError::Conflict), "got {err:?}");

    let after = get_ingest_spec(&pool, "conn-pg-lakehouse")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after, before);
    Ok(())
}

/// A connector that reads two credentials (the seeded S3 one: access key and
/// secret key) needs both in a re-point: one of two is a conflict, and the
/// first swap does not stay behind.
#[sqlx::test(migrations = "../../migrations")]
async fn repoint_ingest_spec_needs_every_slot_the_new_dial_reads(pool: PgPool) -> sqlx::Result<()> {
    let (primary, secondary) = refs_of(&pool, "conn-s3-warehouse").await;
    let secondary = secondary.expect("the seeded S3 connector has two refs");
    let before = get_ingest_spec(&pool, "conn-s3-warehouse")
        .await
        .unwrap()
        .unwrap();
    let spec = IngestSpecInput {
        adapter: "files".to_owned(),
        ingest_mode: "batch".to_owned(),
        dial: serde_json::json!({
            "protocol": "s3", "endpoint": "http://elsewhere.example.internal:9000",
            "bucket": "lakehouse-warehouse", "format": "csv",
        }),
        source_objects: serde_json::json!([]),
        schedule_cron: None,
    };
    let new_primary = "file:/run/secrets/connector_managed_conn_s3_warehouse_access_key";
    let new_secondary = "file:/run/secrets/connector_managed_conn_s3_warehouse_secret_key";

    let err = repoint_ingest_spec(
        &pool,
        "conn-s3-warehouse",
        &spec,
        &[SecretRefSwap {
            slot: SecretSlot::Primary,
            expected_old: Some(primary.as_str()),
            new_ref: new_primary,
        }],
    )
    .await
    .unwrap_err();
    assert!(matches!(err, StoreError::Conflict), "got {err:?}");
    assert_eq!(
        get_ingest_spec(&pool, "conn-s3-warehouse")
            .await
            .unwrap()
            .unwrap(),
        before,
        "one slot of two must change nothing"
    );

    repoint_ingest_spec(
        &pool,
        "conn-s3-warehouse",
        &spec,
        &[
            SecretRefSwap {
                slot: SecretSlot::Primary,
                expected_old: Some(primary.as_str()),
                new_ref: new_primary,
            },
            SecretRefSwap {
                slot: SecretSlot::Secondary,
                expected_old: Some(secondary.as_str()),
                new_ref: new_secondary,
            },
        ],
    )
    .await
    .unwrap();
    let (stored_primary, stored_secondary) = refs_of(&pool, "conn-s3-warehouse").await;
    assert_eq!(stored_primary, new_primary);
    assert_eq!(stored_secondary.as_deref(), Some(new_secondary));
    Ok(())
}

/// `0151` (`SRC-44`, QA `LH-SRC-6-41`; renumbered from `0149`, `PR #593 review 2
/// BLOCKER 1`, because main took `0149`) moves a Kafka connector the console saved
/// as a batch to `stream`, and touches nothing else. The migration already ran
/// on the empty test database, so its statement is run again over seeded rows,
/// which also shows it is safe to repeat.
#[sqlx::test(migrations = "../../migrations")]
async fn migration_0151_moves_only_kafka_connectors_saved_as_a_batch_to_stream(
    pool: PgPool,
) -> sqlx::Result<()> {
    for (id, adapter, mode) in [
        ("src44-kafka-batch", "kafka", "batch"),
        ("src44-kafka-stream", "kafka", "stream"),
        ("src44-sql-batch", "sql", "batch"),
    ] {
        sqlx::query(
            "INSERT INTO connector (id, name, type, direction, health, environment, tenant, \
             host, secret_ref, adapter, ingest_mode) VALUES ($1, $1, 'x', 'source', 'unknown', \
             'staging', 'Meridian Group', 'h', 'env:X', $2, $3)",
        )
        .bind(id)
        .bind(adapter)
        .bind(mode)
        .execute(&pool)
        .await?;
    }

    for _ in 0..2 {
        sqlx::raw_sql(include_str!(
            "../../../migrations/0151_kafka_connectors_stream.sql"
        ))
        .execute(&pool)
        .await?;
    }

    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT id, ingest_mode FROM connector WHERE id LIKE 'src44-%' ORDER BY id")
            .fetch_all(&pool)
            .await?;
    assert_eq!(
        rows,
        vec![
            ("src44-kafka-batch".to_owned(), "stream".to_owned()),
            ("src44-kafka-stream".to_owned(), "stream".to_owned()),
            ("src44-sql-batch".to_owned(), "batch".to_owned()),
        ]
    );
    Ok(())
}
