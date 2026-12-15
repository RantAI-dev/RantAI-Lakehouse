//! Integration tests for `lakehouse_store::schema_change` against a real
//! Postgres (`SRC-8` task 3): the baseline, the identity of a pending
//! change, approval, the connector pause and the cascade.
//!
//! Same `#[sqlx::test(migrations = "../../migrations")]` setup as
//! `tests/connectors.rs`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use lakehouse_test_support as _;

use lakehouse_store::StoreError;
use lakehouse_store::connectors::{
    CreateConnectorInput, CredentialKind, CredentialSource, CredentialSpec, IngestSpecInput,
    UpdateConnectorInput, create_connector, delete_connector, get_connector, get_ingest_spec,
    list_ingestible_connectors, set_ingest_spec, update_connector,
};
use lakehouse_store::schema_change::{
    ApproveOutcome, ChangeKind, ChangeStatus, NewChange, ObservationTx, ObservationWrite,
    ObservedColumn, SCHEMA_CHANGE_PAUSE_REASON, TableCandidate, TableRefusal, approve_object,
    list_inactive_columns, list_pending, list_recent, record_table_additions,
};
use sqlx::PgPool;
use time::OffsetDateTime;

async fn connector(pool: &PgPool) -> String {
    connector_named(pool, "schema change test").await
}

/// Connector names are unique, so a test that needs several names them.
async fn connector_named(pool: &PgPool, name: &str) -> String {
    let input = CreateConnectorInput {
        name: name.to_owned(),
        kind: "PostgreSQL".to_owned(),
        direction: "source".to_owned(),
        // The host the dials below name: a credentialed connector's first
        // ingest spec must (SEC-86).
        host: "db.internal".to_owned(),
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
    };
    create_connector(pool, &input).await.unwrap().0.id
}

fn col(name: &str, type_name: &str) -> ObservedColumn {
    ObservedColumn {
        name: name.to_owned(),
        type_name: type_name.to_owned(),
        nullable: true,
        loaded_name: None,
    }
}

fn removed(column: &str, status: ChangeStatus) -> NewChange {
    NewChange {
        kind: ChangeKind::ColumnRemoved,
        column_name: column.to_owned(),
        before_value: Some("text".to_owned()),
        after_value: None,
        breaking: true,
        status,
    }
}

/// Write the first observation of `orders` as the baseline. Valid once per
/// connector: it asserts no accepted shape exists yet (`PR #101 CI run 3`);
/// a repeated observation goes through [`observe_again`].
async fn baseline(pool: &PgPool, id: &str, columns: &[ObservedColumn]) {
    let mut tx = ObservationTx::begin(pool, id, "orders").await.unwrap();
    assert!(tx.accepted().await.unwrap().is_none());
    tx.record(&ObservationWrite {
        observed_columns: columns,
        observed_primary_key: &["id".to_owned()],
        changes: &[],
        accept_observed: true,
        pause_connector: false,
        run_id: None,
        now: OffsetDateTime::now_utc(),
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// Observe `orders` again through the product path (`ObservationTx` and a
/// write with no changes), after a baseline exists: the accepted shape is
/// read first, as the ingest does before it diffs. `PR #101 CI run 3`.
async fn observe_again(pool: &PgPool, id: &str, columns: &[ObservedColumn]) {
    let mut tx = ObservationTx::begin(pool, id, "orders").await.unwrap();
    let accepted = tx.accepted().await.unwrap().expect("a baseline exists");
    assert_eq!(accepted.columns, columns);
    tx.record(&ObservationWrite {
        observed_columns: columns,
        observed_primary_key: &["id".to_owned()],
        changes: &[],
        accept_observed: true,
        pause_connector: false,
        run_id: None,
        now: OffsetDateTime::now_utc(),
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn wait_for_removal(pool: &PgPool, id: &str, observed: &[ObservedColumn], pause: bool) {
    let mut tx = ObservationTx::begin(pool, id, "orders").await.unwrap();
    tx.record(&ObservationWrite {
        observed_columns: observed,
        observed_primary_key: &["id".to_owned()],
        changes: &[removed("note", ChangeStatus::Pending)],
        accept_observed: false,
        pause_connector: pause,
        run_id: Some("run-1"),
        now: OffsetDateTime::now_utc(),
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// A new connector starts on the default policy and is not paused.
#[sqlx::test(migrations = "../../migrations")]
async fn a_new_connector_has_the_default_policy_and_no_pause(pool: PgPool) -> sqlx::Result<()> {
    let id = connector(&pool).await;
    let detail = get_connector(&pool, &id).await.unwrap().unwrap();
    assert_eq!(detail.connector.schema_change_policy, "apply_non_breaking");
    assert_eq!(detail.connector.paused_reason, None);
    assert_eq!(detail.connector.paused_at, None);
    Ok(())
}

/// The policy is patchable, and the column refuses a fifth value.
#[sqlx::test(migrations = "../../migrations")]
async fn the_policy_can_be_set_and_an_unknown_one_is_refused(pool: PgPool) -> sqlx::Result<()> {
    let id = connector(&pool).await;
    let updated = update_connector(
        &pool,
        &id,
        &UpdateConnectorInput {
            schema_change_policy: Some("ask_first".to_owned()),
            ..UpdateConnectorInput::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(updated.schema_change_policy, "ask_first");
    let refused = update_connector(
        &pool,
        &id,
        &UpdateConnectorInput {
            schema_change_policy: Some("whatever".to_owned()),
            ..UpdateConnectorInput::default()
        },
    )
    .await;
    assert!(refused.is_err());
    Ok(())
}

/// `SRC-16` F3: moving the policy from `pause` to another lifts the
/// schema-change pause in the same write, leaves the waiting change, and
/// leaves a pause with another reason; a write that keeps `pause` lifts
/// nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn leaving_the_pause_policy_lifts_the_schema_change_pause_only(pool: PgPool) {
    let id = connector(&pool).await;
    let set = |policy: &str| {
        let (pool, id, policy) = (pool.clone(), id.clone(), policy.to_owned());
        async move {
            update_connector(
                &pool,
                &id,
                &UpdateConnectorInput {
                    schema_change_policy: Some(policy),
                    ..UpdateConnectorInput::default()
                },
            )
            .await
            .unwrap()
        }
    };
    set("pause").await;
    baseline(&pool, &id, &[col("id", "integer"), col("note", "text")]).await;
    wait_for_removal(&pool, &id, &[col("id", "integer")], true).await;

    let kept = set("pause").await;
    assert_eq!(
        kept.paused_reason.as_deref(),
        Some(SCHEMA_CHANGE_PAUSE_REASON)
    );

    let moved = set("ask_first").await;
    assert_eq!(moved.paused_reason, None);
    assert_eq!(moved.paused_at, None);
    assert_eq!(list_pending(&pool, &id).await.unwrap().len(), 1);

    set("pause").await;
    sqlx::query("UPDATE connector SET paused_reason = 'other', paused_at = now() WHERE id = $1")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    let other = set("apply_all").await;
    assert_eq!(other.paused_reason.as_deref(), Some("other"));
    assert!(other.paused_at.is_some());
}

/// `SRC-16` D-d: migration `0067` releases a schema-change pause that has no
/// pending change (what the after-load `pause` of `SRC-8` left behind) and
/// nothing else: not a pause that still has something to approve, not a
/// pause with another reason. The migration already ran on the empty
/// database `sqlx::test` made, so its statement is run again on seeded rows.
#[sqlx::test(migrations = "../../migrations")]
async fn the_release_migration_lifts_only_a_schema_change_pause_with_nothing_pending(pool: PgPool) {
    const MIGRATION: &str = include_str!(
        "../../../migrations/0067_release_schema_change_pause_with_nothing_to_approve.sql"
    );
    assert!(
        MIGRATION.contains(SCHEMA_CHANGE_PAUSE_REASON),
        "the migration's literal must be the constant's text"
    );
    let stuck = connector_named(&pool, "stuck").await;
    let waiting = connector_named(&pool, "waiting").await;
    let other = connector_named(&pool, "other").await;
    for id in [&stuck, &waiting] {
        sqlx::query("UPDATE connector SET paused_reason = $2, paused_at = now() WHERE id = $1")
            .bind(id)
            .bind(SCHEMA_CHANGE_PAUSE_REASON)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE connector SET paused_reason = 'other', paused_at = now() WHERE id = $1")
        .bind(&other)
        .execute(&pool)
        .await
        .unwrap();
    baseline(
        &pool,
        &waiting,
        &[col("id", "integer"), col("note", "text")],
    )
    .await;
    wait_for_removal(&pool, &waiting, &[col("id", "integer")], true).await;

    sqlx::query(MIGRATION).execute(&pool).await.unwrap();

    let reason = |id: String| {
        let pool = pool.clone();
        async move {
            get_connector(&pool, &id)
                .await
                .unwrap()
                .unwrap()
                .connector
                .paused_reason
        }
    };
    assert_eq!(reason(stuck.clone()).await, None);
    assert_eq!(
        get_connector(&pool, &stuck)
            .await
            .unwrap()
            .unwrap()
            .connector
            .paused_at,
        None
    );
    assert_eq!(
        reason(waiting).await.as_deref(),
        Some(SCHEMA_CHANGE_PAUSE_REASON)
    );
    assert_eq!(reason(other).await.as_deref(), Some("other"));
}

/// A first observation is stored as the baseline and reads back.
#[sqlx::test(migrations = "../../migrations")]
async fn the_first_observation_becomes_the_baseline(pool: PgPool) -> sqlx::Result<()> {
    let id = connector(&pool).await;
    baseline(&pool, &id, &[col("id", "integer"), col("note", "text")]).await;
    let mut tx = ObservationTx::begin(&pool, &id, "orders").await.unwrap();
    let accepted = tx.accepted().await.unwrap().unwrap();
    assert_eq!(accepted.columns.len(), 2);
    assert_eq!(accepted.primary_key, vec!["id".to_owned()]);
    assert!(accepted.waiting_columns.is_none());
    Ok(())
}

/// A second identical baseline observation changes no row: the observation
/// time stays, and no change row exists.
#[sqlx::test(migrations = "../../migrations")]
async fn a_second_identical_observation_writes_nothing(pool: PgPool) -> sqlx::Result<()> {
    let id = connector(&pool).await;
    let columns = [col("id", "integer")];
    baseline(&pool, &id, &columns).await;
    let first: (OffsetDateTime,) =
        sqlx::query_as("SELECT observed_at FROM connector_source_schema WHERE connector_id = $1")
            .bind(&id)
            .fetch_one(&pool)
            .await?;
    // `PR #101 CI run 3`: `baseline` asserts "no accepted shape yet", true
    // only on its first call; the repeat is a plain observation.
    observe_again(&pool, &id, &columns).await;
    let second: (OffsetDateTime,) =
        sqlx::query_as("SELECT observed_at FROM connector_source_schema WHERE connector_id = $1")
            .bind(&id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(first, second);
    assert_eq!(
        list_pending(&pool, &id).await.unwrap(),
        [] as [lakehouse_store::schema_change::SchemaChange; 0]
    );
    assert_eq!(
        list_recent(&pool, &id, 50).await.unwrap(),
        [] as [lakehouse_store::schema_change::SchemaChange; 0]
    );
    Ok(())
}

/// A pending change keeps the baseline, stores the observed shape, and seen
/// again is the same row, reported as not new.
#[sqlx::test(migrations = "../../migrations")]
async fn a_pending_change_seen_twice_is_one_row_and_the_second_is_not_new(
    pool: PgPool,
) -> sqlx::Result<()> {
    let id = connector(&pool).await;
    baseline(&pool, &id, &[col("id", "integer"), col("note", "text")]).await;
    let observed = [col("id", "integer")];
    for expected_new in [true, false] {
        let mut tx = ObservationTx::begin(&pool, &id, "orders").await.unwrap();
        let recorded = tx
            .record(&ObservationWrite {
                observed_columns: &observed,
                observed_primary_key: &["id".to_owned()],
                changes: &[removed("note", ChangeStatus::Pending)],
                accept_observed: false,
                pause_connector: false,
                run_id: Some("run-1"),
                now: OffsetDateTime::now_utc(),
            })
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].is_new, expected_new);
    }
    assert_eq!(list_pending(&pool, &id).await.unwrap().len(), 1);
    let mut tx = ObservationTx::begin(&pool, &id, "orders").await.unwrap();
    let accepted = tx.accepted().await.unwrap().unwrap();
    assert_eq!(
        accepted.columns.len(),
        2,
        "a pending change does not move the baseline"
    );
    assert_eq!(accepted.waiting_columns.unwrap().len(), 1);
    Ok(())
}

/// A pending change the source stops showing is withdrawn.
#[sqlx::test(migrations = "../../migrations")]
async fn a_pending_change_that_no_longer_holds_is_withdrawn(pool: PgPool) -> sqlx::Result<()> {
    let id = connector(&pool).await;
    let full = [col("id", "integer"), col("note", "text")];
    baseline(&pool, &id, &full).await;
    wait_for_removal(&pool, &id, &[col("id", "integer")], false).await;
    assert_eq!(list_pending(&pool, &id).await.unwrap().len(), 1);
    let mut tx = ObservationTx::begin(&pool, &id, "orders").await.unwrap();
    tx.record(&ObservationWrite {
        observed_columns: &full,
        observed_primary_key: &["id".to_owned()],
        changes: &[],
        accept_observed: false,
        pause_connector: false,
        run_id: None,
        now: OffsetDateTime::now_utc(),
    })
    .await
    .unwrap();
    let accepted = tx.accepted().await.unwrap().unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        list_pending(&pool, &id).await.unwrap(),
        [] as [lakehouse_store::schema_change::SchemaChange; 0]
    );
    assert!(accepted.waiting_columns.is_none());
    Ok(())
}

/// Approval accepts the observed shape, marks the removed column inactive,
/// lifts the schema-change pause and is `None` the second time.
#[sqlx::test(migrations = "../../migrations")]
async fn approval_moves_the_baseline_marks_inactive_and_lifts_the_pause(
    pool: PgPool,
) -> sqlx::Result<()> {
    let id = connector(&pool).await;
    baseline(&pool, &id, &[col("id", "integer"), col("note", "text")]).await;
    wait_for_removal(&pool, &id, &[col("id", "integer")], true).await;
    let paused = get_connector(&pool, &id).await.unwrap().unwrap().connector;
    assert_eq!(
        paused.paused_reason.as_deref(),
        Some(SCHEMA_CHANGE_PAUSE_REASON)
    );
    assert!(paused.paused_at.is_some());

    let approval = approve_object(
        &pool,
        &id,
        "orders",
        Some("user-1"),
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap()
    .into_approval()
    .unwrap();
    assert_eq!(approval.approved.len(), 1);
    assert_eq!(approval.approved[0].status, "approved");
    assert!(approval.pause_lifted);

    let inactive = list_inactive_columns(&pool, &id).await.unwrap();
    assert_eq!(inactive.len(), 1);
    assert_eq!(inactive[0].column_name, "note");
    // `SRC-11` (migration 0073): an approved removal keeps SRC-8's reason.
    assert_eq!(inactive[0].reason, "removed_at_source");
    let mut tx = ObservationTx::begin(&pool, &id, "orders").await.unwrap();
    let accepted = tx.accepted().await.unwrap().unwrap();
    assert_eq!(accepted.columns, vec![col("id", "integer")]);
    assert!(accepted.waiting_columns.is_none());
    drop(tx);
    let after = get_connector(&pool, &id).await.unwrap().unwrap().connector;
    assert_eq!(after.paused_at, None);
    assert!(
        approve_object(&pool, &id, "orders", None, OffsetDateTime::now_utc())
            .await
            .unwrap()
            .into_approval()
            .is_none()
    );
    assert_eq!(list_recent(&pool, &id, 50).await.unwrap().len(), 1);
    Ok(())
}

/// A pause set for another reason is not lifted by an approval.
#[sqlx::test(migrations = "../../migrations")]
async fn approval_leaves_a_pause_with_another_reason_alone(pool: PgPool) -> sqlx::Result<()> {
    let id = connector(&pool).await;
    baseline(&pool, &id, &[col("id", "integer"), col("note", "text")]).await;
    wait_for_removal(&pool, &id, &[col("id", "integer")], false).await;
    sqlx::query("UPDATE connector SET paused_reason = 'other', paused_at = now() WHERE id = $1")
        .bind(&id)
        .execute(&pool)
        .await?;
    let approval = approve_object(&pool, &id, "orders", None, OffsetDateTime::now_utc())
        .await
        .unwrap()
        .into_approval()
        .unwrap();
    assert!(!approval.pause_lifted);
    let after = get_connector(&pool, &id).await.unwrap().unwrap().connector;
    assert_eq!(after.paused_reason.as_deref(), Some("other"));
    Ok(())
}

/// A column that is accepted again stops being inactive.
#[sqlx::test(migrations = "../../migrations")]
async fn a_column_that_comes_back_is_no_longer_inactive(pool: PgPool) -> sqlx::Result<()> {
    let id = connector(&pool).await;
    baseline(&pool, &id, &[col("id", "integer"), col("note", "text")]).await;
    wait_for_removal(&pool, &id, &[col("id", "integer")], false).await;
    approve_object(&pool, &id, "orders", None, OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert_eq!(list_inactive_columns(&pool, &id).await.unwrap().len(), 1);

    let back = [col("id", "integer"), col("note", "text")];
    let mut tx = ObservationTx::begin(&pool, &id, "orders").await.unwrap();
    tx.record(&ObservationWrite {
        observed_columns: &back,
        observed_primary_key: &["id".to_owned()],
        changes: &[NewChange {
            kind: ChangeKind::ColumnAdded,
            column_name: "note".to_owned(),
            before_value: None,
            after_value: Some("text".to_owned()),
            breaking: false,
            status: ChangeStatus::Applied,
        }],
        accept_observed: true,
        pause_connector: false,
        run_id: None,
        now: OffsetDateTime::now_utc(),
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        list_inactive_columns(&pool, &id).await.unwrap(),
        [] as [lakehouse_store::schema_change::InactiveColumn; 0]
    );
    Ok(())
}

/// The due list's source row carries `paused`, true only while paused.
#[sqlx::test(migrations = "../../migrations")]
async fn the_ingestible_list_says_which_connector_is_paused(pool: PgPool) -> sqlx::Result<()> {
    let id = connector(&pool).await;
    sqlx::query(
        "UPDATE connector SET adapter = 'sql', ingest_mode = 'batch', secret_ref = 'env:X' \
         WHERE id = $1",
    )
    .bind(&id)
    .execute(&pool)
    .await?;
    // `PR #101 CI run 3`: the migrations seed connectors that have an
    // adapter, and the list has no ORDER BY, so `[0]` is not this connector;
    // find it by id, and check a seeded one stays unpaused.
    let paused_of = |listed: Vec<lakehouse_store::connectors::IngestibleConnector>, id: &str| {
        listed.into_iter().find(|c| c.id == id).map(|c| c.paused)
    };
    assert_eq!(
        paused_of(list_ingestible_connectors(&pool).await.unwrap(), &id),
        Some(false)
    );
    sqlx::query("UPDATE connector SET paused_reason = 'r', paused_at = now() WHERE id = $1")
        .bind(&id)
        .execute(&pool)
        .await?;
    let listed = list_ingestible_connectors(&pool).await.unwrap();
    let seeded = listed
        .iter()
        .find(|c| c.id == "conn-pg-lakehouse")
        .expect("a seeded connector with an adapter");
    assert!(!seeded.paused);
    assert_eq!(paused_of(listed, &id), Some(true));
    Ok(())
}

/// Deleting a connector removes its schema rows (ON DELETE CASCADE).
#[sqlx::test(migrations = "../../migrations")]
async fn deleting_a_connector_removes_its_schema_rows(pool: PgPool) -> sqlx::Result<()> {
    let id = connector(&pool).await;
    baseline(&pool, &id, &[col("id", "integer"), col("note", "text")]).await;
    wait_for_removal(&pool, &id, &[col("id", "integer")], false).await;
    approve_object(&pool, &id, "orders", None, OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert!(delete_connector(&pool, &id).await.unwrap());
    for table in [
        "connector_source_schema",
        "connector_schema_change",
        "connector_inactive_column",
    ] {
        // safe: `table` is one of this test's own literals in the loop above.
        let (count,): (i64,) =
            sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                .fetch_one(&pool)
                .await?;
        assert_eq!(count, 0, "{table}");
    }
    Ok(())
}

// --- SRC-8 task 8: tables that appear at the source (decision D2) -------------

/// A connector with an ingest spec: a `PostgreSQL` dial and one table.
async fn connector_with_spec(pool: &PgPool) -> String {
    let id = connector(pool).await;
    set_ingest_spec(
        pool,
        &id,
        &IngestSpecInput {
            adapter: "sql".to_owned(),
            ingest_mode: "batch".to_owned(),
            dial: serde_json::json!({
                "driver": "postgres", "host": "db.internal", "port": 5432,
                "database": "shop", "user": "reader",
            }),
            source_objects: serde_json::json!([
                {"name": "public.orders", "target": "schema_change_test_orders", "loadMode": "append"}
            ]),
            schedule_cron: Some("0 2 * * *".to_owned()),
        },
    )
    .await
    .unwrap();
    id
}

fn candidate(name: &str, target: &str, refusal: Option<TableRefusal>) -> TableCandidate {
    TableCandidate {
        name: name.to_owned(),
        target: target.to_owned(),
        refusal,
    }
}

async fn objects(pool: &PgPool, id: &str) -> serde_json::Value {
    get_ingest_spec(pool, id)
        .await
        .unwrap()
        .unwrap()
        .source_objects
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_added_table_joins_the_connectors_tables_with_load_mode_replace_and_is_listed_as_applied(
    pool: PgPool,
) {
    let id = connector_with_spec(&pool).await;
    let before = get_ingest_spec(&pool, &id).await.unwrap().unwrap();

    let result = record_table_additions(
        &pool,
        &id,
        &[candidate(
            "public.customers",
            "schema_change_test_customers",
            None,
        )],
        Some("run-1"),
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();

    assert_eq!(result.added, ["public.customers"]);
    assert_eq!(
        result.not_added,
        [] as [(
            std::string::String,
            lakehouse_store::schema_change::TableRefusal
        ); 0]
    );
    assert_eq!(
        objects(&pool, &id).await,
        serde_json::json!([
            {"name": "public.orders", "target": "schema_change_test_orders", "loadMode": "append"},
            {"name": "public.customers", "target": "schema_change_test_customers", "loadMode": "replace"},
        ])
    );
    // Everything else of the spec is written back as it was: SEC-14's
    // re-point rule saw the same target identity.
    let after = get_ingest_spec(&pool, &id).await.unwrap().unwrap();
    assert_eq!(after.dial, before.dial);
    assert_eq!(after.adapter, before.adapter);
    assert_eq!(after.schedule_cron, before.schedule_cron);

    let [change] = &result.changes[..] else {
        panic!("one change")
    };
    assert!(change.is_new);
    assert_eq!(change.change.kind, "table_added");
    assert_eq!(change.change.object_name, "public.customers");
    assert_eq!(change.change.status, "applied");
    assert_eq!(
        change.change.after_value.as_deref(),
        Some("schema_change_test_customers")
    );
    assert_eq!(change.change.run_id.as_deref(), Some("run-1"));
    assert!(!change.change.breaking);
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_second_identical_request_adds_nothing_and_writes_no_row(pool: PgPool) {
    let id = connector_with_spec(&pool).await;
    let ask = [candidate(
        "public.customers",
        "schema_change_test_customers",
        None,
    )];
    record_table_additions(&pool, &id, &ask, None, OffsetDateTime::now_utc())
        .await
        .unwrap();
    let stored = objects(&pool, &id).await;

    let again = record_table_additions(&pool, &id, &ask, None, OffsetDateTime::now_utc())
        .await
        .unwrap();

    assert!(again.added.is_empty() && again.not_added.is_empty() && again.changes.is_empty());
    assert_eq!(objects(&pool, &id).await, stored);
    let (rows,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM connector_schema_change WHERE connector_id = $1 AND kind = 'table_added'",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rows, 1);
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_table_the_caller_refused_is_not_added_and_waits_with_the_fixed_reason(pool: PgPool) {
    let id = connector_with_spec(&pool).await;
    let stored = objects(&pool, &id).await;

    let result = record_table_additions(
        &pool,
        &id,
        &[candidate(
            "public.files",
            "taken_elsewhere",
            Some(TableRefusal::ReservedForUploads),
        )],
        None,
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();

    assert_eq!(result.added, [] as [std::string::String; 0]);
    assert_eq!(
        result.not_added,
        [("public.files".to_owned(), TableRefusal::ReservedForUploads)]
    );
    assert_eq!(objects(&pool, &id).await, stored, "nothing was appended");
    let [change] = &result.changes[..] else {
        panic!("one change")
    };
    assert_eq!(change.change.status, "pending");
    assert_eq!(
        change.change.after_value.as_deref(),
        Some(TableRefusal::ReservedForUploads.reason())
    );
    // The same refusal, seen again, is the same pending row and is not new.
    let again = record_table_additions(
        &pool,
        &id,
        &[candidate(
            "public.files",
            "taken_elsewhere",
            Some(TableRefusal::ReservedForUploads),
        )],
        None,
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    assert!(!again.changes[0].is_new);
    assert_eq!(list_pending(&pool, &id).await.unwrap().len(), 1);
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_target_one_of_the_connectors_own_tables_already_uses_is_refused_under_the_lock(
    pool: PgPool,
) {
    let id = connector_with_spec(&pool).await;

    let result = record_table_additions(
        &pool,
        &id,
        &[
            // Same target as the stored `public.orders`.
            candidate("archive.orders", "schema_change_test_orders", None),
            // Two new tables that would land together: the first wins.
            candidate("public.a", "shared", None),
            candidate("public.b", "shared", None),
        ],
        None,
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();

    assert_eq!(result.added, ["public.a"]);
    assert_eq!(
        result.not_added,
        [
            ("archive.orders".to_owned(), TableRefusal::TargetTaken),
            ("public.b".to_owned(), TableRefusal::TargetTaken),
        ]
    );
    let names: Vec<String> = objects(&pool, &id)
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, ["public.orders", "public.a"]);
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_connector_without_an_ingest_spec_cannot_take_tables_and_nothing_is_written(
    pool: PgPool,
) {
    let id = connector(&pool).await;
    let err = record_table_additions(
        &pool,
        &id,
        &[candidate("public.customers", "t", None)],
        None,
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, StoreError::Validation(_)), "got {err:?}");
    let (rows,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM connector_schema_change WHERE connector_id = $1")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rows, 0);
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_unknown_connector_is_not_found(pool: PgPool) {
    let err = record_table_additions(
        &pool,
        "conn-nope",
        &[candidate("public.customers", "t", None)],
        None,
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, StoreError::NotFound), "got {err:?}");
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_ingestible_list_carries_the_schema_change_policy(pool: PgPool) {
    let id = connector_with_spec(&pool).await;
    sqlx::query("UPDATE connector SET schema_change_policy = 'apply_all' WHERE id = $1")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    let listed = list_ingestible_connectors(&pool).await.unwrap();
    let mine = listed.iter().find(|c| c.id == id).unwrap();
    assert_eq!(mine.schema_change_policy, "apply_all");
    assert_eq!(
        serde_json::to_value(mine).unwrap()["schemaChangePolicy"],
        "apply_all"
    );
}

fn type_change(column: &str, before: &str, after: &str) -> NewChange {
    NewChange {
        kind: ChangeKind::TypeChanged,
        column_name: column.to_owned(),
        before_value: Some(before.to_owned()),
        after_value: Some(after.to_owned()),
        breaking: true,
        status: ChangeStatus::Pending,
    }
}

async fn observe_changes(
    pool: &PgPool,
    id: &str,
    observed: &[ObservedColumn],
    changes: &[NewChange],
) {
    let mut tx = ObservationTx::begin(pool, id, "orders").await.unwrap();
    tx.record(&ObservationWrite {
        observed_columns: observed,
        observed_primary_key: &["id".to_owned()],
        changes,
        accept_observed: false,
        pause_connector: false,
        run_id: Some("run-1"),
        now: OffsetDateTime::now_utc(),
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// `SRC-8 review BLOCKER 2` (decision 10): a waiting type change the column
/// cannot hold is not approvable, and it takes the table's other waiting
/// changes with it, because approval accepts the observed shape as a whole.
#[sqlx::test(migrations = "../../migrations")]
async fn a_type_change_the_column_cannot_hold_is_refused_and_nothing_is_approved(pool: PgPool) {
    let id = connector(&pool).await;
    baseline(&pool, &id, &[col("id", "integer"), col("qty", "integer")]).await;
    let observed = [
        col("id", "integer"),
        col("qty", "text"),
        col("note", "text"),
    ];
    let added = NewChange {
        kind: ChangeKind::ColumnAdded,
        column_name: "note".to_owned(),
        before_value: None,
        after_value: Some("text".to_owned()),
        breaking: false,
        status: ChangeStatus::Pending,
    };
    observe_changes(
        &pool,
        &id,
        &observed,
        &[type_change("qty", "integer", "text"), added],
    )
    .await;

    let pending = list_pending(&pool, &id).await.unwrap();
    assert_eq!(pending.len(), 2);
    assert!(
        pending.iter().all(|c| !c.can_approve),
        "the whole table is blocked: {pending:?}"
    );

    let outcome = approve_object(
        &pool,
        &id,
        "orders",
        Some("user-1"),
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    assert_eq!(outcome, ApproveOutcome::CannotBeLoaded);
    assert_eq!(
        list_pending(&pool, &id).await.unwrap().len(),
        2,
        "not even the added column was approved"
    );
    assert_eq!(
        list_recent(&pool, &id, 50).await.unwrap(),
        [] as [lakehouse_store::schema_change::SchemaChange; 0]
    );
}

/// The same refusal, then the exact sequence the console tells the person to
/// follow: integer to text is observed (waits), the source is put back, the
/// next observation shows no change and nothing is pending.
#[sqlx::test(migrations = "../../migrations")]
async fn the_table_leaves_the_waiting_state_when_the_source_is_put_back(pool: PgPool) {
    let id = connector(&pool).await;
    let original = [col("id", "integer"), col("qty", "integer")];
    baseline(&pool, &id, &original).await;
    observe_changes(
        &pool,
        &id,
        &[col("id", "integer"), col("qty", "text")],
        &[type_change("qty", "integer", "text")],
    )
    .await;
    assert_eq!(list_pending(&pool, &id).await.unwrap().len(), 1);

    observe_changes(&pool, &id, &original, &[]).await;

    assert_eq!(
        list_pending(&pool, &id).await.unwrap(),
        [] as [lakehouse_store::schema_change::SchemaChange; 0]
    );
    assert_eq!(
        approve_object(&pool, &id, "orders", None, OffsetDateTime::now_utc())
            .await
            .unwrap(),
        ApproveOutcome::NothingWaits
    );
}

/// A narrowed type is breaking but loadable: it stays approvable.
#[sqlx::test(migrations = "../../migrations")]
async fn a_narrowed_type_change_is_still_approvable(pool: PgPool) {
    let id = connector(&pool).await;
    baseline(&pool, &id, &[col("id", "integer"), col("qty", "bigint")]).await;
    observe_changes(
        &pool,
        &id,
        &[col("id", "integer"), col("qty", "integer")],
        &[type_change("qty", "bigint", "integer")],
    )
    .await;
    assert!(list_pending(&pool, &id).await.unwrap()[0].can_approve);
    assert!(matches!(
        approve_object(&pool, &id, "orders", None, OffsetDateTime::now_utc())
            .await
            .unwrap(),
        ApproveOutcome::Approved(_)
    ));
}

/// `SRC-8 review SHOULD-FIX 3` (a), (b): a table that could not be added does
/// not count as waiting, so an approval elsewhere still lifts the pause.
#[sqlx::test(migrations = "../../migrations")]
async fn a_table_that_could_not_be_added_does_not_keep_the_connector_paused(pool: PgPool) {
    let id = connector_with_spec(&pool).await;
    baseline(&pool, &id, &[col("id", "integer"), col("note", "text")]).await;
    wait_for_removal(&pool, &id, &[col("id", "integer")], true).await;
    record_table_additions(
        &pool,
        &id,
        &[candidate(
            "public.files",
            "taken",
            Some(TableRefusal::TargetTaken),
        )],
        None,
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();

    let approval = approve_object(&pool, &id, "orders", None, OffsetDateTime::now_utc())
        .await
        .unwrap()
        .into_approval()
        .unwrap();

    assert!(approval.pause_lifted, "the notice is not a waiting table");
    let pending = list_pending(&pool, &id).await.unwrap();
    assert_eq!(pending.len(), 1, "the notice itself is still listed");
    assert_eq!(pending[0].kind, "table_added");
}

/// `SRC-8 review SHOULD-FIX 3` (c), (d): approving the notice marks it seen
/// and adds nothing; the same refusal then makes no row and no alert, while a
/// different reason is a new row.
#[sqlx::test(migrations = "../../migrations")]
async fn a_dismissed_refusal_does_not_come_back_but_a_different_reason_does(pool: PgPool) {
    let id = connector_with_spec(&pool).await;
    let stored = objects(&pool, &id).await;
    let refuse = |reason| vec![candidate("public.files", "taken", Some(reason))];
    record_table_additions(
        &pool,
        &id,
        &refuse(TableRefusal::TargetTaken),
        None,
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();

    let outcome = approve_object(
        &pool,
        &id,
        "public.files",
        Some("user-1"),
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    let ApproveOutcome::Approved(approval) = outcome else {
        panic!("the notice is dismissed: {outcome:?}")
    };
    assert_eq!(approval.approved.len(), 1);
    assert_eq!(approval.approved[0].status, "approved");
    assert!(!approval.pause_lifted);
    assert_eq!(objects(&pool, &id).await, stored, "nothing was added");
    assert_eq!(
        list_pending(&pool, &id).await.unwrap(),
        [] as [lakehouse_store::schema_change::SchemaChange; 0]
    );

    let again = record_table_additions(
        &pool,
        &id,
        &refuse(TableRefusal::TargetTaken),
        None,
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    assert!(again.changes.is_empty(), "no new row, so no alert");
    assert_eq!(again.not_added.len(), 1, "still reported as not added");
    assert_eq!(
        list_pending(&pool, &id).await.unwrap(),
        [] as [lakehouse_store::schema_change::SchemaChange; 0]
    );

    let other = record_table_additions(
        &pool,
        &id,
        &refuse(TableRefusal::ReservedForUploads),
        None,
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    assert_eq!(other.changes.len(), 1);
    assert!(other.changes[0].is_new);
    assert_eq!(list_pending(&pool, &id).await.unwrap().len(), 1);
}

/// A table that was added (applied) is not affected by dismissals: it is
/// selected now, so a later request skips it and records nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn an_added_table_is_never_recorded_again(pool: PgPool) {
    let id = connector_with_spec(&pool).await;
    let first = record_table_additions(
        &pool,
        &id,
        &[candidate(
            "public.invoices",
            "schema_change_test_invoices",
            None,
        )],
        None,
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    assert_eq!(first.added.len(), 1);
    let second = record_table_additions(
        &pool,
        &id,
        &[candidate(
            "public.invoices",
            "schema_change_test_invoices",
            None,
        )],
        None,
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    assert!(second.changes.is_empty() && second.added.is_empty());
    assert_eq!(list_recent(&pool, &id, 50).await.unwrap().len(), 1);
}

// --- SRC-8 review BLOCKER 3b: removing a table clears what waits for it -------

/// A connector selecting `orders` and `customers`, through the one write of
/// the selection.
async fn connector_selecting_orders_and_customers(pool: &PgPool) -> String {
    let id = connector(pool).await;
    select_tables(pool, &id, &["orders", "customers"]).await;
    id
}

async fn select_tables(pool: &PgPool, id: &str, names: &[&str]) {
    let objects: Vec<_> = names
        .iter()
        .map(|n| serde_json::json!({"name": n, "target": format!("t_{n}"), "loadMode": "replace"}))
        .collect();
    set_ingest_spec(
        pool,
        id,
        &IngestSpecInput {
            adapter: "sql".to_owned(),
            ingest_mode: "batch".to_owned(),
            dial: serde_json::json!({
                "driver": "postgres", "host": "db.internal", "port": 5432,
                "database": "shop", "user": "reader",
            }),
            source_objects: serde_json::Value::Array(objects),
            schedule_cron: None,
        },
    )
    .await
    .unwrap();
}

/// Observe `object`: the baseline when `changes` is empty, else a waiting
/// removal of `note`; `pause` as the decision said.
async fn observe_object(pool: &PgPool, id: &str, object: &str, waits: bool, pause: bool) {
    let mut tx = ObservationTx::begin(pool, id, object).await.unwrap();
    let observed = if waits {
        vec![col("id", "integer")]
    } else {
        vec![col("id", "integer"), col("note", "text")]
    };
    let changes = if waits {
        vec![removed("note", ChangeStatus::Pending)]
    } else {
        vec![]
    };
    tx.record(&ObservationWrite {
        observed_columns: &observed,
        observed_primary_key: &["id".to_owned()],
        changes: &changes,
        accept_observed: !waits,
        pause_connector: pause,
        run_id: None,
        now: OffsetDateTime::now_utc(),
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// Removing the only waiting table from the selection clears its pending
/// change, its waiting shape and baseline and its inactive columns, lifts the
/// schema-change pause, and adding it back starts from a fresh baseline.
#[sqlx::test(migrations = "../../migrations")]
async fn removing_a_table_clears_what_waits_for_it_and_lifts_the_pause(pool: PgPool) {
    let id = connector_selecting_orders_and_customers(&pool).await;
    observe_object(&pool, &id, "orders", false, false).await;
    observe_object(&pool, &id, "orders", true, true).await;
    sqlx::query(
        "INSERT INTO connector_inactive_column (connector_id, object_name, column_name, \
         inactive_since) VALUES ($1, 'orders', 'old_col', now())",
    )
    .bind(&id)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(list_pending(&pool, &id).await.unwrap().len(), 1);

    select_tables(&pool, &id, &["customers"]).await;

    assert_eq!(
        list_pending(&pool, &id).await.unwrap(),
        [] as [lakehouse_store::schema_change::SchemaChange; 0]
    );
    assert_eq!(
        list_inactive_columns(&pool, &id).await.unwrap(),
        [] as [lakehouse_store::schema_change::InactiveColumn; 0]
    );
    let after = get_connector(&pool, &id).await.unwrap().unwrap().connector;
    assert_eq!(after.paused_at, None, "the pause went with the table");
    assert_eq!(after.paused_reason, None);
    // Adding the table again: a baseline observation, no change to compare.
    select_tables(&pool, &id, &["customers", "orders"]).await;
    let mut tx = ObservationTx::begin(&pool, &id, "orders").await.unwrap();
    assert!(tx.accepted().await.unwrap().is_none());
}

/// Removing one table leaves another table's pending change, and so the
/// pause it set, where they are; a pause with another reason is also left.
#[sqlx::test(migrations = "../../migrations")]
async fn removing_one_table_leaves_another_tables_pending_change_and_the_pause(pool: PgPool) {
    let id = connector_selecting_orders_and_customers(&pool).await;
    observe_object(&pool, &id, "orders", false, false).await;
    observe_object(&pool, &id, "orders", true, true).await;
    observe_object(&pool, &id, "customers", false, false).await;
    observe_object(&pool, &id, "customers", true, true).await;

    select_tables(&pool, &id, &["customers"]).await;

    let pending = list_pending(&pool, &id).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].object_name, "customers");
    let after = get_connector(&pool, &id).await.unwrap().unwrap().connector;
    assert_eq!(
        after.paused_reason.as_deref(),
        Some(SCHEMA_CHANGE_PAUSE_REASON)
    );

    // Only the schema-change reason is lifted: another reason stays when the
    // last waiting table is removed.
    sqlx::query("UPDATE connector SET paused_reason = 'other' WHERE id = $1")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    select_tables(&pool, &id, &["orders"]).await;
    assert_eq!(
        list_pending(&pool, &id).await.unwrap(),
        [] as [lakehouse_store::schema_change::SchemaChange; 0]
    );
    let after = get_connector(&pool, &id).await.unwrap().unwrap().connector;
    assert_eq!(after.paused_reason.as_deref(), Some("other"));
}

// --- SRC-16 F2: only a change Approve would take holds the pause -------------

/// Observe `customers` as a baseline `[id, qty integer]`, then a waiting
/// `qty integer -> text` change (the type the column cannot hold). It sets no
/// pause itself (`SRC-8 review BLOCKER 3a`).
async fn customers_waiting_on_an_unloadable_type(pool: &PgPool, id: &str) {
    for (observed, changes, accept) in [
        (
            vec![col("id", "integer"), col("qty", "integer")],
            vec![],
            true,
        ),
        (
            vec![col("id", "integer"), col("qty", "text")],
            vec![type_change("qty", "integer", "text")],
            false,
        ),
    ] {
        let mut tx = ObservationTx::begin(pool, id, "customers").await.unwrap();
        tx.record(&ObservationWrite {
            observed_columns: &observed,
            observed_primary_key: &["id".to_owned()],
            changes: &changes,
            accept_observed: accept,
            pause_connector: false,
            run_id: None,
            now: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
}

/// `SRC-16` F2: `orders` waits on a removal and paused the connector;
/// `customers` waits on a type Approve refuses. Approving `orders` lifts the
/// pause, `customers` keeps waiting, and removing `customers` from the
/// selection clears it (`SRC-8 review BLOCKER 3b` still holds).
#[sqlx::test(migrations = "../../migrations")]
async fn an_unapprovable_change_on_another_table_does_not_keep_the_pause(pool: PgPool) {
    let id = connector_selecting_orders_and_customers(&pool).await;
    observe_object(&pool, &id, "orders", false, false).await;
    observe_object(&pool, &id, "orders", true, true).await;
    customers_waiting_on_an_unloadable_type(&pool, &id).await;
    assert_eq!(list_pending(&pool, &id).await.unwrap().len(), 2);

    let approval = approve_object(&pool, &id, "orders", None, OffsetDateTime::now_utc())
        .await
        .unwrap()
        .into_approval()
        .unwrap();

    assert!(approval.pause_lifted, "customers cannot be approved");
    let after = get_connector(&pool, &id).await.unwrap().unwrap().connector;
    assert_eq!(after.paused_at, None);
    let pending = list_pending(&pool, &id).await.unwrap();
    assert_eq!(pending.len(), 1, "customers keeps waiting on its own");
    assert_eq!(pending[0].object_name, "customers");
    assert!(!pending[0].can_approve);

    // Removing the table still clears what waits for it, and a schema-change
    // pause written meanwhile goes with it.
    sqlx::query("UPDATE connector SET paused_reason = $2, paused_at = now() WHERE id = $1")
        .bind(&id)
        .bind(SCHEMA_CHANGE_PAUSE_REASON)
        .execute(&pool)
        .await
        .unwrap();
    select_tables(&pool, &id, &["orders"]).await;
    assert_eq!(
        list_pending(&pool, &id).await.unwrap(),
        [] as [lakehouse_store::schema_change::SchemaChange; 0]
    );
    let after = get_connector(&pool, &id).await.unwrap().unwrap().connector;
    assert_eq!(after.paused_at, None);
}

/// `SRC-16` F2, the other side: an approvable change on another table still
/// holds the pause.
#[sqlx::test(migrations = "../../migrations")]
async fn an_approvable_change_on_another_table_still_keeps_the_pause(pool: PgPool) {
    let id = connector_selecting_orders_and_customers(&pool).await;
    for object in ["orders", "customers"] {
        observe_object(&pool, &id, object, false, false).await;
        observe_object(&pool, &id, object, true, true).await;
    }

    let approval = approve_object(&pool, &id, "orders", None, OffsetDateTime::now_utc())
        .await
        .unwrap()
        .into_approval()
        .unwrap();

    assert!(!approval.pause_lifted);
    let after = get_connector(&pool, &id).await.unwrap().unwrap().connector;
    assert_eq!(
        after.paused_reason.as_deref(),
        Some(SCHEMA_CHANGE_PAUSE_REASON)
    );
}

// --- SRC-8 task 11: inactive columns of one Bronze table ------------------------

/// Approving a removal stores the loaded name read from the old baseline, and
/// the catalog's one query finds the column by the table's target, leaving
/// out a row without a loaded name and another table's rows.
#[sqlx::test(migrations = "../../migrations")]
async fn the_inactive_columns_of_a_bronze_table_are_found_by_target_and_loaded_name(pool: PgPool) {
    use lakehouse_store::schema_change::inactive_columns_of_table;
    let id = connector_selecting_orders_and_customers(&pool).await;
    let mut named = col("OrderDate", "date");
    named.loaded_name = Some("order_date".to_owned());
    {
        let mut tx = ObservationTx::begin(&pool, &id, "orders").await.unwrap();
        tx.record(&ObservationWrite {
            observed_columns: &[col("id", "integer"), named, col("legacy", "text")],
            observed_primary_key: &["id".to_owned()],
            changes: &[],
            accept_observed: true,
            pause_connector: false,
            run_id: None,
            now: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    let removed_both = [
        removed("OrderDate", ChangeStatus::Pending),
        removed("legacy", ChangeStatus::Pending),
    ];
    let mut tx = ObservationTx::begin(&pool, &id, "orders").await.unwrap();
    tx.record(&ObservationWrite {
        observed_columns: &[col("id", "integer")],
        observed_primary_key: &["id".to_owned()],
        changes: &removed_both,
        accept_observed: false,
        pause_connector: false,
        run_id: None,
        now: OffsetDateTime::now_utc(),
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
    approve_object(&pool, &id, "orders", None, OffsetDateTime::now_utc())
        .await
        .unwrap();

    let marks = inactive_columns_of_table(&pool, "t_orders").await.unwrap();
    assert_eq!(
        marks.len(),
        1,
        "the row without a loaded name marks nothing"
    );
    assert_eq!(marks[0].0, "order_date");
    assert_eq!(
        inactive_columns_of_table(&pool, "t_customers")
            .await
            .unwrap(),
        [] as [(std::string::String, lakehouse_store::schema_change::IsoTime); 0]
    );
    assert_eq!(
        inactive_columns_of_table(&pool, "no_such_target")
            .await
            .unwrap(),
        [] as [(std::string::String, lakehouse_store::schema_change::IsoTime); 0]
    );
    let listed = list_inactive_columns(&pool, &id).await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(
        listed
            .iter()
            .find(|c| c.column_name == "OrderDate")
            .and_then(|c| c.loaded_name.as_deref()),
        Some("order_date")
    );
}

/// `PR #101 CI run 2` (G6 SRC-8 step 4): the whole life of the gate's table.
/// Baseline, an added column accepted (the baseline MOVES), the column
/// dropped (the table waits), approval: the loaded name of the removed column
/// must come from the moved baseline, and the catalog's query must return it.
#[sqlx::test(migrations = "../../migrations")]
async fn a_column_removed_after_an_added_column_keeps_its_loaded_name_through_approval(
    pool: PgPool,
) {
    use lakehouse_store::schema_change::inactive_columns_of_table;
    let id = connector_selecting_orders_and_customers(&pool).await;
    let loaded = |name: &str, type_name: &str| {
        let mut c = col(name, type_name);
        c.loaded_name = Some(name.to_owned());
        c
    };
    let record = |observed: Vec<ObservedColumn>, changes: Vec<NewChange>, accept: bool| {
        let pool = pool.clone();
        let id = id.clone();
        async move {
            let mut tx = ObservationTx::begin(&pool, &id, "orders").await.unwrap();
            tx.record(&ObservationWrite {
                observed_columns: &observed,
                observed_primary_key: &["id".to_owned()],
                changes: &changes,
                accept_observed: accept,
                pause_connector: false,
                run_id: None,
                now: OffsetDateTime::now_utc(),
            })
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
    };
    // 1. baseline: id, name, qty
    record(
        vec![
            loaded("id", "int"),
            loaded("name", "varchar(50)"),
            loaded("qty", "int"),
        ],
        vec![],
        true,
    )
    .await;
    // 2. `note` added and applied: the accepted shape moves.
    record(
        vec![
            loaded("id", "int"),
            loaded("name", "varchar(50)"),
            loaded("qty", "int"),
            loaded("note", "varchar(50)"),
        ],
        vec![NewChange {
            kind: ChangeKind::ColumnAdded,
            column_name: "note".to_owned(),
            before_value: None,
            after_value: Some("varchar(50)".to_owned()),
            breaking: false,
            status: ChangeStatus::Applied,
        }],
        true,
    )
    .await;
    // 3. `qty` dropped: waits (the baseline stays).
    record(
        vec![
            loaded("id", "int"),
            loaded("name", "varchar(50)"),
            loaded("note", "varchar(50)"),
        ],
        vec![removed("qty", ChangeStatus::Pending)],
        false,
    )
    .await;
    // 4. approve.
    approve_object(&pool, &id, "orders", None, OffsetDateTime::now_utc())
        .await
        .unwrap()
        .into_approval()
        .unwrap();

    let listed = list_inactive_columns(&pool, &id).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].column_name, "qty");
    assert_eq!(listed[0].loaded_name.as_deref(), Some("qty"));
    let marks = inactive_columns_of_table(&pool, "t_orders").await.unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].0, "qty");
}

/// Save `objects` as the connector's selection (the same `PostgreSQL` dial as
/// `select_tables`).
async fn save_objects(pool: &PgPool, id: &str, objects: serde_json::Value) {
    set_ingest_spec(
        pool,
        id,
        &IngestSpecInput {
            adapter: "sql".to_owned(),
            ingest_mode: "batch".to_owned(),
            dial: serde_json::json!({
                "driver": "postgres", "host": "db.internal", "port": 5432,
                "database": "shop", "user": "reader",
            }),
            source_objects: objects,
            schedule_cron: None,
        },
    )
    .await
    .unwrap();
}

/// `SRC-11` D10: a column left out of a table that keeps its rows is marked
/// inactive with its own reason when the spec is saved, carries the Bronze
/// name the baseline knows, survives a before-load observation that sees the
/// column at the source, and is cleared when the column is ticked again, when
/// the table replaces its rows, or when the table leaves the selection.
#[sqlx::test(migrations = "../../migrations")]
async fn a_column_left_out_is_marked_inactive_and_cleared_when_ticked_again(pool: PgPool) {
    use lakehouse_store::schema_change::inactive_columns_of_table;
    let id = connector(&pool).await;
    let append = |excluded: &[&str]| {
        serde_json::json!([{
            "name": "orders", "target": "t_orders", "loadMode": "append",
            "excludedColumns": excluded
        }])
    };
    let mut named = col("OrderDate", "date");
    named.loaded_name = Some("order_date".to_owned());
    let observed = [col("id", "integer"), named, col("note", "text")];
    let observe = |accept: bool| {
        let pool = pool.clone();
        let id = id.clone();
        let observed = observed.clone();
        async move {
            let mut tx = ObservationTx::begin(&pool, &id, "orders").await.unwrap();
            tx.record(&ObservationWrite {
                observed_columns: &observed,
                observed_primary_key: &["id".to_owned()],
                changes: &[],
                accept_observed: accept,
                pause_connector: false,
                run_id: None,
                now: OffsetDateTime::now_utc(),
            })
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
    };
    observe(true).await;

    save_objects(&pool, &id, append(&["OrderDate", "note"])).await;
    let listed = list_inactive_columns(&pool, &id).await.unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|c| c.reason == "excluded"));
    let date = listed
        .iter()
        .find(|c| c.column_name == "OrderDate")
        .unwrap();
    assert_eq!(date.loaded_name.as_deref(), Some("order_date"));
    let marks = inactive_columns_of_table(&pool, "t_orders").await.unwrap();
    assert_eq!(
        marks.len(),
        1,
        "the column with no Bronze name marks nothing"
    );
    assert_eq!(marks[0].0, "order_date");

    // Ticking OrderDate again clears its mark only.
    save_objects(&pool, &id, append(&["note"])).await;
    let listed = list_inactive_columns(&pool, &id).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].column_name, "note");

    // The before-load observation sees `note` at the source and accepts the
    // shape: that is not "the column came back", the mark stays.
    observe(true).await;
    assert_eq!(list_inactive_columns(&pool, &id).await.unwrap().len(), 1);

    // A table that replaces its rows has no column left to mark.
    save_objects(
        &pool,
        &id,
        serde_json::json!([{
            "name": "orders", "target": "t_orders", "loadMode": "replace",
            "excludedColumns": ["note"]
        }]),
    )
    .await;
    assert_eq!(
        list_inactive_columns(&pool, &id).await.unwrap(),
        [] as [lakehouse_store::schema_change::InactiveColumn; 0]
    );

    // A table taken out of the selection takes its marks with it.
    save_objects(&pool, &id, append(&["note"])).await;
    assert_eq!(list_inactive_columns(&pool, &id).await.unwrap().len(), 1);
    save_objects(&pool, &id, serde_json::json!([])).await;
    assert_eq!(
        list_inactive_columns(&pool, &id).await.unwrap(),
        [] as [lakehouse_store::schema_change::InactiveColumn; 0]
    );
}

// --- SRC-21: the pause and a key column's pending removal (SRC-10 x SRC-16) ---

/// Write a first observation of `object` as its baseline. [`baseline`] is the
/// same for the one table the older tests use, `orders`.
async fn baseline_of(pool: &PgPool, id: &str, object: &str, columns: &[ObservedColumn]) {
    let mut tx = ObservationTx::begin(pool, id, object).await.unwrap();
    tx.record(&ObservationWrite {
        observed_columns: columns,
        observed_primary_key: &[],
        changes: &[],
        accept_observed: true,
        pause_connector: false,
        run_id: None,
        now: OffsetDateTime::now_utc(),
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// `object` is seen without `column`: a removal that waits, and the connector
/// is paused (policy `pause`).
async fn wait_for_removal_of(
    pool: &PgPool,
    id: &str,
    object: &str,
    observed: &[ObservedColumn],
    column: &str,
) {
    let mut tx = ObservationTx::begin(pool, id, object).await.unwrap();
    tx.record(&ObservationWrite {
        observed_columns: observed,
        observed_primary_key: &[],
        changes: &[removed(column, ChangeStatus::Pending)],
        accept_observed: false,
        pause_connector: true,
        run_id: Some("run-1"),
        now: OffsetDateTime::now_utc(),
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// A paused connector with two tables. `public.orders` deduplicates on `id`
/// and has a pending removal of `id` (Approve refuses it, `KeyStillNamed`).
/// `public.items` appends and has a pending removal of `note` (Approve takes
/// it).
async fn paused_with_a_key_removal_and_an_approvable_change(pool: &PgPool) -> String {
    let id = connector(pool).await;
    set_ingest_spec(
        pool,
        &id,
        &IngestSpecInput {
            adapter: "sql".to_owned(),
            ingest_mode: "batch".to_owned(),
            dial: serde_json::json!({
                "driver": "postgres", "host": "db.internal", "port": 5432,
                "database": "shop", "user": "reader",
            }),
            source_objects: serde_json::json!([
                {"name": "public.orders", "target": "src21_orders",
                 "loadMode": "replace_dedup", "primaryKey": ["id"]},
                {"name": "public.items", "target": "src21_items", "loadMode": "append"},
            ]),
            schedule_cron: None,
        },
    )
    .await
    .unwrap();
    baseline_of(
        pool,
        &id,
        "public.orders",
        &[col("id", "integer"), col("qty", "integer")],
    )
    .await;
    baseline_of(
        pool,
        &id,
        "public.items",
        &[col("id", "integer"), col("note", "text")],
    )
    .await;
    wait_for_removal_of(pool, &id, "public.orders", &[col("qty", "integer")], "id").await;
    wait_for_removal_of(pool, &id, "public.items", &[col("id", "integer")], "note").await;
    id
}

/// `SRC-10` x `SRC-16` merge (`SHOULD-FIX`, no test covered this pair of
/// tables): `lift_pause_if_nothing_waits` reads the deduplicating keys, so a
/// pending removal of a key column, which Approve refuses, does not hold the
/// pause. Approving the other table lifts it and the key removal stays
/// pending.
#[sqlx::test(migrations = "../../migrations")]
async fn approving_the_other_table_lifts_the_pause_though_a_key_column_removal_still_waits(
    pool: PgPool,
) {
    let id = paused_with_a_key_removal_and_an_approvable_change(&pool).await;
    let pending = list_pending(&pool, &id).await.unwrap();
    let can_approve = |object: &str| {
        pending
            .iter()
            .find(|c| c.object_name == object)
            .unwrap()
            .can_approve
    };
    assert!(
        !can_approve("public.orders"),
        "Approve refuses a key column"
    );
    assert!(can_approve("public.items"));

    let approval = approve_object(
        &pool,
        &id,
        "public.items",
        Some("user-1"),
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap()
    .into_approval()
    .unwrap();

    assert!(
        approval.pause_lifted,
        "only a change Approve would take holds the pause"
    );
    let connector = get_connector(&pool, &id).await.unwrap().unwrap().connector;
    assert_eq!(connector.paused_reason, None);
    assert_eq!(connector.paused_at, None);
    let still_pending = list_pending(&pool, &id).await.unwrap();
    assert_eq!(still_pending.len(), 1, "{still_pending:?}");
    assert_eq!(still_pending[0].object_name, "public.orders");
    assert_eq!(still_pending[0].column_name, "id");
    assert_eq!(
        approve_object(&pool, &id, "public.orders", None, OffsetDateTime::now_utc())
            .await
            .unwrap(),
        ApproveOutcome::KeyStillNamed,
        "the key column's removal is still refused"
    );
}

/// The opposite: while the other table's approvable change is pending the
/// pause holds, and the refused approval of the key column's table does not
/// lift it or change anything.
#[sqlx::test(migrations = "../../migrations")]
async fn the_pause_holds_while_the_other_tables_approvable_change_is_pending(pool: PgPool) {
    let id = paused_with_a_key_removal_and_an_approvable_change(&pool).await;

    assert_eq!(
        approve_object(
            &pool,
            &id,
            "public.orders",
            Some("user-1"),
            OffsetDateTime::now_utc()
        )
        .await
        .unwrap(),
        ApproveOutcome::KeyStillNamed
    );

    let connector = get_connector(&pool, &id).await.unwrap().unwrap().connector;
    assert_eq!(
        connector.paused_reason.as_deref(),
        Some(SCHEMA_CHANGE_PAUSE_REASON)
    );
    assert!(connector.paused_at.is_some());
    assert_eq!(list_pending(&pool, &id).await.unwrap().len(), 2);
}
