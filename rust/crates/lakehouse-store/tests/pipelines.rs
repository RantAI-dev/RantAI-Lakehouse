//! Integration tests for `pipelines.rs` against a real Postgres — WS4 item
//! D3: `CreatePipelineBody`'s `incremental_column`/`transforms`/
//! `fbic_enabled` used to be accepted and dropped on the floor
//! (`#[allow(dead_code, ...)]` at `routes/pipelines.rs`); this proves they
//! now round-trip through `create_pipeline`/`get_definition`.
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

use lakehouse_store::error::StoreError;
use lakehouse_store::identity::{CreateTenantInput, create_tenant};
use lakehouse_store::pipelines::{self, CreatePipelineInput, PipelineFilter, UpdatePipelineInput};
use sqlx::PgPool;
use std::sync::atomic::{AtomicU64, Ordering};
use uuid::Uuid;

/// BLD-20: the store now refuses two live pipelines with the same output
/// table, so every fixture that creates more than one pipeline in a test has
/// to give each one a distinct target. A process-wide counter makes every
/// call to [`input`] a fresh `(silver, orders_clean_<n>)` claim; tests that
/// assert an exact target derive it from the input they created with instead
/// of hard-coding `orders_clean`.
static TARGET_SEQ: AtomicU64 = AtomicU64::new(0);

fn input() -> CreatePipelineInput {
    let seq = TARGET_SEQ.fetch_add(1, Ordering::Relaxed);
    CreatePipelineInput {
        published: Vec::new(),
        on_column_change: "replace".to_owned(),
        incremental_strategy: "append".to_owned(),
        partition_granularity: "day".to_owned(),
        lookback_hours: 0,
        inputs: Vec::new(),
        steps: Vec::new(),
        name: "orders_hourly_rollup".to_owned(),
        kind: "incremental".to_owned(),
        source_zone: "bronze".to_owned(),
        source_table: "orders".to_owned(),
        incremental_column: Some("updated_at".to_owned()),
        transforms: vec![
            "dedupe(order_id)".to_owned(),
            "select(order_id,total)".to_owned(),
        ],
        fbic_enabled: true,
        target_zone: "silver".to_owned(),
        target_table: format!("orders_clean_{seq}"),
        schedule: "manual".to_owned(),
        owner: None,
        description: None,
        // None here means "use the migration's DEFAULT 2" — not "set 0".
        // The per-row tests that need a specific count set it explicitly.
        max_retries: None,
        tenant_id: None,
        depends_on: vec!["pl-up-1".to_owned(), "ingest_job".to_owned()],
        connector_id: None,
        // PR #57 review F1.7: callers that need to know the id before
        // the row is committed pass `Some(...)`; the store fixtures
        // here want the default `slug_id` derivation, which is exactly
        // what `id: None` triggers in `create_pipeline`.
        id: None,
        // BLD-2: the default fixture has no target lag; the tests below
        // that are about one set it explicitly.
        target_lag: None,
        // BLD-1 / D1: the fixtures here are not authored by a user, so
        // they carry no author and, by D2, would not run. Tests that care
        // about `run_as` set it explicitly.
        run_as: None,
    }
}

/// A round-tripped `AuthoredDefinition` carries the real
/// `incremental_column`/`transforms`/`fbic_enabled` values this task
/// persists, not the pre-Phase-D dropped ones (which would report `None`/
/// `[]`/`false` regardless of what was submitted).
#[sqlx::test(migrations = "../../migrations")]
async fn create_pipeline_persists_incremental_column_fbic_enabled_and_transforms(
    pool: PgPool,
) -> sqlx::Result<()> {
    let fixture = input();
    let created = pipelines::create_pipeline(&pool, &fixture, None)
        .await
        .expect("create_pipeline should succeed");

    let definition = pipelines::get_definition(&pool, &created.id)
        .await
        .expect("get_definition should succeed")
        .expect("definition should exist for a pipeline just created");

    assert_eq!(definition.source_zone, "bronze");
    assert_eq!(definition.source_table, "orders");
    assert_eq!(definition.target_zone, fixture.target_zone);
    assert_eq!(definition.target_table, fixture.target_table);
    assert_eq!(definition.incremental_column, Some("updated_at".to_owned()));
    assert_eq!(
        definition.transforms,
        vec![
            "dedupe(order_id)".to_owned(),
            "select(order_id,total)".to_owned()
        ]
    );
    assert!(definition.fbic_enabled);
    assert_eq!(definition.connector_id, None);
    Ok(())
}

/// A pipeline created with none of the three optional fields set reports
/// the honest "not configured" shape — `None`/`[]`/`false` — rather than a
/// row `get_definition` cannot read at all.
#[sqlx::test(migrations = "../../migrations")]
async fn get_definition_reports_absent_optional_fields_honestly(pool: PgPool) -> sqlx::Result<()> {
    let mut plain = input();
    plain.incremental_column = None;
    plain.transforms = Vec::new();
    plain.fbic_enabled = false;

    let created = pipelines::create_pipeline(&pool, &plain, None)
        .await
        .expect("create_pipeline should succeed");
    let definition = pipelines::get_definition(&pool, &created.id)
        .await
        .expect("get_definition should succeed")
        .expect("definition should exist");

    assert_eq!(definition.incremental_column, None);
    assert_eq!(definition.transforms, [] as [std::string::String; 0]);
    assert!(!definition.fbic_enabled);
    Ok(())
}

/// BLD-12: the three materialization columns survive create, the detail read,
/// the list read and the orchestrator's runnable read — including a
/// non-default strategy, granularity and lookback. A row that loses one of
/// these between the store and the factory would run with the wrong materialization
/// semantics, so the round-trip is pinned at every read the factory uses.
#[sqlx::test(migrations = "../../migrations")]
async fn incremental_materialization_fields_round_trip_through_every_read(
    pool: PgPool,
) -> sqlx::Result<()> {
    let mut configured = input();
    configured.name = "bld12-roundtrip".to_owned();
    configured.incremental_strategy = "partition_replace".to_owned();
    configured.partition_granularity = "month".to_owned();
    configured.lookback_hours = 24;
    let created = pipelines::create_pipeline(&pool, &configured, None)
        .await
        .expect("create should succeed");
    assert_eq!(created.incremental_strategy, "partition_replace");
    assert_eq!(created.partition_granularity, "month");
    assert_eq!(created.lookback_hours, 24);
    assert_eq!(created.incremental_column.as_deref(), Some("updated_at"));

    let detail = pipelines::get_pipeline(&pool, &created.id)
        .await
        .expect("get_pipeline should succeed")
        .expect("pipeline should exist");
    assert_eq!(detail.incremental_strategy, "partition_replace");
    assert_eq!(detail.partition_granularity, "month");
    assert_eq!(detail.lookback_hours, 24);

    let definition = pipelines::get_definition(&pool, &created.id)
        .await
        .expect("get_definition should succeed")
        .expect("definition should exist");
    assert_eq!(definition.incremental_strategy, "partition_replace");
    assert_eq!(definition.partition_granularity, "month");
    assert_eq!(definition.lookback_hours, 24);

    let list = pipelines::list_pipelines(
        &pool,
        &pipelines::PipelineFilter {
            all_tenants: true,
            ..Default::default()
        },
    )
    .await
    .expect("list_pipelines should succeed");
    let listed = list.iter().find(|p| p.id == created.id).expect("listed");
    assert_eq!(listed.incremental_strategy, "partition_replace");
    assert_eq!(listed.partition_granularity, "month");
    assert_eq!(listed.lookback_hours, 24);

    pipelines::set_status(&pool, &created.id, "ready")
        .await
        .expect("set_status should succeed");
    let runnable = pipelines::list_runnable_pipelines(&pool)
        .await
        .expect("list_runnable should succeed")
        .pipelines;
    let one = runnable
        .iter()
        .find(|p| p.id == created.id)
        .expect("runnable");
    assert_eq!(one.kind, "incremental");
    assert_eq!(one.incremental_strategy, "partition_replace");
    assert_eq!(one.partition_granularity, "month");
    assert_eq!(one.lookback_hours, 24);
    assert_eq!(one.definition.incremental_strategy, "partition_replace");
    Ok(())
}

/// BLD-12: an `update_pipeline` that changes the materialization config
/// persists it and the version snapshot replays it. A batch save that clears
/// the cursor column resets the other three fields to their defaults.
#[sqlx::test(migrations = "../../migrations")]
async fn update_pipeline_persists_materialization_fields_in_the_row_and_snapshot(
    pool: PgPool,
) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create should succeed");
    let mut change = input();
    change.incremental_strategy = "partition_replace".to_owned();
    change.partition_granularity = "month".to_owned();
    change.lookback_hours = 48;
    pipelines::update_pipeline(
        &pool,
        &created.id,
        &pipelines::UpdatePipelineInput {
            published: None,
            on_column_change: None,
            incremental_strategy: change.incremental_strategy.clone(),
            partition_granularity: change.partition_granularity.clone(),
            lookback_hours: change.lookback_hours,
            inputs: Vec::new(),
            steps: Vec::new(),
            run_as: pipelines::RunAsChange::Keep,
            kind: change.kind.clone(),
            source_zone: change.source_zone.clone(),
            source_table: change.source_table.clone(),
            incremental_column: change.incremental_column.clone(),
            transforms: change.transforms.clone(),
            fbic_enabled: change.fbic_enabled,
            target_zone: change.target_zone.clone(),
            target_table: change.target_table.clone(),
            schedule: change.schedule.clone(),
            owner: None,
            description: None,
            max_retries: None,
            depends_on: None,
            connector_id: pipelines::ConnectorChange::Keep,
        },
        None,
    )
    .await
    .expect("update should succeed")
    .expect("pipeline should exist");

    let definition = pipelines::get_definition(&pool, &created.id)
        .await
        .expect("get_definition should succeed")
        .expect("definition should exist");
    assert_eq!(definition.incremental_strategy, "partition_replace");
    assert_eq!(definition.partition_granularity, "month");
    assert_eq!(definition.lookback_hours, 48);

    let snapshot = pipelines::get_definition_version(&pool, &created.id, 2)
        .await
        .expect("version read should succeed")
        .expect("updated version should exist");
    assert_eq!(snapshot.incremental_strategy, "partition_replace");
    assert_eq!(snapshot.partition_granularity, "month");
    assert_eq!(snapshot.lookback_hours, 48);
    Ok(())
}

// ── R3 plan 2a: depends_on (migration 0052) ───────────────────────────────

/// A pipeline created with a non-empty `depends_on` reads back the same
/// list, in order, on `get_pipeline`/`list_pipelines`/`list_runnable_pipelines`
/// (the factory's import-time round-trip). The column is a `text[]`, bound
/// end-to-end — no SQL interpolation anywhere in this path.
#[sqlx::test(migrations = "../../migrations")]
async fn depends_on_round_trips_through_create_and_runnable(pool: PgPool) -> sqlx::Result<()> {
    let mut with_deps = input();
    with_deps.name = "with-deps".to_owned();
    with_deps.depends_on = vec!["pl-up-1".to_owned(), "ingest_job".to_owned()];
    let created = pipelines::create_pipeline(&pool, &with_deps, None)
        .await
        .expect("create should succeed");

    let read = pipelines::get_pipeline(&pool, &created.id)
        .await
        .expect("get_pipeline should succeed")
        .expect("pipeline should exist");
    assert_eq!(read.depends_on, vec!["pl-up-1", "ingest_job"]);

    pipelines::set_status(&pool, &created.id, "ready")
        .await
        .expect("set_status should succeed");
    let runnable = pipelines::list_runnable_pipelines(&pool)
        .await
        .expect("list_runnable should succeed")
        .pipelines;
    let one = runnable
        .iter()
        .find(|p| p.id == created.id)
        .expect("pipeline should appear in the runnable list");
    assert_eq!(one.depends_on, vec!["pl-up-1", "ingest_job"]);
    Ok(())
}

/// `update_pipeline` replaces `depends_on` wholesale — the same shape as
/// every other editable column the PUT route owns (`source`, `target`,
/// `transforms`, ...).
#[sqlx::test(migrations = "../../migrations")]
async fn update_replaces_depends_on_wholesale(pool: PgPool) -> sqlx::Result<()> {
    let mut with_deps = input();
    with_deps.name = "edit-deps".to_owned();
    with_deps.depends_on = vec!["pl-old".to_owned()];
    let created = pipelines::create_pipeline(&pool, &with_deps, None)
        .await
        .expect("create should succeed");
    assert_eq!(created.depends_on, vec!["pl-old"]);

    let updated = pipelines::update_pipeline(
        &pool,
        &created.id,
        &pipelines::UpdatePipelineInput {
            published: None,
            on_column_change: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            run_as: pipelines::RunAsChange::Keep,
            depends_on: Some(vec!["pl-new-1".to_owned(), "pl-new-2".to_owned()]),
            connector_id: pipelines::ConnectorChange::Keep,
            ..pipelines::UpdatePipelineInput {
                published: None,
                on_column_change: None,
                incremental_strategy: "append".to_owned(),
                partition_granularity: "day".to_owned(),
                lookback_hours: 0,
                inputs: Vec::new(),
                steps: Vec::new(),
                run_as: pipelines::RunAsChange::Keep,
                kind: input().kind,
                source_zone: input().source_zone,
                source_table: input().source_table,
                incremental_column: None,
                transforms: Vec::new(),
                fbic_enabled: false,
                target_zone: input().target_zone,
                target_table: input().target_table,
                schedule: input().schedule,
                owner: None,
                description: None,
                max_retries: None,
                depends_on: None,
                connector_id: pipelines::ConnectorChange::Keep,
            }
        },
        None,
    )
    .await
    .expect("update should succeed")
    .expect("pipeline should exist");
    assert_eq!(updated.depends_on, vec!["pl-new-1", "pl-new-2"]);
    Ok(())
}

/// `depends_on` defaults to an empty list when the input omits it — the
/// migration's `DEFAULT '{}'` plus the `Vec<String>` default. This is the
/// regression guard for a freshly authored pipeline that the UI hasn't yet
/// edited.
#[sqlx::test(migrations = "../../migrations")]
async fn depends_on_defaults_to_empty_when_unset(pool: PgPool) -> sqlx::Result<()> {
    let empty_deps = CreatePipelineInput {
        published: Vec::new(),
        on_column_change: "replace".to_owned(),
        incremental_strategy: "append".to_owned(),
        partition_granularity: "day".to_owned(),
        lookback_hours: 0,
        inputs: Vec::new(),
        steps: Vec::new(),
        depends_on: vec![],
        ..input()
    };
    let created = pipelines::create_pipeline(&pool, &empty_deps, None)
        .await
        .expect("create should succeed");
    assert!(
        created.depends_on.is_empty(),
        "a pipeline created without depends_on must read back as []"
    );
    Ok(())
}

/// `get_definition` on an id with no matching row returns `Ok(None)`, not
/// an error — same "unknown id" shape `get_pipeline` already uses.
#[sqlx::test(migrations = "../../migrations")]
async fn get_definition_none_for_unknown_id(pool: PgPool) -> sqlx::Result<()> {
    let definition = pipelines::get_definition(&pool, "pl-does-not-exist")
        .await
        .expect("get_definition should succeed even for an unknown id");
    assert!(definition.is_none());
    Ok(())
}

// ── WS4 item D4: `set_status`, now explicitly defense-in-depth only ────

/// `set_status`'s own validation is entirely the `pipeline_definition_
/// status_check` CHECK constraint — a status outside the fixed vocabulary
/// still fails here, exactly as before this task. `POST
/// /api/pipelines/{id}/status`'s REAL validation is
/// `routes::pipelines::ALLOWED_TRANSITIONS`, checked before this function
/// is ever called (see `set_status`'s own doc comment).
#[sqlx::test(migrations = "../../migrations")]
async fn set_status_rejects_a_status_outside_the_check_constraint(
    pool: PgPool,
) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create_pipeline should succeed");

    let result = pipelines::set_status(&pool, &created.id, "not_a_real_status").await;
    assert!(
        matches!(result, Err(lakehouse_store::StoreError::Database(_))),
        "expected StoreError::Database from the CHECK constraint, got {result:?}"
    );
    Ok(())
}

/// `set_status` itself still moves a `"draft"` pipeline to `"ready"` when
/// asked — the function's own behavior is unchanged by this task, only its
/// role (defense in depth, not the route's real gate) is.
#[sqlx::test(migrations = "../../migrations")]
async fn set_status_moves_a_draft_pipeline_to_ready(pool: PgPool) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create_pipeline should succeed");
    assert_eq!(created.status, "draft");

    let updated = pipelines::set_status(&pool, &created.id, "ready")
        .await
        .expect("set_status should succeed")
        .expect("pipeline should exist");
    assert_eq!(updated.status, "ready");
    Ok(())
}

// ── Tenant-scoped list: tenant isolation ────────────────────────────────

/// Minimal valid input for [`create_tenant`], varying only `slug` (unique).
fn tenant_input(slug: &str) -> CreateTenantInput {
    CreateTenantInput {
        name: slug.to_owned(),
        slug: slug.to_owned(),
        plan: "starter".to_owned(),
        residency: "in-region".to_owned(),
    }
}

/// A named [`CreatePipelineInput`], varying only `name` (the table's
/// unique natural key) so each test can create more than one pipeline
/// without a name collision.
fn named_input(name: &str) -> CreatePipelineInput {
    CreatePipelineInput {
        published: Vec::new(),
        on_column_change: "replace".to_owned(),
        incremental_strategy: "append".to_owned(),
        partition_granularity: "day".to_owned(),
        lookback_hours: 0,
        inputs: Vec::new(),
        steps: Vec::new(),
        name: name.to_owned(),
        ..input()
    }
}

/// Assign a pipeline to a tenant. Written before
/// `assign_tenant` (this module's own store function for that write)
/// existed — a
/// direct, bound `UPDATE` is the only way this test can set up a
/// tenant-scoped fixture today, matching `0042_tenant_provisioning.sql`'s
/// own column exactly (nullable `pipeline_definition.tenant_id`).
async fn set_pipeline_tenant(pool: &PgPool, pipeline_id: &str, tenant_id: Uuid) {
    sqlx::query("UPDATE pipeline_definition SET tenant_id = $1 WHERE id = $2")
        .bind(tenant_id)
        .bind(pipeline_id)
        .execute(pool)
        .await
        .unwrap();
}

/// Written and run BEFORE `PipelineFilter`
/// existed, as a failing test first. The real failure this produced
/// (`PipelineFilter` stripped, `list_pipelines` reverted to its
/// one-arg signature):
///
/// ```text
/// error[E0433]: failed to resolve: could not find `PipelineFilter` in `pipelines`
/// error[E0061]: this function takes 1 argument but 2 arguments were supplied
/// ```
///
/// Tenant isolation requires asserting a specific second tenant's row
/// ABSENT, never merely "the list is shorter" or "non-empty."
#[sqlx::test(migrations = "../../migrations")]
async fn list_pipelines_filtered_by_tenant_excludes_another_tenants_row(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = create_tenant(&pool, &tenant_input("tenant-a-pipelines"))
        .await
        .unwrap();
    let tenant_b = create_tenant(&pool, &tenant_input("tenant-b-pipelines"))
        .await
        .unwrap();
    let tenant_a_id: Uuid = tenant_a.id.parse().unwrap();
    let tenant_b_id: Uuid = tenant_b.id.parse().unwrap();

    let pl_a = pipelines::create_pipeline(&pool, &named_input("pl-a-isolation"), None)
        .await
        .unwrap();
    let pl_b = pipelines::create_pipeline(&pool, &named_input("pl-b-isolation"), None)
        .await
        .unwrap();
    set_pipeline_tenant(&pool, &pl_a.id, tenant_a_id).await;
    set_pipeline_tenant(&pool, &pl_b.id, tenant_b_id).await;

    let rows = pipelines::list_pipelines(
        &pool,
        &PipelineFilter {
            tenant_id: Some(tenant_a_id),
            all_tenants: false,
        },
    )
    .await
    .unwrap();
    assert!(
        rows.iter().any(|r| r.id == pl_a.id),
        "tenant-a's own pipeline must be present"
    );
    assert!(
        !rows.iter().any(|r| r.id == pl_b.id),
        "tenant-b's pipeline must be absent, not merely unlisted-first"
    );
    Ok(())
}

/// A pipeline created WITH a tenant is listed for that tenant straight
/// away — no separate assignment step. Before `CreatePipelineInput` carried
/// `tenant_id`, every console-created pipeline was stored unassigned and so
/// never appeared in its creator's list.
#[sqlx::test(migrations = "../../migrations")]
async fn create_pipeline_with_a_tenant_is_listed_for_it(pool: PgPool) -> sqlx::Result<()> {
    let tenant = create_tenant(&pool, &tenant_input("tenant-created-pipeline"))
        .await
        .unwrap();
    let tenant_id: Uuid = tenant.id.parse().unwrap();

    let created = pipelines::create_pipeline(
        &pool,
        &CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            tenant_id: Some(tenant_id),
            ..named_input("pl-created-with-tenant")
        },
        None,
    )
    .await
    .unwrap();

    let rows = pipelines::list_pipelines(
        &pool,
        &PipelineFilter {
            tenant_id: Some(tenant_id),
            all_tenants: false,
        },
    )
    .await
    .unwrap();
    assert!(rows.iter().any(|r| r.id == created.id));
    Ok(())
}

/// Fail closed: a pipeline whose `tenant_id` column is `NULL` (unassigned
/// — every pipeline created before it is assigned a tenant, per
/// `0042_tenant_provisioning.sql`'s own header comment) must never appear
/// in ANY tenant-scoped list.
#[sqlx::test(migrations = "../../migrations")]
async fn list_pipelines_with_a_null_tenant_id_is_invisible_once_scoped(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_a = create_tenant(&pool, &tenant_input("tenant-a-null-pipeline"))
        .await
        .unwrap();
    let tenant_a_id: Uuid = tenant_a.id.parse().unwrap();

    // Freshly created via `create_pipeline`, never assigned a tenant —
    // `tenant_id` stays the column's default, `NULL`.
    pipelines::create_pipeline(&pool, &named_input("pl-unassigned"), None)
        .await
        .unwrap();

    let rows = pipelines::list_pipelines(
        &pool,
        &PipelineFilter {
            tenant_id: Some(tenant_a_id),
            all_tenants: false,
        },
    )
    .await
    .unwrap();
    assert!(
        rows.is_empty(),
        "a pipeline with tenant_id NULL must not leak into any tenant's scoped list"
    );
    Ok(())
}

/// A `PipelineFilter { tenant_id: None }` matches nothing — the
/// `IS NOT NULL AND` guard's whole reason for existing (see
/// `PipelineFilter`'s doc comment): the store function is fail-closed on
/// its own terms, independent of whether its one HTTP caller always
/// resolves a real tenant first.
#[sqlx::test(migrations = "../../migrations")]
async fn list_pipelines_with_no_tenant_filter_matches_nothing(pool: PgPool) -> sqlx::Result<()> {
    pipelines::create_pipeline(&pool, &named_input("pl-no-filter"), None)
        .await
        .unwrap();

    let rows = pipelines::list_pipelines(&pool, &PipelineFilter::default())
        .await
        .unwrap();
    assert!(
        rows.is_empty(),
        "PipelineFilter::default() (tenant_id: None) must match zero rows, not every row"
    );
    Ok(())
}

/// A pipeline created with the creator's tenant is on that tenant's list
/// straight away: before `tenant_id` was set at creation every
/// console-created pipeline was unassigned and invisible to every list.
#[sqlx::test(migrations = "../../migrations")]
async fn a_pipeline_created_with_a_tenant_is_on_that_tenants_list(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant = create_tenant(&pool, &tenant_input("tenant-create-assign"))
        .await
        .unwrap();
    let tenant_id: Uuid = tenant.id.parse().unwrap();
    let created = pipelines::create_pipeline(
        &pool,
        &CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            tenant_id: Some(tenant_id),
            ..named_input("assigned at creation")
        },
        None,
    )
    .await
    .unwrap();
    let listed = pipelines::list_pipelines(
        &pool,
        &PipelineFilter {
            tenant_id: Some(tenant_id),
            all_tenants: false,
        },
    )
    .await
    .unwrap();
    assert!(listed.iter().any(|p| p.id == created.id));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn update_replaces_the_definition_and_keeps_the_status(pool: PgPool) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &named_input("to be edited"), None)
        .await
        .unwrap();
    pipelines::set_status(&pool, &created.id, "ready")
        .await
        .unwrap();
    let updated = pipelines::update_pipeline(
        &pool,
        &created.id,
        &pipelines::UpdatePipelineInput {
            published: None,
            on_column_change: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            run_as: pipelines::RunAsChange::Keep,
            kind: "batch".to_owned(),
            source_zone: "silver".to_owned(),
            source_table: "events".to_owned(),
            incremental_column: None,
            transforms: vec!["dedupe(id)".to_owned()],
            fbic_enabled: false,
            target_zone: "gold".to_owned(),
            target_table: "events_clean".to_owned(),
            schedule: "0 2 * * *".to_owned(),
            owner: None,
            description: Some("edited".to_owned()),
            max_retries: None,
            depends_on: None,
            connector_id: pipelines::ConnectorChange::Keep,
        },
        None,
    )
    .await
    .unwrap()
    .expect("the pipeline exists");
    assert_eq!(updated.status, "ready");
    assert_eq!(updated.source, "silver.events");
    assert_eq!(
        updated.owner, created.owner,
        "an absent owner leaves it unchanged"
    );
    let def = pipelines::get_definition(&pool, &created.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(def.transforms, vec!["dedupe(id)".to_owned()]);
    assert_eq!(def.incremental_column, None);

    let missing = pipelines::update_pipeline(
        &pool,
        "pl-missing",
        &pipelines::UpdatePipelineInput {
            published: None,
            on_column_change: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            run_as: pipelines::RunAsChange::Keep,
            kind: "batch".to_owned(),
            source_zone: "a".to_owned(),
            source_table: "b".to_owned(),
            incremental_column: None,
            transforms: Vec::new(),
            fbic_enabled: false,
            target_zone: "c".to_owned(),
            target_table: "d".to_owned(),
            schedule: "manual".to_owned(),
            owner: None,
            description: None,
            max_retries: None,
            depends_on: None,
            connector_id: pipelines::ConnectorChange::Keep,
        },
        None,
    )
    .await
    .unwrap();
    assert!(missing.is_none());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn delete_removes_the_row_once(pool: PgPool) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &named_input("to be deleted"), None)
        .await
        .unwrap();
    assert!(
        pipelines::delete_pipeline(&pool, &created.id, None)
            .await
            .unwrap()
    );
    assert!(
        !pipelines::delete_pipeline(&pool, &created.id, None)
            .await
            .unwrap()
    );
    assert!(
        pipelines::get_pipeline(&pool, &created.id)
            .await
            .unwrap()
            .is_none()
    );
    Ok(())
}

// ── Plan 1c (R2, day-1): `pipeline_definition.max_retries` ─────────────
//
// Migration `0051_pipeline_max_retries.sql` adds the column with default
// 2 and a CHECK (max_retries BETWEEN 0 AND 5). Every authored pipeline
// carries one; the route layer rejects out-of-range values with 400
// before they reach the store, and `RunnablePipeline` exposes it for
// `authored_factory._op_for_pipeline` to consume.

/// A freshly authored pipeline reads `max_retries = 2` (the migration's
/// `DEFAULT 2`), matching the single source of truth in
/// `dagster/dispar_orchestrate/op_metadata.py::DEFAULT_RETRY_POLICY`.
/// Without `max_retries` on `CreatePipelineInput` the route's `None`
/// resolves to this default on insert.
#[sqlx::test(migrations = "../../migrations")]
async fn create_pipeline_defaults_max_retries_to_two(pool: PgPool) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .unwrap();
    assert_eq!(
        created.max_retries, 2,
        "absent max_retries on insert must fall back to the column default"
    );
    Ok(())
}

/// The store round-trips every boundary value the route layer accepts:
/// 0 (no retries) and 5 (the max the CHECK constraint allows).
#[sqlx::test(migrations = "../../migrations")]
async fn create_pipeline_persists_max_retries_zero_and_five(pool: PgPool) -> sqlx::Result<()> {
    let zero = pipelines::create_pipeline(
        &pool,
        &CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            max_retries: Some(0),
            ..named_input("zero retries")
        },
        None,
    )
    .await
    .unwrap();
    assert_eq!(zero.max_retries, 0);
    let five = pipelines::create_pipeline(
        &pool,
        &CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            max_retries: Some(5),
            ..named_input("five retries")
        },
        None,
    )
    .await
    .unwrap();
    assert_eq!(five.max_retries, 5);
    let reread = pipelines::get_pipeline(&pool, &five.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reread.max_retries, 5);
    Ok(())
}

/// Out-of-range values still hit the CHECK constraint, exactly as
/// `set_status`'s CHECK does for `status`. The route layer catches the
/// common case with a 400 first; this proves the database is defense in
/// depth, not the primary safety boundary (same posture as
/// [`set_status_rejects_a_status_outside_the_check_constraint`]).
#[sqlx::test(migrations = "../../migrations")]
async fn create_pipeline_rejects_max_retries_outside_zero_to_five(
    pool: PgPool,
) -> sqlx::Result<()> {
    let result = pipelines::create_pipeline(
        &pool,
        &CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            max_retries: Some(6),
            ..named_input("out of range")
        },
        None,
    )
    .await;
    assert!(
        matches!(result, Err(lakehouse_store::StoreError::Database(_))),
        "expected StoreError::Database from the CHECK constraint, got {result:?}"
    );
    Ok(())
}

/// `update_pipeline` without `max_retries` in `UpdatePipelineInput`
/// leaves the stored value alone — an absent field is "unchanged", not
/// "set to the default". `Some(n)` overwrites.
#[sqlx::test(migrations = "../../migrations")]
async fn update_pipeline_keeps_max_retries_when_absent_and_overwrites_when_present(
    pool: PgPool,
) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(
        &pool,
        &CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            max_retries: Some(4),
            ..named_input("editable retries")
        },
        None,
    )
    .await
    .unwrap();
    assert_eq!(created.max_retries, 4);

    // An update that doesn't touch max_retries keeps the stored value.
    let mut update = pipelines::UpdatePipelineInput {
        published: None,
        on_column_change: None,
        incremental_strategy: "append".to_owned(),
        partition_granularity: "day".to_owned(),
        lookback_hours: 0,
        inputs: Vec::new(),
        steps: Vec::new(),
        run_as: pipelines::RunAsChange::Keep,
        max_retries: None,
        ..update_input_for(&created)
    };
    let edited = pipelines::update_pipeline(&pool, &created.id, &update, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        edited.max_retries, 4,
        "absent max_retries on update must leave the stored value alone"
    );

    // A present max_retries overwrites the stored value.
    update.max_retries = Some(1);
    let edited = pipelines::update_pipeline(&pool, &created.id, &update, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(edited.max_retries, 1);
    Ok(())
}

/// `list_runnable_pipelines` exposes `max_retries` on every row it
/// returns — the orchestrator factory reads it from this list, so a
/// missing field would force the orchestrator to invent one.
#[sqlx::test(migrations = "../../migrations")]
async fn runnable_pipelines_carry_their_max_retries(pool: PgPool) -> sqlx::Result<()> {
    let ready = pipelines::create_pipeline(
        &pool,
        &CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            max_retries: Some(3),
            ..named_input("ready with 3")
        },
        None,
    )
    .await
    .unwrap();
    pipelines::set_status(&pool, &ready.id, "ready")
        .await
        .unwrap();

    let runnable = pipelines::list_runnable_pipelines(&pool)
        .await
        .unwrap()
        .pipelines;
    let one = runnable.iter().find(|p| p.id == ready.id).unwrap();
    assert_eq!(one.definition.max_retries, 3);
    Ok(())
}

fn update_input_for(p: &pipelines::Pipeline) -> pipelines::UpdatePipelineInput {
    // The minimal legal UpdatePipelineInput for an existing pipeline.
    // This is a fixture helper, not a route: the test feeds its own
    // values into `max_retries`, not derived from `p` (the UpdateInput
    // has no name field, and the other defaults below match the
    // `update_replaces_the_definition_and_keeps_the_status` test's own
    // choices, so an absent `max_retries` over the same row stays a
    // single-field change).
    let _ = p; // helper shape only
    pipelines::UpdatePipelineInput {
        published: None,
        on_column_change: None,
        incremental_strategy: "append".to_owned(),
        partition_granularity: "day".to_owned(),
        lookback_hours: 0,
        inputs: Vec::new(),
        steps: Vec::new(),
        run_as: pipelines::RunAsChange::Keep,
        kind: "batch".to_owned(),
        source_zone: "a".to_owned(),
        source_table: "b".to_owned(),
        incremental_column: None,
        transforms: Vec::new(),
        fbic_enabled: false,
        target_zone: "c".to_owned(),
        target_table: "d".to_owned(),
        schedule: "manual".to_owned(),
        owner: None,
        description: None,
        max_retries: None,
        // PR #57 review F1.8: `None` keeps the stored chain (the
        // `COALESCE` write in `update_pipeline_with_event`); `Some(vec)`
        // replaces it. Test fixtures that don't care about the chain
        // pass `None` — the field is "unchanged" — to mirror the
        // console's save-without-`dependsOn` shape.
        depends_on: None,
        connector_id: pipelines::ConnectorChange::Keep,
    }
}

/// Only `ready` and `paused` pipelines are runnable, across every tenant,
/// each with its full definition.
#[sqlx::test(migrations = "../../migrations")]
async fn runnable_lists_ready_and_paused_pipelines_with_their_definitions(
    pool: PgPool,
) -> sqlx::Result<()> {
    let draft = pipelines::create_pipeline(&pool, &named_input("still a draft"), None)
        .await
        .unwrap();
    let ready = pipelines::create_pipeline(&pool, &named_input("ready one"), None)
        .await
        .unwrap();
    let paused = pipelines::create_pipeline(&pool, &named_input("paused one"), None)
        .await
        .unwrap();
    pipelines::set_status(&pool, &ready.id, "ready")
        .await
        .unwrap();
    pipelines::set_status(&pool, &paused.id, "paused")
        .await
        .unwrap();

    let runnable = pipelines::list_runnable_pipelines(&pool)
        .await
        .unwrap()
        .pipelines;
    let ids: Vec<&str> = runnable.iter().map(|p| p.id.as_str()).collect();
    assert!(ids.contains(&ready.id.as_str()));
    assert!(ids.contains(&paused.id.as_str()));
    assert!(!ids.contains(&draft.id.as_str()));
    let one = runnable.iter().find(|p| p.id == ready.id).unwrap();
    assert_eq!(one.definition.source_table, "orders");
    assert_eq!(one.definition.transforms.len(), 2);
    Ok(())
}

// ── Pipeline-run event dedupe (plan 1e) ─────────────────────────────────

/// A first call inserts and returns `true`; a second call for the same
/// `(run_id, kind)` is a no-op and returns `false` — the sensor-retry /
/// double-delivery guard the route depends on. The plan's mutation check
/// proves this test fails when the dedupe is bypassed.
#[sqlx::test(migrations = "../../migrations")]
async fn record_pipeline_run_event_inserts_once_then_dedupes(pool: PgPool) -> sqlx::Result<()> {
    assert!(
        pipelines::record_pipeline_run_event(&pool, "run-1", "pl-x", "failure")
            .await
            .expect("first insert should succeed"),
        "the first call for a (run_id, kind) pair must report a row was inserted"
    );
    assert!(
        !pipelines::record_pipeline_run_event(&pool, "run-1", "pl-x", "failure")
            .await
            .expect("second insert should succeed at the SQL level"),
        "the second call for the same (run_id, kind) must be a no-op (the dedupe the route depends on)"
    );
    Ok(())
}

/// Distinct `kind`s for the same `run_id` are independent rows — a single
/// run may be slow AND late, recorded twice without colliding.
#[sqlx::test(migrations = "../../migrations")]
async fn record_pipeline_run_event_distinct_kinds_for_one_run_do_not_collide(
    pool: PgPool,
) -> sqlx::Result<()> {
    assert!(
        pipelines::record_pipeline_run_event(&pool, "run-2", "pl-x", "failure")
            .await
            .unwrap()
    );
    assert!(
        pipelines::record_pipeline_run_event(&pool, "run-2", "pl-x", "slow")
            .await
            .unwrap(),
        "the same run_id with a different kind must insert a new row"
    );
    Ok(())
}

/// `all_tenants` (a tenantless Platform Admin) lists every row, including
/// an unassigned one and one in some tenant; without it the admin saw no
/// authored pipeline on the list at all.
#[sqlx::test(migrations = "../../migrations")]
async fn list_pipelines_for_all_tenants_includes_unassigned_and_tenanted_rows(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant = create_tenant(&pool, &tenant_input("tenant-all-tenants"))
        .await
        .unwrap();
    let tenant_id: Uuid = tenant.id.parse().unwrap();
    let unassigned =
        pipelines::create_pipeline(&pool, &named_input("all-tenants-unassigned"), None)
            .await
            .unwrap();
    let tenanted = pipelines::create_pipeline(
        &pool,
        &CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            tenant_id: Some(tenant_id),
            ..named_input("all-tenants-tenanted")
        },
        None,
    )
    .await
    .unwrap();

    let rows = pipelines::list_pipelines(
        &pool,
        &PipelineFilter {
            tenant_id: None,
            all_tenants: true,
        },
    )
    .await
    .unwrap();
    let ids: Vec<&str> = rows.iter().map(|p| p.id.as_str()).collect();
    assert!(ids.contains(&unassigned.id.as_str()));
    assert!(ids.contains(&tenanted.id.as_str()));
    Ok(())
}

// ── Pipeline SLA CRUD (plan 1f, migration `0050_pipeline_sla.sql`) ──────

/// Reading a pipeline with no SLA returns `None`, not an empty struct.
/// This is the contract `routes::pipelines::get_sla` relies on to decide
/// between `200 {}` and `404`.
#[sqlx::test(migrations = "../../migrations")]
async fn get_pipeline_sla_is_none_when_no_row_exists(pool: PgPool) -> sqlx::Result<()> {
    let got = pipelines::get_pipeline_sla(&pool, "pl-never-set")
        .await
        .unwrap();
    assert!(
        got.is_none(),
        "an unset SLA must read as None, not Some(empty)"
    );
    Ok(())
}

/// Upserting twice updates the row in place rather than appending, and
/// `updated_at` moves forward. The PUT route calls this idempotently, so
/// the audit trail records who set what last.
#[sqlx::test(migrations = "../../migrations")]
async fn upsert_pipeline_sla_round_trips_and_updates_in_place(pool: PgPool) -> sqlx::Result<()> {
    let actor = Uuid::new_v4();

    let first = pipelines::upsert_pipeline_sla(&pool, "pl-x", Some(600), Some(3_600), actor)
        .await
        .expect("first upsert should succeed");
    assert_eq!(first.pipeline_id, "pl-x");
    assert_eq!(first.max_duration_seconds, Some(600));
    assert_eq!(first.late_after_seconds, Some(3_600));
    assert_eq!(first.updated_by, actor);

    let second = pipelines::upsert_pipeline_sla(&pool, "pl-x", Some(1_200), None, actor)
        .await
        .expect("second upsert should succeed");
    assert_eq!(second.max_duration_seconds, Some(1_200));
    assert_eq!(
        second.late_after_seconds, None,
        "passing None for late_after_seconds must clear the column"
    );

    let got = pipelines::get_pipeline_sla(&pool, "pl-x")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.max_duration_seconds, Some(1_200));
    assert_eq!(got.late_after_seconds, None);
    Ok(())
}

/// The CHECK constraints on `0050_pipeline_sla.sql` reject a zero
/// threshold at the database, not just at the route. A SQL-level test
/// pin guarantees that the constraint does not get dropped in a future
/// migration — the route-level guard is defense in depth, not the only
/// guarantee. We do not assert on the constraint name in the error
/// message: `StoreError::Database` deliberately classifies the upstream
/// text away (AGENTS.md rule 4), so the only honest check is "this
/// operation failed at all."
#[sqlx::test(migrations = "../../migrations")]
async fn upsert_pipeline_sla_rejects_zero_thresholds_at_the_check_constraint(
    pool: PgPool,
) -> sqlx::Result<()> {
    let actor = Uuid::new_v4();
    let result = pipelines::upsert_pipeline_sla(&pool, "pl-zero", Some(0), None, actor).await;
    assert!(
        result.is_err(),
        "a zero max_duration_seconds must fail the CHECK constraint"
    );
    Ok(())
}

// ── R4 plan 2b: `pipeline_definition_version` (migration `0053`) ────────
//
// Every `create`/`update`/`delete` writes exactly one version row inside
// the same transaction as the write; a forced write failure writes none.
// The list/get functions expose that history without the snapshot in the
// list shape (so a future UI can render a diff view against the get-shape
// payloads) and with the snapshot in the get shape (so the restore
// endpoint can rebuild an `UpdatePipelineInput` from it).

/// `create_pipeline` writes exactly one version row inside the same
/// transaction. `version` starts at 1 and `event` is `"created"`. This
/// is the regression that proves the new transactional store path is in
/// effect, not the prior single-statement INSERT.
#[sqlx::test(migrations = "../../migrations")]
async fn create_pipeline_writes_one_created_version_in_the_same_transaction(
    pool: PgPool,
) -> sqlx::Result<()> {
    let _actor = Uuid::new_v4();
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create should succeed");
    // Capture the created snapshot before the update overwrites the
    // editable fields. The restore will write these same values back.
    let created_snapshot = pipelines::get_definition_version(&pool, &created.id, 1)
        .await
        .unwrap()
        .unwrap();

    // Update: writes a v=2 row whose snapshot carries the new values.
    pipelines::update_pipeline(
        &pool,
        &created.id,
        &UpdatePipelineInput {
            published: None,
            on_column_change: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            run_as: pipelines::RunAsChange::Keep,
            kind: "batch".to_owned(),
            source_zone: "silver".to_owned(),
            source_table: "events".to_owned(),
            incremental_column: None,
            transforms: vec!["dedupe(id)".to_owned()],
            fbic_enabled: false,
            target_zone: "gold".to_owned(),
            target_table: "events_clean".to_owned(),
            schedule: "0 2 * * *".to_owned(),
            owner: None,
            description: Some("edited".to_owned()),
            max_retries: Some(4),
            depends_on: None,
            connector_id: pipelines::ConnectorChange::Keep,
        },
        None,
    )
    .await
    .expect("update should succeed");

    // Restore: rewrite the original create values via `restore_pipeline`,
    // which records the new version row with `event = "restored"` so the
    // governance trail distinguishes "replayed a stored snapshot" from
    // a plain update. This mirrors what `restore_version` does at the
    // API seam.
    pipelines::restore_pipeline(
        &pool,
        &created.id,
        &UpdatePipelineInput {
            published: None,
            on_column_change: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            run_as: pipelines::RunAsChange::Keep,
            kind: created_snapshot.kind.clone(),
            source_zone: created_snapshot.source_zone.clone(),
            source_table: created_snapshot.source_table.clone(),
            incremental_column: created_snapshot.incremental_column.clone(),
            transforms: created_snapshot.transforms.clone(),
            fbic_enabled: created_snapshot.fbic_enabled,
            target_zone: created_snapshot.target_zone.clone(),
            target_table: created_snapshot.target_table.clone(),
            schedule: created_snapshot.schedule.clone(),
            owner: Some(created_snapshot.owner.clone()),
            description: created_snapshot.description.clone(),
            max_retries: Some(created_snapshot.max_retries),
            depends_on: Some(created_snapshot.depends_on.clone()),
            connector_id: pipelines::ConnectorChange::Keep,
        },
        None,
        1,
    )
    .await
    .expect("restore via restore_pipeline should succeed");

    let after_def = pipelines::get_definition(&pool, &created.id)
        .await
        .unwrap()
        .expect("definition exists after restore");
    // `AuthoredDefinition` does not surface every field the snapshot
    // carries (it omits `kind`, `schedule`, `owner`, `description`); we
    // assert only what it does expose matches the snapshot.
    assert_eq!(after_def.source_zone, created_snapshot.source_zone);
    assert_eq!(after_def.source_table, created_snapshot.source_table);
    assert_eq!(after_def.target_zone, created_snapshot.target_zone);
    assert_eq!(after_def.target_table, created_snapshot.target_table);
    assert_eq!(after_def.transforms, created_snapshot.transforms);
    assert_eq!(after_def.fbic_enabled, created_snapshot.fbic_enabled);
    assert_eq!(
        after_def.incremental_column,
        created_snapshot.incremental_column
    );
    assert_eq!(after_def.max_retries, created_snapshot.max_retries);

    // Three rows total: created (v=1), updated (v=2), restored via
    // `restore_pipeline` (v=3). Newest-first: indices 0/1/2 are v=3/2/1.
    let versions = pipelines::list_definition_versions(&pool, &created.id)
        .await
        .unwrap();
    assert_eq!(versions.len(), 3);
    assert_eq!(
        versions[0].event, "restored",
        "the restore call must record event='restored' so the trail is honest"
    );
    assert_eq!(
        versions[1].event, "updated",
        "the edit between create and restore is event='updated'"
    );
    assert_eq!(
        versions[2].event, "created",
        "the original create is event=created"
    );
    Ok(())
}

/// BLD-30 (QA `LH-BLD-15-04` finding 2): a `restored` version row names the
/// version it replayed, and no other event does.
///
/// Before migration `0169` the history said only "restored", so v3, v4 and
/// v5 of a QA pipeline could not be told apart without opening each
/// snapshot. The value is read back through the list API's own shape
/// (`restoredFromVersion`), both from the typed row and from its JSON, so
/// the metadata the console lists is the recorded fact.
#[sqlx::test(migrations = "../../migrations")]
async fn restore_pipeline_records_the_version_it_restored_from(pool: PgPool) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create should succeed");
    pipelines::update_pipeline(
        &pool,
        &created.id,
        &UpdatePipelineInput {
            published: None,
            on_column_change: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            run_as: pipelines::RunAsChange::Keep,
            kind: "batch".to_owned(),
            source_zone: "silver".to_owned(),
            source_table: "events".to_owned(),
            incremental_column: None,
            transforms: vec!["dedupe(id)".to_owned()],
            fbic_enabled: false,
            target_zone: "gold".to_owned(),
            target_table: "events_clean".to_owned(),
            schedule: "0 2 * * *".to_owned(),
            owner: None,
            description: Some("edited".to_owned()),
            max_retries: Some(4),
            depends_on: None,
            connector_id: pipelines::ConnectorChange::Keep,
        },
        None,
    )
    .await
    .expect("update should succeed");

    let snap = pipelines::get_definition_version(&pool, &created.id, 1)
        .await
        .unwrap()
        .expect("v=1 exists");
    pipelines::restore_pipeline(
        &pool,
        &created.id,
        &UpdatePipelineInput {
            published: None,
            on_column_change: None,
            incremental_strategy: snap.incremental_strategy.clone(),
            partition_granularity: snap.partition_granularity.clone(),
            lookback_hours: snap.lookback_hours,
            inputs: Vec::new(),
            steps: Vec::new(),
            run_as: pipelines::RunAsChange::Keep,
            kind: snap.kind,
            source_zone: snap.source_zone,
            source_table: snap.source_table,
            incremental_column: snap.incremental_column,
            transforms: snap.transforms,
            fbic_enabled: snap.fbic_enabled,
            target_zone: snap.target_zone,
            target_table: snap.target_table,
            schedule: snap.schedule,
            owner: Some(snap.owner),
            description: snap.description,
            max_retries: Some(snap.max_retries),
            depends_on: Some(snap.depends_on),
            connector_id: pipelines::ConnectorChange::Keep,
        },
        None,
        1,
    )
    .await
    .expect("restore should succeed");

    let versions = pipelines::list_definition_versions(&pool, &created.id)
        .await
        .unwrap();
    assert_eq!(versions.len(), 3);
    assert_eq!(versions[0].event, "restored");
    assert_eq!(
        versions[0].restored_from_version,
        Some(1),
        "the restored row must name the version it replayed"
    );
    assert_eq!(
        versions[1].restored_from_version, None,
        "an updated row has no source version"
    );
    assert_eq!(
        versions[2].restored_from_version, None,
        "a created row has no source version"
    );

    let json = serde_json::to_value(&versions).unwrap();
    assert_eq!(
        json[0]["restoredFromVersion"], 1,
        "the list API's camelCase shape must carry the source version: {json}"
    );
    assert!(
        json[1]["restoredFromVersion"].is_null(),
        "a row without a source version is an honest null, not a guess: {json}"
    );
    Ok(())
}

/// `restore_pipeline` writes exactly one new `pipeline_definition_version`
/// row whose `event` is `"restored"` — the governance trail must
/// distinguish "replayed a stored snapshot" from a plain "updated" edit
/// (Plan R4 2b design bullet 3). Counting versions before/after pins
/// the same-transaction guarantee: a restore writes one row, not two,
/// and not zero (an interrupted tx would have rolled the row back).
#[sqlx::test(migrations = "../../migrations")]
async fn restore_pipeline_writes_exactly_one_restored_version(pool: PgPool) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create should succeed");
    pipelines::update_pipeline(
        &pool,
        &created.id,
        &UpdatePipelineInput {
            published: None,
            on_column_change: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            run_as: pipelines::RunAsChange::Keep,
            kind: "batch".to_owned(),
            source_zone: "silver".to_owned(),
            source_table: "events".to_owned(),
            incremental_column: None,
            transforms: vec!["dedupe(id)".to_owned()],
            fbic_enabled: false,
            target_zone: "gold".to_owned(),
            target_table: "events_clean".to_owned(),
            schedule: "0 2 * * *".to_owned(),
            owner: None,
            description: Some("edited".to_owned()),
            max_retries: Some(4),
            depends_on: None,
            connector_id: pipelines::ConnectorChange::Keep,
        },
        None,
    )
    .await
    .expect("update should succeed");
    // Two rows before the restore: created + updated.
    let pre = pipelines::list_definition_versions(&pool, &created.id)
        .await
        .unwrap();
    assert_eq!(pre.len(), 2);
    assert_eq!(pre[0].event, "updated");
    assert_eq!(pre[1].event, "created");

    // Rebuild the editable shape from the original `created` snapshot,
    // the same way `restore_version` does at the route seam.
    let snap = pipelines::get_definition_version(&pool, &created.id, 1)
        .await
        .unwrap()
        .unwrap();
    let restored = pipelines::restore_pipeline(
        &pool,
        &created.id,
        &UpdatePipelineInput {
            published: None,
            on_column_change: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            run_as: pipelines::RunAsChange::Keep,
            kind: snap.kind,
            source_zone: snap.source_zone,
            source_table: snap.source_table,
            incremental_column: snap.incremental_column,
            transforms: snap.transforms,
            fbic_enabled: snap.fbic_enabled,
            target_zone: snap.target_zone,
            target_table: snap.target_table,
            schedule: snap.schedule,
            owner: Some(snap.owner),
            description: snap.description,
            max_retries: Some(snap.max_retries),
            // PR #57 review F1.8: restore is an authoritative replay,
            // so the stored snapshot's chain always replaces the
            // current one. `Some(vec)` is what makes the `COALESCE`
            // write land the restored chain rather than the stored one
            // (which is what `None` would do).
            depends_on: Some(snap.depends_on.clone()),
            connector_id: pipelines::ConnectorChange::Keep,
        },
        None,
        1,
    )
    .await
    .expect("restore should succeed");
    assert!(
        restored.is_some(),
        "restore must return the post-write live row"
    );

    // Exactly one new version row was written: 2 → 3.
    let post = pipelines::list_definition_versions(&pool, &created.id)
        .await
        .unwrap();
    assert_eq!(
        post.len(),
        pre.len() + 1,
        "restore must write exactly one new version row"
    );
    // Newest-first: the just-written version is at index 0; the older
    // rows shift down by one and keep their events.
    assert_eq!(
        post[0].event, "restored",
        "a restore must record event='restored' so the trail is honest"
    );
    assert_eq!(post[1].event, "updated");
    assert_eq!(post[2].event, "created");
    Ok(())
}

/// `update_pipeline` writes exactly one version row with `event =
/// "updated"`. The snapshot must reflect the POST-write state of the row,
/// not the prior state — otherwise restore would replay a stale value.
/// `changed_by` is captured from the call site so audit can attribute the
/// write without a second round trip.
#[sqlx::test(migrations = "../../migrations")]
async fn update_pipeline_writes_one_updated_version_with_post_write_state(
    pool: PgPool,
) -> sqlx::Result<()> {
    let actor = Uuid::new_v4();
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create should succeed");
    pipelines::update_pipeline(
        &pool,
        &created.id,
        &UpdatePipelineInput {
            published: None,
            on_column_change: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            run_as: pipelines::RunAsChange::Keep,
            kind: "batch".to_owned(),
            source_zone: "silver".to_owned(),
            source_table: "events".to_owned(),
            incremental_column: Some("ts".to_owned()),
            transforms: vec!["dedupe(id)".to_owned()],
            fbic_enabled: true,
            target_zone: "gold".to_owned(),
            target_table: "events_clean".to_owned(),
            schedule: "0 2 * * *".to_owned(),
            owner: Some("data-eng".to_owned()),
            description: Some("edited".to_owned()),
            max_retries: Some(4),
            depends_on: None,
            connector_id: pipelines::ConnectorChange::Keep,
        },
        Some(actor),
    )
    .await
    .expect("update should succeed");

    // Newest first: [updated@2, created@1].
    let versions = pipelines::list_definition_versions(&pool, &created.id)
        .await
        .unwrap();
    assert_eq!(versions.len(), 2);
    assert_eq!(versions[0].event, "updated");
    assert_eq!(versions[1].event, "created");
    assert_eq!(versions[0].changed_by, Some(actor));
    // Snapshot must carry the post-write fields, not the prior ones.
    let snap = pipelines::get_definition_version(&pool, &created.id, 2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snap.source_zone, "silver");
    assert_eq!(snap.incremental_column, Some("ts".to_owned()));
    assert!(snap.fbic_enabled);
    assert_eq!(snap.owner, "data-eng");
    assert_eq!(snap.description.as_deref(), Some("edited"));
    Ok(())
}

/// `delete_pipeline` writes exactly one version row with `event =
/// "deleted"`. The snapshot is the PRE-delete state, so a future
/// "undelete" feature could replay it through `update_pipeline`.
#[sqlx::test(migrations = "../../migrations")]
async fn delete_pipeline_writes_one_deleted_version_with_pre_delete_state(
    pool: PgPool,
) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create should succeed");
    let pre = pipelines::get_definition(&pool, &created.id)
        .await
        .unwrap()
        .expect("definition exists before delete");
    assert!(
        pipelines::delete_pipeline(&pool, &created.id, None)
            .await
            .expect("delete should succeed")
    );

    let versions = pipelines::list_definition_versions(&pool, &created.id)
        .await
        .unwrap();
    assert_eq!(versions.len(), 2);
    assert_eq!(versions[0].event, "deleted");
    let snap = pipelines::get_definition_version(&pool, &created.id, 2)
        .await
        .unwrap()
        .unwrap();
    // The snapshot has every editable field the row had just before the
    // DELETE, which is exactly the state needed to rebuild an
    // `UpdatePipelineInput` if restore-from-deleted is ever added.
    assert_eq!(snap.source_zone, pre.source_zone);
    assert_eq!(snap.source_table, pre.source_table);
    assert_eq!(snap.target_zone, pre.target_zone);
    assert_eq!(snap.target_table, pre.target_table);
    Ok(())
}

/// A failing UPDATE writes ZERO version rows. The migration's CHECK
/// constraint on `max_retries` (`0..=5`) is the deterministic failure:
/// `Some(99)` triggers a 23514, the transaction rolls back, and the
/// `pipeline_definition_version` insert never lands.
#[sqlx::test(migrations = "../../migrations")]
async fn failed_update_writes_no_version_row(pool: PgPool) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create should succeed");
    let baseline = pipelines::list_definition_versions(&pool, &created.id)
        .await
        .unwrap();
    assert_eq!(baseline.len(), 1, "create wrote exactly one row");

    let result = pipelines::update_pipeline(
        &pool,
        &created.id,
        &UpdatePipelineInput {
            published: None,
            on_column_change: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            run_as: pipelines::RunAsChange::Keep,
            kind: "batch".to_owned(),
            source_zone: "silver".to_owned(),
            source_table: "events".to_owned(),
            incremental_column: None,
            transforms: vec![],
            fbic_enabled: false,
            target_zone: "gold".to_owned(),
            target_table: "events_clean".to_owned(),
            schedule: "0 2 * * *".to_owned(),
            owner: None,
            description: None,
            max_retries: Some(99), // out of CHECK range; forces a 23514
            depends_on: None,
            connector_id: pipelines::ConnectorChange::Keep,
        },
        None,
    )
    .await;
    assert!(
        matches!(result, Err(lakehouse_store::StoreError::Database(_))),
        "expected StoreError::Database from the CHECK constraint, got {result:?}"
    );

    // Same row count — the failed update left no version row.
    let after = pipelines::list_definition_versions(&pool, &created.id)
        .await
        .unwrap();
    assert_eq!(after.len(), 1, "failed update must write no version row");
    Ok(())
}

/// `list_definition_versions` returns metadata only — no snapshot column
/// must reach the wire, so the API can scale to a thousand versions
/// without shipping every previous payload each time the UI re-fetches.
#[sqlx::test(migrations = "../../migrations")]
async fn list_definition_versions_is_newest_first_without_snapshots(
    pool: PgPool,
) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create should succeed");
    let created_def = pipelines::get_definition(&pool, &created.id)
        .await
        .unwrap()
        .expect("definition exists");
    pipelines::update_pipeline(
        &pool,
        &created.id,
        &UpdatePipelineInput {
            published: None,
            on_column_change: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            run_as: pipelines::RunAsChange::Keep,
            kind: created.kind.clone(),
            source_zone: "silver".to_owned(),
            source_table: created_def.source_table.clone(),
            incremental_column: None,
            transforms: created_def.transforms.clone(),
            fbic_enabled: false,
            target_zone: created_def.target_zone.clone(),
            target_table: created_def.target_table.clone(),
            schedule: created.schedule.clone(),
            owner: None,
            description: Some("second".to_owned()),
            max_retries: Some(created.max_retries),
            depends_on: None,
            connector_id: pipelines::ConnectorChange::Keep,
        },
        None,
    )
    .await
    .expect("update should succeed");
    pipelines::update_pipeline(
        &pool,
        &created.id,
        &UpdatePipelineInput {
            published: None,
            on_column_change: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            run_as: pipelines::RunAsChange::Keep,
            kind: created.kind.clone(),
            source_zone: "gold".to_owned(),
            source_table: created_def.source_table.clone(),
            incremental_column: None,
            transforms: created_def.transforms.clone(),
            fbic_enabled: false,
            target_zone: created_def.target_zone.clone(),
            target_table: created_def.target_table.clone(),
            schedule: created.schedule.clone(),
            owner: None,
            description: Some("third".to_owned()),
            max_retries: Some(created.max_retries),
            depends_on: None,
            connector_id: pipelines::ConnectorChange::Keep,
        },
        None,
    )
    .await
    .expect("update should succeed");

    let versions = pipelines::list_definition_versions(&pool, &created.id)
        .await
        .unwrap();
    assert_eq!(versions.len(), 3);
    // Newest-first: version strictly descending.
    assert!(versions.windows(2).all(|w| w[0].version > w[1].version));
    // Metadata only — `PipelineVersionMeta` has no snapshot field, so the
    // JSON is small and predictable.
    let json = serde_json::to_value(&versions).unwrap();
    let arr = json.as_array().unwrap();
    assert_eq!(arr.len(), 3);
    assert!(arr[0].get("version").is_some());
    assert!(arr[0].get("event").is_some());
    assert!(arr[0].get("changedBy").is_some());
    assert!(arr[0].get("changedAt").is_some());
    assert!(
        arr[0].get("snapshot").is_none(),
        "list shape must not include snapshot"
    );
    Ok(())
}

/// `get_definition_version` returns the snapshot as a camelCase JSON
/// object whose field names match the `UpdatePipelineInput` request
/// body. The restore route relies on the round-trip — a missing rename
/// would break rebuild at the API seam.
#[sqlx::test(migrations = "../../migrations")]
async fn get_definition_version_returns_the_camel_case_snapshot(pool: PgPool) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create should succeed");
    let snap = pipelines::get_definition_version(&pool, &created.id, 1)
        .await
        .unwrap()
        .expect("version 1 exists");
    let json = serde_json::to_value(&snap).unwrap();
    let obj = json.as_object().unwrap();
    // Names present in the wire shape (camelCase).
    for k in [
        "kind",
        "sourceZone",
        "sourceTable",
        "incrementalColumn",
        "transforms",
        "fbicEnabled",
        "targetZone",
        "targetTable",
        "schedule",
        "owner",
        "description",
        "maxRetries",
        "dependsOn",
        "name",
        "status",
    ] {
        assert!(obj.contains_key(k), "snapshot must carry `{k}`");
    }
    // Snake-case must NOT leak through.
    for bad in [
        "source_zone",
        "source_table",
        "incremental_column",
        "fbic_enabled",
        "target_zone",
        "target_table",
        "max_retries",
        "depends_on",
        "changed_by",
    ] {
        assert!(
            !obj.contains_key(bad),
            "snapshot must not carry snake-case `{bad}`"
        );
    }
    Ok(())
}

/// `get_definition_version` returns `None` for an unknown `(pipeline_id,
/// version)` pair. The restore route maps this to 404, not 500.
#[sqlx::test(migrations = "../../migrations")]
async fn get_definition_version_is_none_for_unknown_version(pool: PgPool) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create should succeed");
    let missing = pipelines::get_definition_version(&pool, &created.id, 42)
        .await
        .unwrap();
    assert!(missing.is_none());
    Ok(())
}

/// The full round-trip: read a snapshot via `get_definition_version`,
/// feed every editable field back into `update_pipeline`. After the
/// write, the row matches the snapshot — proving the wire shape and the
/// store layer agree field-for-field.
#[sqlx::test(migrations = "../../migrations")]
async fn snapshot_round_trips_through_create_update_and_restore(pool: PgPool) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create should succeed");
    pipelines::update_pipeline(
        &pool,
        &created.id,
        &UpdatePipelineInput {
            published: None,
            on_column_change: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            run_as: pipelines::RunAsChange::Keep,
            kind: "batch".to_owned(),
            source_zone: "silver".to_owned(),
            source_table: "events".to_owned(),
            incremental_column: None,
            transforms: vec!["dedupe(id)".to_owned()],
            fbic_enabled: true,
            target_zone: "gold".to_owned(),
            target_table: "events_clean".to_owned(),
            schedule: "0 2 * * *".to_owned(),
            owner: Some("data-eng".to_owned()),
            description: Some("edit".to_owned()),
            max_retries: Some(4),
            depends_on: Some(vec!["pl-upstream".to_owned()]),
            connector_id: pipelines::ConnectorChange::Keep,
        },
        None,
    )
    .await
    .expect("first update should succeed");

    // Pull v=2's snapshot and feed it straight back through the update
    // path, exactly like the restore route will.
    let snap = pipelines::get_definition_version(&pool, &created.id, 2)
        .await
        .unwrap()
        .expect("v=2 exists");
    pipelines::update_pipeline(
        &pool,
        &created.id,
        &UpdatePipelineInput {
            published: None,
            on_column_change: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            run_as: pipelines::RunAsChange::Keep,
            kind: snap.kind.clone(),
            source_zone: snap.source_zone.clone(),
            source_table: snap.source_table.clone(),
            incremental_column: snap.incremental_column.clone(),
            transforms: snap.transforms.clone(),
            fbic_enabled: snap.fbic_enabled,
            target_zone: snap.target_zone.clone(),
            target_table: snap.target_table.clone(),
            schedule: snap.schedule.clone(),
            owner: Some(snap.owner.clone()),
            description: snap.description.clone(),
            max_retries: Some(snap.max_retries),
            depends_on: Some(snap.depends_on.clone()),
            connector_id: pipelines::ConnectorChange::Keep,
        },
        None,
    )
    .await
    .expect("restore should succeed");

    let def = pipelines::get_definition(&pool, &created.id)
        .await
        .unwrap()
        .expect("definition exists after restore");
    assert_eq!(def.source_zone, snap.source_zone);
    assert_eq!(def.source_table, snap.source_table);
    assert_eq!(def.target_zone, snap.target_zone);
    assert_eq!(def.target_table, snap.target_table);
    assert_eq!(def.transforms, snap.transforms);
    assert_eq!(def.fbic_enabled, snap.fbic_enabled);
    assert_eq!(def.incremental_column, snap.incremental_column);
    assert_eq!(def.max_retries, snap.max_retries);
    // `AuthoredDefinition` carries the editable fields but not
    // `depends_on` (it lives on `Pipeline`), so re-read the live row
    // via `get_pipeline` to assert the post-restore `depends_on` matches
    // the snapshot. Without this, a future change that drops `depends_on`
    // from the snapshot serializer would still round-trip the rest of
    // the fields and pass every other assertion in this test.
    let live = pipelines::get_pipeline(&pool, &created.id)
        .await
        .unwrap()
        .expect("pipeline exists after restore");
    assert_eq!(live.depends_on, snap.depends_on);
    // Three rows total: created (v=1), updated (v=2), restored via
    // update_pipeline (v=3). Newest-first: indices 0/1/2 are v=3/2/1.
    let versions = pipelines::list_definition_versions(&pool, &created.id)
        .await
        .unwrap();
    assert_eq!(versions.len(), 3);
    assert_eq!(versions[0].event, "updated");
    assert_eq!(versions[2].event, "created");
    Ok(())
}

/// `get_definition_version` must surface a snapshot row that does not
/// decode into `PipelineDefinitionSnapshot` as `StoreError::Database`,
/// not as a panic — the row exists but its payload is unreadable, which
/// is the honest 500-class signal an operator needs to act on. A panic
/// here is a review-blocker: every request that touches a corrupted
/// `pipeline_definition_version.snapshot` would tear down the worker,
/// and a future migration that reshapes the snapshot without a follow-up
/// backfill would brick the whole `GET .../versions/{n}` route.
#[sqlx::test(migrations = "../../migrations")]
async fn get_definition_version_returns_err_when_snapshot_does_not_decode(
    pool: PgPool,
) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create should succeed");
    // Overwrite the v=1 snapshot with a JSON string — valid `jsonb`, but
    // not an object, so `serde_json::from_value::<PipelineDefinitionSnapshot>`
    // fails. Mirrors what an older migration's snapshot or a manual
    // `UPDATE pipeline_definition_version SET snapshot = ...` could leave
    // behind.
    sqlx::query(
        "UPDATE pipeline_definition_version SET snapshot = '\"not-an-object\"'::jsonb \
          WHERE pipeline_id = $1 AND version = 1",
    )
    .bind(&created.id)
    .execute(&pool)
    .await?;
    let err = pipelines::get_definition_version(&pool, &created.id, 1)
        .await
        .expect_err("undecodable snapshot must return Err, not panic and not Ok");
    assert!(
        matches!(err, lakehouse_store::StoreError::Database(_)),
        "expected StoreError::Database for an undecodable snapshot, got {err:?}"
    );
    Ok(())
}

/// The baseline-backfill `INSERT` of migration `0071`, read out of the
/// migration file itself and returned as executable SQL.
///
/// The extraction, not a copy, is the point: the previous version of
/// these tests pasted a hand-maintained duplicate of the statement into
/// the test body and claimed the test would stop compiling if the
/// migration changed shape, which was false — the test never read the
/// file, so editing `rust/migrations/0071_pipeline_definition_version_
/// tenant.sql` left every test green (measured). Here the statement is
/// taken from `include_str!`, so editing the migration's semantics
/// changes what these tests execute and makes them fail;
/// `include_str!` additionally pins the file at compile time, so a
/// rename breaks the build.
///
/// The migration holds exactly one `INSERT INTO
/// pipeline_definition_version` (its other statements are `ALTER`s and
/// an `UPDATE`); the scan still filters on `WHERE NOT EXISTS` so that a
/// future second `INSERT` in the same file cannot silently change which
/// statement this returns.
///
/// # Panics
///
/// Panics when the migration no longer holds exactly one backfill
/// `INSERT … WHERE NOT EXISTS`, or when that statement is not
/// `;`-terminated — either is a shape change a human has to look at,
/// not something to fall back from.
fn migration_0071_backfill() -> &'static str {
    const MIGRATION: &str =
        include_str!("../../../migrations/0071_pipeline_definition_version_tenant.sql");
    const PREFIX: &str = "INSERT INTO pipeline_definition_version";
    let mut found = MIGRATION
        .match_indices(PREFIX)
        .map(|(start, _)| {
            let tail = &MIGRATION[start..];
            let end = tail
                .find(';')
                .expect("the migration's backfill INSERT is `;`-terminated");
            &tail[..end]
        })
        .filter(|statement| statement.contains("WHERE NOT EXISTS"))
        .collect::<Vec<_>>();
    assert_eq!(
        found.len(),
        1,
        "migration 0071 must hold exactly one backfill INSERT … WHERE NOT EXISTS"
    );
    found.remove(0)
}

/// F2.4 (PR #59 review, `plans/pipelines/day-1-fixes/
/// f2-tenant-scope-and-run-config.md`): every pre-`0053`
/// `pipeline_definition` row had no version row at all — `0053` *made*
/// the `pipeline_definition_version` table, so legacy rows were
/// versionless until `0071`'s backfill ran. The backfill writes one
/// synthetic `event = 'baseline'` row per such pipeline: `version = 1`,
/// `changed_by = NULL` (no recoverable principal for a synthetic
/// backfill — attributing it to the migration runner would be a
/// fabricated attribution), `tenant_id` copied from the live row, and a
/// snapshot that round-trips through `PipelineDefinitionSnapshot`. This
/// test inserts a legacy row, deletes any version rows it has, extracts
/// and re-runs the migration file's own `INSERT INTO … SELECT … WHERE
/// NOT EXISTS` statement (see [`migration_0071_backfill`]), and
/// verifies the resulting row through the store's own read paths.
#[sqlx::test(migrations = "../../migrations")]
async fn baseline_backfill_synthesises_version_one_for_a_legacy_row(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_id = create_tenant(
        &pool,
        &CreateTenantInput {
            name: "baseline-backfill".to_owned(),
            slug: "baseline-backfill".to_owned(),
            plan: "starter".to_owned(),
            residency: "in-region".to_owned(),
        },
    )
    .await
    .map(|t| Uuid::parse_str(&t.id).expect("tenant id is a uuid"))
    .expect("create tenant");

    // Create a pipeline through the public store API so the live row
    // matches what `create_pipeline` writes (kind, schedule,
    // `incremental_column`, `transforms`, `fbic_enabled`, `depends_on`,
    // etc.) — then DELETE its version rows to model the pre-`0053`
    // versionless state.
    let created = pipelines::create_pipeline(
        &pool,
        &CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            tenant_id: Some(tenant_id),
            ..input()
        },
        None,
    )
    .await
    .expect("create pipeline");
    sqlx::query("DELETE FROM pipeline_definition_version WHERE pipeline_id = $1")
        .bind(&created.id)
        .execute(&pool)
        .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*)::bigint FROM pipeline_definition_version \
              WHERE pipeline_id = $1",
        )
        .bind(&created.id)
        .fetch_one(&pool)
        .await?,
        0,
        "the pre-backfill version count must be 0"
    );

    // Execute the migration's own `INSERT … SELECT … WHERE NOT EXISTS`
    // backfill, read out of `rust/migrations/0071_pipeline_definition_
    // tenant.sql` by `migration_0071_backfill`. Editing that statement's
    // semantics in the migration file changes what runs here, so this
    // test fails on a mutated migration instead of drifting away from it.
    sqlx::query(migration_0071_backfill())
        .execute(&pool)
        .await?;

    // Exactly one version row, version = 1, event = 'baseline',
    // changed_by = NULL, tenant_id copied.
    let meta = pipelines::list_definition_versions(&pool, &created.id)
        .await
        .expect("list_definition_versions");
    assert_eq!(meta.len(), 1, "the backfill must produce exactly one row");
    assert_eq!(meta[0].version, 1, "backfill version must be 1");
    assert_eq!(
        meta[0].event, "baseline",
        "backfill event must be 'baseline', not a real write-path event"
    );
    assert_eq!(
        meta[0].changed_by, None,
        "a synthetic backfill has no principal to attribute it to"
    );
    assert_eq!(
        meta[0].tenant_id,
        Some(tenant_id),
        "the backfill must copy the live row's tenant_id"
    );

    // The snapshot deserialises into `PipelineDefinitionSnapshot` and
    // carries the live row's editable state field-for-field. The
    // round-trip is the whole point — a `baseline` row whose snapshot
    // cannot be re-parsed would brick `GET .../versions/{1}` for every
    // legacy pipeline.
    let snapshot = pipelines::get_definition_version(&pool, &created.id, 1)
        .await
        .expect("get_definition_version")
        .expect("the backfilled version row exists");
    let (expected_zone, expected_table) = created.target.split_once('.').unwrap();
    assert_eq!(snapshot.kind, "incremental");
    assert_eq!(snapshot.source_zone, "bronze");
    assert_eq!(snapshot.source_table, "orders");
    assert_eq!(snapshot.target_zone, expected_zone);
    assert_eq!(snapshot.target_table, expected_table);
    assert_eq!(snapshot.incremental_column.as_deref(), Some("updated_at"));
    assert_eq!(
        snapshot.transforms,
        vec![
            "dedupe(order_id)".to_owned(),
            "select(order_id,total)".to_owned()
        ]
    );
    assert!(snapshot.fbic_enabled);
    assert_eq!(snapshot.schedule, "manual");
    assert_eq!(snapshot.name, "orders_hourly_rollup");
    assert_eq!(
        snapshot.depends_on,
        vec!["pl-up-1".to_owned(), "ingest_job".to_owned()]
    );
    Ok(())
}

/// The migration's `WHERE NOT EXISTS` predicate makes the backfill
/// idempotent — re-running it on a row that already has a version row
/// must not insert a second one. Without idempotence, every rebuild of
/// the database would re-run the migration against rows that have since
/// gained a `baseline`-or-real-write version, doubling history.
#[sqlx::test(migrations = "../../migrations")]
async fn baseline_backfill_is_idempotent_under_rerun(pool: PgPool) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create pipeline");
    // `create_pipeline` already wrote a `created` version row; the
    // backfill's `WHERE NOT EXISTS` clause must skip this pipeline
    // because a version row exists, regardless of its `event`. The
    // statement is the migration file's own (same extraction as the
    // synthesises test), so editing 0071's predicate changes what runs
    // here and this assertion fails.
    sqlx::query(migration_0071_backfill())
        .execute(&pool)
        .await?;
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM pipeline_definition_version WHERE pipeline_id = $1",
    )
    .bind(&created.id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        count, 1,
        "the backfill must skip pipelines that already have a version row"
    );
    Ok(())
}

// ── BLD-2: target lag (migration `0084`) ────────────────────────────────

/// The wire value round-trips through the two stored columns, in both
/// kinds, on the read paths the list, the detail and the orchestrator's
/// factory all use.
#[sqlx::test(migrations = "../../migrations")]
async fn target_lag_round_trips_through_create_and_reads(pool: PgPool) -> sqlx::Result<()> {
    let mut with_lag = input();
    with_lag.name = "lagged-orders".to_owned();
    with_lag.target_lag = Some(pipelines::TargetLag::Lag { minutes: 10 });
    let created = pipelines::create_pipeline(&pool, &with_lag, None)
        .await
        .expect("create_pipeline should succeed");

    assert_eq!(
        created.target_lag,
        Some(pipelines::TargetLag::Lag { minutes: 10 })
    );
    let read = pipelines::get_pipeline(&pool, &created.id)
        .await
        .expect("get_pipeline should succeed")
        .expect("pipeline should exist");
    assert_eq!(
        read.target_lag,
        Some(pipelines::TargetLag::Lag { minutes: 10 })
    );
    // The wire form is plan D2's internally tagged union.
    let wire = serde_json::to_value(&read).expect("serialize Pipeline");
    assert_eq!(wire["targetLag"]["kind"], "lag");
    assert_eq!(wire["targetLag"]["minutes"], 10);

    let mut downstream = input();
    downstream.name = "downstream-orders".to_owned();
    downstream.target_lag = Some(pipelines::TargetLag::Downstream);
    let created = pipelines::create_pipeline(&pool, &downstream, None)
        .await
        .expect("create_pipeline should succeed");
    assert_eq!(created.target_lag, Some(pipelines::TargetLag::Downstream));
    let wire = serde_json::to_value(&created).expect("serialize Pipeline");
    assert_eq!(wire["targetLag"]["kind"], "downstream");

    // A pipeline created without a lag reports an honest `null`, not a
    // missing field (the console reads one shape on every row).
    let plain = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create_pipeline should succeed");
    assert_eq!(plain.target_lag, None);
    let wire = serde_json::to_value(&plain).expect("serialize Pipeline");
    assert!(wire["targetLag"].is_null());
    Ok(())
}

/// The orchestrator's factory round-trip carries the lag too: a pipeline
/// with a lag must be recognizable as one from `GET
/// /api/pipelines/runnable`, or the factory cannot apply plan D3.
#[sqlx::test(migrations = "../../migrations")]
async fn runnable_pipelines_carry_their_target_lag(pool: PgPool) -> sqlx::Result<()> {
    let mut with_lag = input();
    with_lag.name = "runnable-lagged".to_owned();
    with_lag.target_lag = Some(pipelines::TargetLag::Lag { minutes: 5 });
    let created = pipelines::create_pipeline(&pool, &with_lag, None)
        .await
        .expect("create should succeed");
    pipelines::set_status(&pool, &created.id, "ready")
        .await
        .expect("mark ready")
        .expect("row should come back");

    let list = pipelines::list_runnable_pipelines(&pool)
        .await
        .expect("list_runnable_pipelines should succeed")
        .pipelines;
    let row = list
        .iter()
        .find(|p| p.id == created.id)
        .expect("the ready pipeline is runnable");
    assert_eq!(
        row.target_lag,
        Some(pipelines::TargetLag::Lag { minutes: 5 })
    );
    Ok(())
}

/// BLD-2 review R3 SHOULD-FIX 8: `GET /api/pipelines/runnable` carries the
/// tenant, or the factory's same-tenant filter would never apply.
#[sqlx::test(migrations = "../../migrations")]
async fn runnable_pipelines_carry_their_tenant(pool: PgPool) -> sqlx::Result<()> {
    let tenant = create_tenant(&pool, &tenant_input("tenant-runnable"))
        .await
        .unwrap();
    let tenant_id: Uuid = tenant.id.parse().unwrap();
    let created = pipelines::create_pipeline(&pool, &named_input("pl-runnable-tenant"), None)
        .await
        .expect("create should succeed");
    set_pipeline_tenant(&pool, &created.id, tenant_id).await;
    pipelines::set_status(&pool, &created.id, "ready")
        .await
        .expect("mark ready")
        .expect("row should come back");

    let list = pipelines::list_runnable_pipelines(&pool)
        .await
        .expect("list_runnable_pipelines should succeed")
        .pipelines;
    let row = list
        .iter()
        .find(|p| p.id == created.id)
        .expect("the ready pipeline is runnable");
    assert_eq!(row.tenant_id, Some(tenant_id));
    let wire = serde_json::to_value(row).expect("serialize RunnablePipeline");
    assert_eq!(wire["tenantId"], tenant_id.to_string());
    Ok(())
}

/// BLD-1 / D1: create an `app_user` with no roles or tenants — the column
/// under test is the user row itself, and a membership would only add a
/// second thing that can fail.
async fn seed_user(pool: &PgPool, email: &str) -> Uuid {
    let user = lakehouse_store::identity::create_user(
        pool,
        &lakehouse_store::identity::InviteUserInput {
            name: "Pipeline Author".to_owned(),
            username: email.to_owned(),
            email: Some(email.to_owned()),
            roles: Vec::new(),
            tenants: Vec::new(),
        },
    )
    .await
    .expect("create user");
    Uuid::parse_str(&user.id).expect("user id is a uuid")
}

/// The `run_as` backfill `UPDATE` of migration `0076`, read out of the
/// migration file itself and returned as executable SQL.
///
/// Same reasoning as [`migration_0071_backfill`]: the extraction, not a
/// copy, is what makes these tests a check on the migration rather than a
/// restatement of it. Editing the migration's semantics changes what runs
/// here, and `include_str!` pins the filename at compile time.
fn migration_0076_backfill() -> &'static str {
    const MIGRATION: &str = include_str!("../../../migrations/0076_pipeline_run_as.sql");
    const PREFIX: &str = "UPDATE pipeline_definition p";
    let mut found = MIGRATION
        .match_indices(PREFIX)
        .map(|(start, _)| {
            let tail = &MIGRATION[start..];
            let end = tail
                .find(';')
                .expect("the migration's backfill UPDATE is `;`-terminated");
            &tail[..end]
        })
        .collect::<Vec<_>>();
    assert_eq!(
        found.len(),
        1,
        "migration 0076 must hold exactly one `UPDATE pipeline_definition` \
         backfill — its other statements are the ALTER, the COMMENT and the \
         CREATE INDEX"
    );
    found.remove(0)
}

/// BLD-1 / D1: a pipeline's `created` version names the human who made it,
/// and that is the author the pipeline reads as. `create_pipeline` writes
/// the version row in the same transaction as the live row, so the
/// backfill reads the real thing here — no hand-planted fixture.
#[sqlx::test(migrations = "../../migrations")]
async fn backfill_takes_the_author_from_the_created_version(pool: PgPool) -> sqlx::Result<()> {
    let author = seed_user(&pool, "run-as-created@example.com").await;
    let created = pipelines::create_pipeline(&pool, &input(), Some(author))
        .await
        .expect("create pipeline");
    assert_eq!(
        created.run_as, None,
        "create_pipeline must not invent an author; the route layer passes one"
    );

    sqlx::query(migration_0076_backfill())
        .execute(&pool)
        .await?;

    let stored = pipelines::get_pipeline(&pool, &created.id)
        .await
        .expect("read pipeline")
        .expect("the pipeline row exists");
    assert_eq!(
        stored.run_as,
        Some(author),
        "the `created` version's `changed_by` must become `run_as`"
    );
    Ok(())
}

/// The store-wide floor and ceiling, and the whole-minute rule, are
/// enforced by the column CHECK — the route refuses out-of-range bodies
/// with a 400 first, but the database is the boundary that no caller can
/// route around.
#[sqlx::test(migrations = "../../migrations")]
async fn target_lag_seconds_check_refuses_out_of_range_and_sub_minute_values(
    pool: PgPool,
) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create_pipeline should succeed");

    // BLD-2 review R2 R8: 60 s (1 minute) is the measured floor,
    // 604800 s the 7-day ceiling.
    for accepted in [60_i32, 120, 604_800] {
        sqlx::query("UPDATE pipeline_definition SET target_lag_seconds = $2 WHERE id = $1")
            .bind(&created.id)
            .bind(accepted)
            .execute(&pool)
            .await
            .unwrap_or_else(|e| panic!("{accepted} seconds must be accepted: {e}"));
    }
    // BLD-2 review R2 SHOULD-FIX 5 & R8: 30 s is under the measured 1-minute floor,
    // 604801 over the 7-day ceiling, and 90 s is inside the range (60..=604800)
    // but not a whole number of minutes (90 % 60 != 0).
    for refused in [30_i32, 90, 604_801] {
        let result =
            sqlx::query("UPDATE pipeline_definition SET target_lag_seconds = $2 WHERE id = $1")
                .bind(&created.id)
                .bind(refused)
                .execute(&pool)
                .await;
        assert!(
            result.is_err(),
            "{refused} seconds must be refused by the CHECK"
        );
    }
    Ok(())
}

/// `downstream` AND a number of minutes is a contradiction; the table
/// CHECK refuses the pair whichever caller writes it (a route-level check
/// would not).
#[sqlx::test(migrations = "../../migrations")]
async fn target_lag_downstream_and_seconds_cannot_both_be_set(pool: PgPool) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create_pipeline should succeed");
    let result = sqlx::query(
        "UPDATE pipeline_definition SET target_lag_seconds = 600, target_lag_downstream = true \
         WHERE id = $1",
    )
    .bind(&created.id)
    .execute(&pool)
    .await;
    assert!(result.is_err(), "both kinds set at once must be refused");

    // `downstream` alone, and a number alone, are both fine.
    sqlx::query("UPDATE pipeline_definition SET target_lag_downstream = true WHERE id = $1")
        .bind(&created.id)
        .execute(&pool)
        .await
        .expect("downstream alone is a valid kind");
    Ok(())
}

/// `set_target_lag` clears both columns when the pipeline goes back to no
/// lag, which is what makes plan D3's AC8 ("remove the target lag, the
/// pipeline goes back to its schedule") true: the stored `schedule` was
/// never touched while the lag was set.
#[sqlx::test(migrations = "../../migrations")]
async fn set_target_lag_clears_both_columns_and_leaves_the_schedule_alone(
    pool: PgPool,
) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create_pipeline should succeed");
    assert_eq!(created.schedule, "manual");

    let set = pipelines::set_target_lag(
        &pool,
        &created.id,
        Some(pipelines::TargetLag::Lag { minutes: 7 }),
    )
    .await
    .expect("set_target_lag should succeed")
    .expect("the pipeline should come back");
    assert_eq!(
        set.target_lag,
        Some(pipelines::TargetLag::Lag { minutes: 7 })
    );
    assert_eq!(set.schedule, "manual", "the stored schedule is untouched");

    let cleared = pipelines::set_target_lag(&pool, &created.id, None)
        .await
        .expect("clearing should succeed")
        .expect("the pipeline should come back");
    assert_eq!(cleared.target_lag, None);
    let stored: (Option<i32>, bool) = sqlx::query_as(
        "SELECT target_lag_seconds, target_lag_downstream FROM pipeline_definition WHERE id = $1",
    )
    .bind(&created.id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored, (None, false));

    // An unknown id is `None`, the route's 404 — never a silent insert.
    assert!(
        pipelines::set_target_lag(&pool, "pl-nope", None)
            .await
            .expect("an unknown id is a query miss, not an error")
            .is_none()
    );
    Ok(())
}

/// BLD-1 / D1: a pipeline that predates version history has only the
/// synthetic `baseline` row migration `0071` gave it, and that row carries
/// `changed_by = NULL` — nobody was recorded, so there is nobody to read
/// as. Fail closed (D2): the row stays NULL and the pipeline does not run
/// until an admin assigns an author. Attributing it to any real user here
/// would fabricate an identity.
#[sqlx::test(migrations = "../../migrations")]
async fn backfill_leaves_a_baseline_only_pipeline_with_no_author(pool: PgPool) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create pipeline");
    // Model the pre-`0053` versionless state, then the `baseline` row 0071
    // wrote for it.
    sqlx::query("DELETE FROM pipeline_definition_version WHERE pipeline_id = $1")
        .bind(&created.id)
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO pipeline_definition_version \
         (pipeline_id, version, snapshot, event, changed_by, changed_at) \
         VALUES ($1, 1, '{}'::jsonb, 'baseline', NULL, now())",
    )
    .bind(&created.id)
    .execute(&pool)
    .await?;

    sqlx::query(migration_0076_backfill())
        .execute(&pool)
        .await?;

    let stored = pipelines::get_pipeline(&pool, &created.id)
        .await
        .expect("read pipeline")
        .expect("the pipeline row exists");
    assert_eq!(
        stored.run_as, None,
        "a baseline-only pipeline has no recorded author and must stay NULL"
    );
    Ok(())
}

/// `pipeline_lag_state` carries the pipeline's tenant on insert, so a
/// tenant-scoped read is one indexed lookup, and the row disappears with
/// the pipeline it describes.
#[sqlx::test(migrations = "../../migrations")]
async fn lag_state_stamps_the_tenant_and_is_deleted_with_the_pipeline(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_id: Uuid = create_tenant(&pool, &tenant_input("lag-tenant"))
        .await
        .unwrap_or_else(|e| panic!("create tenant: {e}"))
        .id
        .parse()
        .unwrap_or_else(|e| panic!("tenant id is a uuid: {e}"));
    let mut owned = input();
    owned.name = "lag-owned".to_owned();
    owned.tenant_id = Some(tenant_id);
    let created = pipelines::create_pipeline(&pool, &owned, None)
        .await
        .expect("create_pipeline should succeed");

    // Postgres `timestamptz` stores microseconds, so the fixture clock is
    // truncated to microseconds before it is compared on the way back —
    // otherwise the assertion would fail on precision the column cannot
    // keep rather than on a wrong value.
    let wall = time::OffsetDateTime::now_utc();
    let nanos = wall.nanosecond() / 1_000 * 1_000;
    let now = wall
        .replace_nanosecond(nanos)
        .expect("a microsecond count is always in range");
    let update = pipelines::LagStateUpdate {
        pipeline_id: created.id.clone(),
        tenant_id: Some(tenant_id),
        consumed_tokens: None,
        consumed_at: None,
        pending_since: Some(now),
        requested_run_key: Some("lag:pl-x:abc".to_owned()),
        requested_tokens: Some(serde_json::json!({"bronze.orders": "iceberg:1"})),
        requested_at: Some(now),
        request_attempt: 0,
        last_check_at: now,
        last_status: "behind".to_owned(),
        behind_streak: 2,
    };
    let written = pipelines::upsert_lag_state(&pool, &update)
        .await
        .expect("the first check inserts");
    assert_eq!(written.tenant_id, Some(tenant_id));
    assert_eq!(written.last_status.as_deref(), Some("behind"));
    assert_eq!(written.behind_streak, 2);
    assert_eq!(written.requested_run_key.as_deref(), Some("lag:pl-x:abc"));
    assert_eq!(written.requested_at, Some(now));
    assert_eq!(written.request_attempt, 0);

    let read = pipelines::get_lag_state(&pool, &created.id)
        .await
        .expect("get_lag_state should succeed")
        .expect("the row exists after a check");
    assert_eq!(read.requested_tokens, update.requested_tokens);
    assert_eq!(read.requested_at, Some(now));
    assert_eq!(read.request_attempt, 0);

    // A second check overwrites rather than duplicating.
    let again = pipelines::LagStateUpdate {
        last_status: "met".to_owned(),
        behind_streak: 0,
        pending_since: None,
        requested_run_key: None,
        requested_tokens: None,
        requested_at: None,
        request_attempt: 0,
        consumed_tokens: Some(serde_json::json!({"bronze.orders": "iceberg:1"})),
        consumed_at: Some(now),
        ..update
    };
    pipelines::upsert_lag_state(&pool, &again)
        .await
        .expect("the second check updates");
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM pipeline_lag_state WHERE pipeline_id = $1",
    )
    .bind(&created.id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(count, 1, "one row per pipeline, however many checks");
    let after = pipelines::get_lag_state(&pool, &created.id)
        .await
        .expect("read")
        .expect("row");
    assert_eq!(after.last_status.as_deref(), Some("met"));
    assert!(after.requested_run_key.is_none());
    assert_eq!(after.consumed_at, Some(now));

    // `ON DELETE CASCADE` (migration 0084): no orphan measurement.
    assert!(
        pipelines::delete_pipeline(&pool, &created.id, None)
            .await
            .expect("delete_pipeline should succeed")
    );
    let gone = pipelines::get_lag_state(&pool, &created.id)
        .await
        .expect("get_lag_state should succeed");
    assert!(gone.is_none(), "the lag state dies with its pipeline");
    Ok(())
}

/// The list read used by the list and detail routes (plan D8) returns every
/// requested pipeline's state in one query, and says nothing about the
/// ones that have never been checked.
#[sqlx::test(migrations = "../../migrations")]
async fn list_lag_states_returns_one_entry_per_checked_pipeline(pool: PgPool) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create_pipeline should succeed");
    let now = time::OffsetDateTime::now_utc();
    pipelines::upsert_lag_state(
        &pool,
        &pipelines::LagStateUpdate {
            pipeline_id: created.id.clone(),
            tenant_id: None,
            consumed_tokens: None,
            consumed_at: None,
            pending_since: None,
            requested_run_key: None,
            requested_tokens: None,
            // BLD-2 review R1 decisions R1/R2: no request was ever made.
            requested_at: None,
            request_attempt: 0,
            last_check_at: now,
            last_status: "met".to_owned(),
            behind_streak: 0,
        },
    )
    .await
    .expect("first check");

    let map = pipelines::list_lag_states(&pool, &[created.id.as_str(), "pl-unchecked"])
        .await
        .expect("list_lag_states should succeed");
    assert_eq!(map.len(), 1);
    assert_eq!(
        map.get(&created.id).and_then(|s| s.last_status.clone()),
        Some("met".to_owned())
    );
    assert!(
        pipelines::list_lag_states(&pool, &[])
            .await
            .expect("an empty id list is not a query")
            .is_empty()
    );
    Ok(())
}

/// `last_status` is a fixed vocabulary: a check that wrote anything else
/// (a typo, a new kind nobody taught the page) is refused at the column
/// rather than surfacing as a status no client knows.
#[sqlx::test(migrations = "../../migrations")]
async fn lag_state_last_status_check_refuses_an_unknown_status(pool: PgPool) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create_pipeline should succeed");
    let result = pipelines::upsert_lag_state(
        &pool,
        &pipelines::LagStateUpdate {
            pipeline_id: created.id.clone(),
            tenant_id: None,
            consumed_tokens: None,
            consumed_at: None,
            pending_since: None,
            requested_run_key: None,
            requested_tokens: None,
            // BLD-2 review R1 decisions R1/R2: no request was ever made.
            requested_at: None,
            request_attempt: 0,
            last_check_at: time::OffsetDateTime::now_utc(),
            last_status: "mostly-fine".to_owned(),
            behind_streak: 0,
        },
    )
    .await;
    assert!(result.is_err(), "an unknown status must be refused");
    Ok(())
}

/// BLD-2 plan D7: a cycle through source/target edges among lag pipelines
/// is refused at write time (by `set_target_lag` and `create_pipeline`).
#[sqlx::test(migrations = "../../migrations")]
async fn target_lag_cycle_through_source_target_edges_is_refused_at_write(
    pool: PgPool,
) -> sqlx::Result<()> {
    // BLD-2 review R1 decision R3: every link the cycle walk follows stays
    // inside one tenant, and a `tenant_id IS NULL` pipeline links to
    // nothing — so these fixtures need a tenant or there is no link to
    // walk and nothing to refuse.
    let tenant_id = create_tenant(&pool, &tenant_input("cycle-write-tenant"))
        .await
        .expect("tenant")
        .id
        .parse()
        .expect("uuid");

    // 1. Direct self-cycle: pipeline reads its own target table.
    let mut self_inp = input();
    self_inp.name = "self_cycle".to_owned();
    self_inp.source_zone = "silver".to_owned();
    self_inp.source_table = "orders_clean".to_owned();
    self_inp.target_zone = "silver".to_owned();
    self_inp.target_table = "orders_clean".to_owned();
    self_inp.tenant_id = Some(tenant_id);
    let p_self = pipelines::create_pipeline(&pool, &self_inp, None)
        .await
        .expect("create pipeline");
    let err = pipelines::set_target_lag(
        &pool,
        &p_self.id,
        Some(pipelines::TargetLag::Lag { minutes: 10 }),
    )
    .await
    .expect_err("self-cycle must be refused");
    assert!(
        matches!(err, lakehouse_store::StoreError::Validation(ref msg) if msg.contains("cycle")),
        "expected validation error naming cycle, got: {err:?}"
    );

    // 2. 2-cycle: P1 writes silver.p1 and reads silver.p2; P2 writes silver.p2 and reads silver.p1.
    let mut p1_inp = input();
    p1_inp.name = "p1_node".to_owned();
    p1_inp.tenant_id = Some(tenant_id);
    p1_inp.source_zone = "silver".to_owned();
    p1_inp.source_table = "p2_out".to_owned();
    p1_inp.target_zone = "silver".to_owned();
    p1_inp.target_table = "p1_out".to_owned();
    let p1 = pipelines::create_pipeline(&pool, &p1_inp, None)
        .await
        .expect("create p1");
    pipelines::set_target_lag(&pool, &p1.id, Some(pipelines::TargetLag::Downstream))
        .await
        .expect("setting p1 downstream is not a cycle yet");

    let mut p2_inp = input();
    p2_inp.name = "p2_node".to_owned();
    p2_inp.tenant_id = Some(tenant_id);
    p2_inp.source_zone = "silver".to_owned();
    p2_inp.source_table = "p1_out".to_owned();
    p2_inp.target_zone = "silver".to_owned();
    p2_inp.target_table = "p2_out".to_owned();
    let p2 = pipelines::create_pipeline(&pool, &p2_inp, None)
        .await
        .expect("create p2");

    let err2 = pipelines::set_target_lag(
        &pool,
        &p2.id,
        Some(pipelines::TargetLag::Lag { minutes: 10 }),
    )
    .await
    .expect_err("2-cycle must be refused");
    assert!(
        matches!(err2, lakehouse_store::StoreError::Validation(ref msg) if msg.contains("cycle")),
        "expected validation error naming cycle, got: {err2:?}"
    );

    // 3. Acyclic chain: P_up (downstream) -> P_down (lag 10) succeeds.
    let mut up_inp = input();
    up_inp.name = "up_node".to_owned();
    up_inp.tenant_id = Some(tenant_id);
    up_inp.source_zone = "bronze".to_owned();
    up_inp.source_table = "feed".to_owned();
    up_inp.target_zone = "silver".to_owned();
    up_inp.target_table = "clean_feed".to_owned();
    let up = pipelines::create_pipeline(&pool, &up_inp, None)
        .await
        .expect("create up");
    pipelines::set_target_lag(&pool, &up.id, Some(pipelines::TargetLag::Downstream))
        .await
        .expect("up downstream");

    let mut down_inp = input();
    down_inp.name = "down_node".to_owned();
    down_inp.tenant_id = Some(tenant_id);
    down_inp.source_zone = "silver".to_owned();
    down_inp.source_table = "clean_feed".to_owned();
    down_inp.target_zone = "gold".to_owned();
    down_inp.target_table = "mart_feed".to_owned();
    let down = pipelines::create_pipeline(&pool, &down_inp, None)
        .await
        .expect("create down");
    let ok = pipelines::set_target_lag(
        &pool,
        &down.id,
        Some(pipelines::TargetLag::Lag { minutes: 10 }),
    )
    .await;
    assert!(ok.is_ok(), "acyclic chain must succeed");
    Ok(())
}

/// BLD-2 plan D7: [`count_lag_pipelines_reading`] accurately reports the number
/// of other pipelines with a target lag that read the given table.
#[sqlx::test(migrations = "../../migrations")]
async fn count_lag_pipelines_reading_counts_other_lag_pipelines(pool: PgPool) -> sqlx::Result<()> {
    let tenant_id = create_tenant(&pool, &tenant_input("reading-tenant"))
        .await
        .expect("tenant")
        .id
        .parse()
        .expect("uuid");

    let mut u_inp = input();
    u_inp.name = "u_table_producer".to_owned();
    u_inp.source_zone = "bronze".to_owned();
    u_inp.source_table = "raw".to_owned();
    u_inp.target_zone = "silver".to_owned();
    u_inp.target_table = "u_target".to_owned();
    u_inp.tenant_id = Some(tenant_id);
    let u = pipelines::create_pipeline(&pool, &u_inp, None)
        .await
        .expect("create u");

    // Nobody reads u_target with a target lag yet.
    let count0 =
        pipelines::count_lag_pipelines_reading(&pool, &u.id, "silver.u_target", Some(tenant_id))
            .await
            .expect("count_lag_pipelines_reading");
    assert_eq!(count0, 0);

    // Create a pipeline reading u_target with a target lag.
    let mut reader_inp = input();
    reader_inp.name = "reader_of_u".to_owned();
    reader_inp.source_zone = "silver".to_owned();
    reader_inp.source_table = "u_target".to_owned();
    reader_inp.target_zone = "gold".to_owned();
    reader_inp.target_table = "reader_target".to_owned();
    reader_inp.target_lag = Some(pipelines::TargetLag::Lag { minutes: 5 });
    reader_inp.tenant_id = Some(tenant_id);
    let reader = pipelines::create_pipeline(&pool, &reader_inp, None)
        .await
        .expect("create reader");

    let count1 =
        pipelines::count_lag_pipelines_reading(&pool, &u.id, "silver.u_target", Some(tenant_id))
            .await
            .expect("count_lag_pipelines_reading");
    assert_eq!(count1, 1);

    // The reader itself does not count itself when checking its own target.
    let count_self = pipelines::count_lag_pipelines_reading(
        &pool,
        &reader.id,
        "gold.reader_target",
        Some(tenant_id),
    )
    .await
    .expect("count_lag_pipelines_reading");
    assert_eq!(count_self, 0);

    // BLD-2 review R1 decision R3: NULL tenant links to nothing.
    let count_null = pipelines::count_lag_pipelines_reading(&pool, &u.id, "silver.u_target", None)
        .await
        .expect("count_lag_pipelines_reading");
    assert_eq!(count_null, 0);
    Ok(())
}

/// Create one lag-reader fixture row. The lag-reader fixture needs every
/// pipeline's tenant, source, target, target lag and dependency list to
/// differ, which the shared [`input()`] alone cannot express. `source` and
/// `target` are `"zone.table"`, the shape the store keeps.
async fn create_lag_reader_fixture(
    pool: &PgPool,
    name: &str,
    tenant_id: Option<Uuid>,
    source: &str,
    target: &str,
    target_lag: Option<pipelines::TargetLag>,
    depends_on: Vec<String>,
) -> pipelines::Pipeline {
    let (source_zone, source_table) = source.split_once('.').expect("source is zone.table");
    let (target_zone, target_table) = target.split_once('.').expect("target is zone.table");
    let fixture = CreatePipelineInput {
        published: Vec::new(),
        on_column_change: "replace".to_owned(),
        incremental_strategy: "append".to_owned(),
        partition_granularity: "day".to_owned(),
        lookback_hours: 0,
        inputs: Vec::new(),
        steps: Vec::new(),
        name: name.to_owned(),
        source_zone: source_zone.to_owned(),
        source_table: source_table.to_owned(),
        target_zone: target_zone.to_owned(),
        target_table: target_table.to_owned(),
        tenant_id,
        target_lag,
        depends_on,
        ..input()
    };
    pipelines::create_pipeline(pool, &fixture, None)
        .await
        .expect("create the lag-reader fixture pipeline")
}

/// BLD-6 D2: the two answers to "does a pipeline with a target lag read this
/// candidate's target" — the per-row count
/// ([`pipelines::count_lag_pipelines_reading`]) and the batched "no lag
/// pipeline reads this one" list
/// ([`pipelines::lag_pipelines_without_readers`]) — must agree for every
/// candidate.
///
/// The fixture covers every clause of the reader predicate: a reader through
/// `source`, a reader through `depends_on`, a pipeline that reads itself
/// (excluded), a reader in another tenant (does not count), a NULL-tenant
/// candidate (no readers), a candidate nobody reads, and a candidate read
/// only by a pipeline without a target lag (not a reader).
#[sqlx::test(migrations = "../../migrations")]
async fn the_batched_lag_reader_check_agrees_with_the_per_row_count(
    pool: PgPool,
) -> sqlx::Result<()> {
    /// One candidate the page would ask about, and the answer both
    /// functions must give for it.
    struct CandidateCase {
        label: &'static str,
        id: String,
        target: String,
        tenant_id: Option<Uuid>,
        expected_readers: i64,
    }

    let tenant_a: Uuid = create_tenant(&pool, &tenant_input("lag-reader-tenant-a"))
        .await
        .expect("tenant a")
        .id
        .parse()
        .expect("uuid a");
    let tenant_b: Uuid = create_tenant(&pool, &tenant_input("lag-reader-tenant-b"))
        .await
        .expect("tenant b")
        .id
        .parse()
        .expect("uuid b");

    // The candidates, one table each, so a reader of one candidate is
    // never a reader of another.
    let candidate_source = create_lag_reader_fixture(
        &pool,
        "lag_candidate_source",
        Some(tenant_a),
        "bronze.raw_source_candidate",
        "silver.source_candidate",
        None,
        vec![],
    )
    .await;
    let candidate_depends = create_lag_reader_fixture(
        &pool,
        "lag_candidate_depends",
        Some(tenant_a),
        "bronze.raw_depends_candidate",
        "silver.depends_candidate",
        None,
        vec![],
    )
    .await;
    let candidate_self = create_lag_reader_fixture(
        &pool,
        "lag_candidate_self",
        Some(tenant_a),
        "silver.self_candidate",
        "silver.self_candidate",
        None,
        vec![],
    )
    .await;
    let candidate_other_tenant = create_lag_reader_fixture(
        &pool,
        "lag_candidate_other_tenant",
        Some(tenant_a),
        "bronze.raw_other_candidate",
        "silver.other_candidate",
        None,
        vec![],
    )
    .await;
    let candidate_null_tenant = create_lag_reader_fixture(
        &pool,
        "lag_candidate_null_tenant",
        None,
        "bronze.raw_null_candidate",
        "silver.null_candidate",
        None,
        vec![],
    )
    .await;
    let candidate_unread = create_lag_reader_fixture(
        &pool,
        "lag_candidate_unread",
        Some(tenant_a),
        "bronze.raw_unread_candidate",
        "silver.unread_candidate",
        None,
        vec![],
    )
    .await;
    let candidate_no_lag_reader = create_lag_reader_fixture(
        &pool,
        "lag_candidate_no_lag_reader",
        Some(tenant_a),
        "bronze.raw_no_lag_candidate",
        "silver.no_lag_candidate",
        None,
        vec![],
    )
    .await;

    // A reader through `source`: its source IS the candidate's target.
    create_lag_reader_fixture(
        &pool,
        "lag_reader_source",
        Some(tenant_a),
        "silver.source_candidate",
        "gold.source_reader",
        Some(pipelines::TargetLag::Lag { minutes: 5 }),
        vec![],
    )
    .await;
    // A reader through `depends_on`: the pipeline it depends on has the
    // candidate's target. That is the candidate itself — BLD-20 forbids a
    // second pipeline from writing the same output table, so the old
    // `lag_depends_upstream` fixture (which did exactly that) is gone and the
    // reader depends on `candidate_depends` directly. The predicate excludes
    // the reader's own id, not the depended-on pipeline's, so this still
    // exercises the `EXISTS` clause.
    create_lag_reader_fixture(
        &pool,
        "lag_reader_depends",
        Some(tenant_a),
        "bronze.raw_depends_reader",
        "gold.depends_reader",
        Some(pipelines::TargetLag::Lag { minutes: 5 }),
        vec![candidate_depends.id.clone()],
    )
    .await;
    // A reader in another tenant: it does not count for the candidate.
    create_lag_reader_fixture(
        &pool,
        "lag_reader_other_tenant",
        Some(tenant_b),
        "silver.other_candidate",
        "gold.other_reader",
        Some(pipelines::TargetLag::Lag { minutes: 5 }),
        vec![],
    )
    .await;
    // A reader without a target lag: not a reader at all.
    create_lag_reader_fixture(
        &pool,
        "lag_reader_no_lag",
        Some(tenant_a),
        "silver.no_lag_candidate",
        "gold.no_lag_reader",
        None,
        vec![],
    )
    .await;

    // The self-reading row. The store refuses to create it — `create_pipeline`
    // and `set_target_lag` both refuse a lag pipeline that reads the table it
    // writes (BLD-2's write-time rule) — so the row the reader predicate's
    // `p.id != candidate_id` clause exists for is written directly, as a
    // bound UPDATE like [`set_pipeline_tenant`] above.
    sqlx::query("UPDATE pipeline_definition SET target_lag_seconds = 300 WHERE id = $1")
        .bind(&candidate_self.id)
        .execute(&pool)
        .await
        .expect("give the self-reading candidate a target lag");

    let cases = vec![
        CandidateCase {
            label: "read through source",
            id: candidate_source.id.clone(),
            target: candidate_source.target.clone(),
            tenant_id: Some(tenant_a),
            expected_readers: 1,
        },
        CandidateCase {
            label: "read through depends_on",
            id: candidate_depends.id.clone(),
            target: candidate_depends.target.clone(),
            tenant_id: Some(tenant_a),
            expected_readers: 1,
        },
        CandidateCase {
            label: "read by itself",
            id: candidate_self.id.clone(),
            target: candidate_self.target.clone(),
            tenant_id: Some(tenant_a),
            expected_readers: 0,
        },
        CandidateCase {
            label: "read only by another tenant",
            id: candidate_other_tenant.id.clone(),
            target: candidate_other_tenant.target.clone(),
            tenant_id: Some(tenant_a),
            expected_readers: 0,
        },
        CandidateCase {
            label: "without a tenant",
            id: candidate_null_tenant.id.clone(),
            target: candidate_null_tenant.target.clone(),
            tenant_id: None,
            expected_readers: 0,
        },
        CandidateCase {
            label: "read by nobody",
            id: candidate_unread.id.clone(),
            target: candidate_unread.target.clone(),
            tenant_id: Some(tenant_a),
            expected_readers: 0,
        },
        CandidateCase {
            label: "read only by a pipeline without a target lag",
            id: candidate_no_lag_reader.id.clone(),
            target: candidate_no_lag_reader.target.clone(),
            tenant_id: Some(tenant_a),
            expected_readers: 0,
        },
    ];
    let candidates: Vec<(&str, &str, Option<Uuid>)> = cases
        .iter()
        .map(|case| (case.id.as_str(), case.target.as_str(), case.tenant_id))
        .collect();

    let without_readers = pipelines::lag_pipelines_without_readers(&pool, &candidates)
        .await
        .expect("lag_pipelines_without_readers");

    for case in &cases {
        let count =
            pipelines::count_lag_pipelines_reading(&pool, &case.id, &case.target, case.tenant_id)
                .await
                .expect("count_lag_pipelines_reading");
        assert_eq!(
            count, case.expected_readers,
            "the per-row count for the candidate {}",
            case.label
        );
        // D2: the two answers must agree — a reader exists exactly when the
        // candidate is NOT in the batched "without readers" list.
        let batched_says_no_reader = without_readers.iter().any(|row| row == &case.id);
        assert_eq!(
            count > 0,
            !batched_says_no_reader,
            "the per-row count and the batched answer disagree for the candidate {}",
            case.label
        );
    }

    let mut expected_without: Vec<&str> = cases
        .iter()
        .filter(|case| case.expected_readers == 0)
        .map(|case| case.id.as_str())
        .collect();
    expected_without.sort_unstable();
    let mut actual_without = without_readers.clone();
    actual_without.sort_unstable();
    assert_eq!(
        actual_without, expected_without,
        "the batched answer names the wrong candidates"
    );
    Ok(())
}

/// BLD-2 plan D7: [`upstream_downstream_chain`] resolves the chain of downstream
/// pipelines deepest first so that the deepest dependency runs first.
#[sqlx::test(migrations = "../../migrations")]
async fn upstream_downstream_chain_orders_deepest_first(pool: PgPool) -> sqlx::Result<()> {
    let tenant_id = create_tenant(&pool, &tenant_input("chain-tenant"))
        .await
        .expect("tenant")
        .id
        .parse()
        .expect("uuid");

    // U2: bronze.raw -> silver.u2 (downstream)
    let mut u2_inp = input();
    u2_inp.name = "u2_pipe".to_owned();
    u2_inp.source_zone = "bronze".to_owned();
    u2_inp.source_table = "raw".to_owned();
    u2_inp.target_zone = "silver".to_owned();
    u2_inp.target_table = "u2".to_owned();
    u2_inp.target_lag = Some(pipelines::TargetLag::Downstream);
    u2_inp.tenant_id = Some(tenant_id);
    let u2 = pipelines::create_pipeline(&pool, &u2_inp, None)
        .await
        .expect("create u2");

    // U1: silver.u2 -> silver.u1 (downstream)
    let mut u1_inp = input();
    u1_inp.name = "u1_pipe".to_owned();
    u1_inp.source_zone = "silver".to_owned();
    u1_inp.source_table = "u2".to_owned();
    u1_inp.target_zone = "silver".to_owned();
    u1_inp.target_table = "u1".to_owned();
    u1_inp.target_lag = Some(pipelines::TargetLag::Downstream);
    u1_inp.tenant_id = Some(tenant_id);
    let u1 = pipelines::create_pipeline(&pool, &u1_inp, None)
        .await
        .expect("create u1");

    // P: silver.u1 -> gold.p (lag 10 minutes)
    let mut p_inp = input();
    p_inp.name = "p_pipe".to_owned();
    p_inp.source_zone = "silver".to_owned();
    p_inp.source_table = "u1".to_owned();
    p_inp.target_zone = "gold".to_owned();
    p_inp.target_table = "p".to_owned();
    p_inp.target_lag = Some(pipelines::TargetLag::Lag { minutes: 10 });
    p_inp.tenant_id = Some(tenant_id);
    let p = pipelines::create_pipeline(&pool, &p_inp, None)
        .await
        .expect("create p");

    let chain = pipelines::upstream_downstream_chain(&pool, &p)
        .await
        .expect("upstream_downstream_chain");
    assert_eq!(chain.len(), 2);
    assert_eq!(chain[0].id, u2.id, "deepest upstream (u2) must be first");
    assert_eq!(
        chain[1].id, u1.id,
        "intermediate upstream (u1) must be second"
    );
    Ok(())
}

/// BLD-2 review R1 BLOCKER 6: `upstream_downstream_chain` walks EVERY downstream
/// input, not just the first one.
#[sqlx::test(migrations = "../../migrations")]
async fn upstream_downstream_chain_walks_every_downstream_input(pool: PgPool) -> sqlx::Result<()> {
    let tenant_id = create_tenant(&pool, &tenant_input("multi-downstream-tenant"))
        .await
        .expect("tenant")
        .id
        .parse()
        .expect("uuid");

    // U1: bronze.orders -> silver.u1 (downstream)
    let mut u1_inp = input();
    u1_inp.name = "u1_downstream".to_owned();
    u1_inp.source_zone = "bronze".to_owned();
    u1_inp.source_table = "orders".to_owned();
    u1_inp.target_zone = "silver".to_owned();
    u1_inp.target_table = "u1".to_owned();
    u1_inp.target_lag = Some(pipelines::TargetLag::Downstream);
    u1_inp.tenant_id = Some(tenant_id);
    let u1 = pipelines::create_pipeline(&pool, &u1_inp, None)
        .await
        .expect("create u1");

    // U2: bronze.customers -> silver.u2 (downstream)
    let mut u2_inp = input();
    u2_inp.name = "u2_downstream".to_owned();
    u2_inp.source_zone = "bronze".to_owned();
    u2_inp.source_table = "customers".to_owned();
    u2_inp.target_zone = "silver".to_owned();
    u2_inp.target_table = "u2".to_owned();
    u2_inp.target_lag = Some(pipelines::TargetLag::Downstream);
    u2_inp.tenant_id = Some(tenant_id);
    let u2 = pipelines::create_pipeline(&pool, &u2_inp, None)
        .await
        .expect("create u2");

    // P reads silver.u1 as source AND silver.u2 via depends_on
    let mut p_inp = input();
    p_inp.name = "p_multi_reader".to_owned();
    p_inp.source_zone = "silver".to_owned();
    p_inp.source_table = "u1".to_owned();
    p_inp.target_zone = "gold".to_owned();
    p_inp.target_table = "p_gold".to_owned();
    p_inp.target_lag = Some(pipelines::TargetLag::Lag { minutes: 15 });
    p_inp.depends_on = vec![u2.id.clone()];
    p_inp.tenant_id = Some(tenant_id);
    let p = pipelines::create_pipeline(&pool, &p_inp, None)
        .await
        .expect("create p");

    let chain = pipelines::upstream_downstream_chain(&pool, &p)
        .await
        .expect("upstream_downstream_chain");
    assert_eq!(chain.len(), 2, "both downstream upstreams must be walked");
    let ids: Vec<&str> = chain.iter().map(|u| u.id.as_str()).collect();
    assert!(ids.contains(&u1.id.as_str()), "chain must include u1");
    assert!(ids.contains(&u2.id.as_str()), "chain must include u2");
    Ok(())
}

/// BLD-2 review R1 SHOULD-FIX 8: `update_pipeline` must run target-lag cycle check.
#[sqlx::test(migrations = "../../migrations")]
async fn update_pipeline_refuses_target_lag_cycle(pool: PgPool) -> sqlx::Result<()> {
    let tenant_id = create_tenant(&pool, &tenant_input("cycle-update-tenant"))
        .await
        .expect("tenant")
        .id
        .parse()
        .expect("uuid");

    // P1: bronze.raw -> silver.p1 (lag 10m)
    let mut p1_inp = input();
    p1_inp.name = "p1_lag".to_owned();
    p1_inp.source_zone = "bronze".to_owned();
    p1_inp.source_table = "raw".to_owned();
    p1_inp.target_zone = "silver".to_owned();
    p1_inp.target_table = "p1".to_owned();
    p1_inp.target_lag = Some(pipelines::TargetLag::Lag { minutes: 10 });
    p1_inp.tenant_id = Some(tenant_id);
    let p1 = pipelines::create_pipeline(&pool, &p1_inp, None)
        .await
        .expect("create p1");

    // P2: silver.p1 -> silver.p2 (downstream)
    let mut p2_inp = input();
    p2_inp.name = "p2_down".to_owned();
    p2_inp.source_zone = "silver".to_owned();
    p2_inp.source_table = "p1".to_owned();
    p2_inp.target_zone = "silver".to_owned();
    p2_inp.target_table = "p2".to_owned();
    p2_inp.target_lag = Some(pipelines::TargetLag::Downstream);
    p2_inp.tenant_id = Some(tenant_id);
    let _p2 = pipelines::create_pipeline(&pool, &p2_inp, None)
        .await
        .expect("create p2");

    // Updating P1 to read from silver.p2 creates a cycle: P1 -> P2 -> P1!
    // Only the SOURCE changes (bronze.raw -> silver.p2); every other field
    // keeps what P1 was created with, read from the input rather than from
    // the stored `Pipeline`, which carries the flattened `source`/`target`
    // strings rather than the zone/table parts `UpdatePipelineInput` takes.
    let update_input = pipelines::UpdatePipelineInput {
        published: None,
        on_column_change: None,
        incremental_strategy: "append".to_owned(),
        partition_granularity: "day".to_owned(),
        lookback_hours: 0,
        inputs: Vec::new(),
        steps: Vec::new(),
        run_as: pipelines::RunAsChange::Keep,
        kind: p1.kind,
        source_zone: "silver".to_owned(),
        source_table: "p2".to_owned(),
        target_zone: p1_inp.target_zone.clone(),
        target_table: p1_inp.target_table.clone(),
        schedule: p1.schedule,
        description: p1.description,
        incremental_column: p1_inp.incremental_column.clone(),
        fbic_enabled: p1_inp.fbic_enabled,
        transforms: p1_inp.transforms.clone(),
        owner: p1_inp.owner.clone(),
        max_retries: Some(p1.max_retries),
        depends_on: None,
        connector_id: pipelines::ConnectorChange::Keep,
    };
    let err = pipelines::update_pipeline(&pool, &p1.id, &update_input, None)
        .await
        .expect_err("cycle update must be refused");
    assert!(
        matches!(
            err,
            lakehouse_store::StoreError::Validation(ref msg) if msg.contains("cycle")
        ),
        "expected cycle validation error, got: {err:?}"
    );
    Ok(())
}

/// BLD-1 / D1: `changed_by` is a PRINCIPAL id, and `PrincipalId::uuid()`
/// returns one for a service identity too — which has no `app_user` row.
/// The foreign key would reject such a pipeline's own author, so the
/// backfill's `EXISTS (SELECT 1 FROM app_user …)` guard must leave it NULL
/// rather than fail the migration. `service-…` mirrors the uuid shape a
/// service identity carries.
#[sqlx::test(migrations = "../../migrations")]
async fn backfill_skips_a_created_version_written_by_a_non_user(pool: PgPool) -> sqlx::Result<()> {
    let not_a_user = Uuid::from_u128(0x5eed_0000_0000_0000_0000_0000_0000_0001);
    let created = pipelines::create_pipeline(&pool, &input(), Some(not_a_user))
        .await
        .expect("create pipeline");

    sqlx::query(migration_0076_backfill())
        .execute(&pool)
        .await?;

    let stored = pipelines::get_pipeline(&pool, &created.id)
        .await
        .expect("read pipeline")
        .expect("the pipeline row exists");
    assert_eq!(
        stored.run_as, None,
        "a `changed_by` that is not an app_user row must not become `run_as`"
    );
    Ok(())
}

/// BLD-1 / D1: an edit does not change the author. `update_pipeline` never
/// writes `run_as`, so a pipeline edited by somebody else still reads as
/// the person who created it.
#[sqlx::test(migrations = "../../migrations")]
async fn update_leaves_the_author_alone(pool: PgPool) -> sqlx::Result<()> {
    let author = seed_user(&pool, "run-as-update@example.com").await;
    let created = pipelines::create_pipeline(
        &pool,
        &CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            run_as: Some(author),
            ..input()
        },
        Some(author),
    )
    .await
    .expect("create pipeline");
    assert_eq!(created.run_as, Some(author));

    let edited = pipelines::update_pipeline(&pool, &created.id, &update_input_for(&created), None)
        .await
        .expect("update pipeline")
        .expect("pipeline exists");
    assert_eq!(
        edited.run_as,
        Some(author),
        "editing a pipeline must not reassign who it reads as"
    );
    Ok(())
}

/// BLD-2 review R4 SHOULD-FIX 1 (and R3 BLOCKER 2 / decision R12): the ONE
/// function that takes the lag-state locks owns the id order, and every
/// caller observes the same snapshot however it collected the chain.
///
/// What this test pins, exactly: the returned map is keyed in sorted order
/// from unsorted input, and a row that was never checked maps to `None`.
/// What it cannot pin: the order the locks were TAKEN in — the keys come
/// out of a `BTreeMap`, which is sorted whether this function sorts or not.
/// The two tests below are the ones that can fail if the sort or the dedup
/// is removed (`BLD-2 review R5 SHOULD-FIX 3`).
#[sqlx::test(migrations = "../../migrations")]
async fn lock_lag_states_ordered_returns_states_keyed_in_sorted_order_from_unsorted_ids(
    pool: PgPool,
) -> sqlx::Result<()> {
    for id in ["pl-z", "pl-a", "pl-m"] {
        let mut inp = input();
        inp.id = Some(id.to_owned());
        inp.name = id.to_owned();
        pipelines::create_pipeline(&pool, &inp, None)
            .await
            .expect("create pipeline");
    }

    let mut conn = pool.acquire().await?;
    let ids = vec!["pl-z".to_owned(), "pl-a".to_owned(), "pl-m".to_owned()];
    let locked = pipelines::lock_lag_states_ordered(&mut conn, &ids, None)
        .await
        .expect("lock ordered");
    let keys: Vec<&String> = locked.keys().collect();
    assert_eq!(
        keys,
        vec![&"pl-a".to_owned(), &"pl-m".to_owned(), &"pl-z".to_owned()],
        "the locked snapshot is keyed in sorted order from unsorted input"
    );
    // The three rows were missing-INSERTed and never checked: the locked
    // snapshot reports them as "no state yet", not as something measured.
    assert!(
        locked.values().all(std::option::Option::is_none),
        "never-checked rows map to None"
    );
    Ok(())
}

/// Records every row the missing-row INSERTs attempt, in attempt order. A
/// `BEFORE INSERT` row trigger fires for a row an `ON CONFLICT DO NOTHING`
/// then discards too, so a duplicated id is visible here as a second
/// attempt — which is the whole point: the returned `BTreeMap` collapses a
/// duplicate either way, so nothing downstream of the map can show that the
/// function dropped one.
async fn install_insert_attempt_probe(pool: &PgPool) -> sqlx::Result<()> {
    sqlx::query(
        "CREATE TABLE insert_attempt_probe (\
             ordinal BIGSERIAL PRIMARY KEY, pipeline_id TEXT NOT NULL)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE FUNCTION record_insert_attempt() RETURNS trigger AS $$ \
         BEGIN INSERT INTO insert_attempt_probe (pipeline_id) VALUES (NEW.pipeline_id); \
         RETURN NEW; \
         END $$ LANGUAGE plpgsql",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TRIGGER insert_attempt_probe_trigger BEFORE INSERT ON pipeline_lag_state \
         FOR EACH ROW EXECUTE FUNCTION record_insert_attempt()",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// BLD-2 review R5 SHOULD-FIX 3: the sort AND the dedup, observed instead
/// of inferred. This fails if either is removed: unsorted input plus a
/// duplicated id comes out as `pl-a, pl-m, pl-z` inserted once each, in
/// that order. With the sort removed the attempts arrive `pl-z, pl-a,
/// pl-m, pl-a`; with the dedup removed `pl-a` is attempted twice.
#[sqlx::test(migrations = "../../migrations")]
async fn lock_lag_states_ordered_attempts_each_missing_row_once_in_sorted_order(
    pool: PgPool,
) -> sqlx::Result<()> {
    for id in ["pl-z", "pl-a", "pl-m"] {
        let mut inp = input();
        inp.id = Some(id.to_owned());
        inp.name = id.to_owned();
        pipelines::create_pipeline(&pool, &inp, None)
            .await
            .expect("create pipeline");
    }
    install_insert_attempt_probe(&pool).await?;

    let mut conn = pool.acquire().await?;
    let ids = vec![
        "pl-z".to_owned(),
        "pl-a".to_owned(),
        "pl-m".to_owned(),
        "pl-a".to_owned(),
    ];
    let locked = pipelines::lock_lag_states_ordered(&mut conn, &ids, None)
        .await
        .expect("lock ordered");

    let attempts: Vec<String> =
        sqlx::query_scalar("SELECT pipeline_id FROM insert_attempt_probe ORDER BY ordinal")
            .fetch_all(&pool)
            .await?;
    assert_eq!(
        attempts,
        vec!["pl-a".to_owned(), "pl-m".to_owned(), "pl-z".to_owned()],
        "the missing-row INSERTs run sorted, and a duplicated id is attempted once"
    );
    assert_eq!(
        locked.len(),
        3,
        "one entry per DISTINCT id, not one per input slot: {locked:?}"
    );
    Ok(())
}

/// BLD-2 review R5 SHOULD-FIX 3: the row locks are taken in sorted order,
/// which is the property the deadlock-freedom of the check rests on — and
/// it is what the returned map cannot show. One connection holds `pl-a`
/// (`SELECT … FOR UPDATE`, committed rows so a bare lock is enough), the
/// walk runs on a second connection with the ids in the order
/// `pl-z, pl-a, pl-m`, and a third connection asks for `pl-z` while the
/// walk is waiting.
///
/// A sorted walk asks for `pl-a` first and never reaches `pl-z`, so the
/// probe is granted; a walk that took the ids in the order it was given
/// holds `pl-z` on its way to `pl-a` and the probe times out (measured:
/// this test fails with exactly that `55P03` when the ids are locked one
/// statement at a time in input order). The walk ending on its own
/// `lock_timeout` is what proves it really was blocked rather than done.
///
/// What this does NOT pin, measured: the order is today enforced by the
/// statement's own `ORDER BY pipeline_id` (and by the primary key's scan
/// order), so dropping the Rust-side sort alone still locks in sorted order
/// — see the trigger test above, which is the one that fails without the
/// sort, because the INSERT loop has no `ORDER BY` to save it.
///
/// Times: the sleep plus the walk's own lock timeout.
#[sqlx::test(migrations = "../../migrations")]
async fn lock_lag_states_ordered_waits_for_the_first_sorted_id_before_locking_a_later_one(
    pool: PgPool,
) -> sqlx::Result<()> {
    for id in ["pl-z", "pl-a", "pl-m"] {
        let mut inp = input();
        inp.id = Some(id.to_owned());
        inp.name = id.to_owned();
        pipelines::create_pipeline(&pool, &inp, None)
            .await
            .expect("create pipeline");
    }
    // Committed rows, so the holder can lock one without the helper.
    let mut setup = pool.acquire().await?;
    for id in ["pl-a", "pl-m", "pl-z"] {
        sqlx::query(
            "INSERT INTO pipeline_lag_state (pipeline_id, tenant_id) VALUES ($1, NULL) \
             ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .execute(&mut *setup)
        .await?;
    }
    drop(setup);

    let mut holder = pool.acquire().await?;
    sqlx::query("BEGIN").execute(&mut *holder).await?;
    sqlx::query("SELECT pipeline_id FROM pipeline_lag_state WHERE pipeline_id = 'pl-a' FOR UPDATE")
        .execute(&mut *holder)
        .await?;

    let mut walker = pool.acquire().await?;
    sqlx::query("BEGIN").execute(&mut *walker).await?;
    // Longer than the probe's sleep below, so the walk is still waiting
    // when the probe asks.
    sqlx::query("SET LOCAL lock_timeout = '4s'")
        .execute(&mut *walker)
        .await?;

    let mut prober = pool.acquire().await?;
    sqlx::query("BEGIN").execute(&mut *prober).await?;
    sqlx::query("SET LOCAL lock_timeout = '300ms'")
        .execute(&mut *prober)
        .await?;

    let walk = async {
        let ids = vec!["pl-z".to_owned(), "pl-a".to_owned(), "pl-m".to_owned()];
        pipelines::lock_lag_states_ordered(&mut walker, &ids, None).await
    };
    let probe = async {
        // Server-side sleep: no timer on this crate's tokio features, and
        // it holds no lock while it waits.
        sqlx::query("SELECT pg_sleep(1)")
            .execute(&mut *prober)
            .await?;
        sqlx::query(
            "SELECT pipeline_id FROM pipeline_lag_state WHERE pipeline_id = 'pl-z' FOR UPDATE",
        )
        .execute(&mut *prober)
        .await
    };
    let (walked, probed) = tokio::join!(walk, probe);

    probed.expect("pl-z must still be free: a sorted walk waits on pl-a before it gets to pl-z");
    assert!(
        matches!(
            &walked,
            Err(StoreError::Database(sqlx::Error::Database(db)))
                if db.code().as_deref() == Some("55P03")
        ),
        "the walk must still be waiting on the held pl-a, not finished: {walked:?}"
    );

    for conn in [&mut holder, &mut walker, &mut prober] {
        let _ = sqlx::query("ROLLBACK").execute(&mut **conn).await;
    }
    Ok(())
}

/// BLD-22 review fix (SHOULD-FIX S4): `read_lag_states_ordered_conn` works
/// inside a `READ ONLY` transaction without inserting placeholder rows or
/// taking `FOR UPDATE` locks, and returns the exact same map shape as
/// `lock_lag_states_ordered` so Phase 3 can compare them directly.
#[sqlx::test(migrations = "../../migrations")]
async fn read_lag_states_ordered_conn_is_read_only_and_matches_lock_snapshot(
    pool: PgPool,
) -> sqlx::Result<()> {
    for id in ["pl-z", "pl-a"] {
        let mut inp = input();
        inp.id = Some(id.to_owned());
        inp.name = id.to_owned();
        pipelines::create_pipeline(&pool, &inp, None)
            .await
            .expect("create pipeline");
    }

    let now = time::OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(10_000);
    pipelines::upsert_lag_state(
        &pool,
        &pipelines::LagStateUpdate {
            pipeline_id: "pl-a".to_owned(),
            tenant_id: None,
            consumed_tokens: Some(serde_json::json!({"bronze.orders": "snap-1"})),
            consumed_at: Some(now),
            pending_since: None,
            requested_run_key: None,
            requested_tokens: None,
            requested_at: None,
            request_attempt: 0,
            last_check_at: now,
            last_status: "met".to_owned(),
            behind_streak: 0,
        },
    )
    .await
    .expect("seed pl-a lag state");

    let ids = vec!["pl-z".to_owned(), "pl-a".to_owned(), "pl-a".to_owned()];

    let mut read_tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION READ ONLY")
        .execute(&mut *read_tx)
        .await?;
    let snapshot = pipelines::read_lag_states_ordered_conn(&mut read_tx, &ids)
        .await
        .expect("read-only snapshot succeeds");
    read_tx.commit().await?;

    // Plain read must NOT have inserted a placeholder row for `pl-z`.
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM pipeline_lag_state WHERE pipeline_id = 'pl-z'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(count, 0, "read-only snapshot must not seed missing rows");

    let keys: Vec<&str> = snapshot.keys().map(String::as_str).collect();
    assert_eq!(keys, vec!["pl-a", "pl-z"]);
    assert!(snapshot["pl-a"].is_some());
    assert!(snapshot["pl-z"].is_none());

    // Re-locking in Phase 3 via `lock_lag_states_ordered` yields an equal map.
    let mut write_tx = pool.begin().await?;
    let locked = pipelines::lock_lag_states_ordered(&mut write_tx, &ids, None)
        .await
        .expect("lock snapshot succeeds");
    assert_eq!(locked, snapshot);
    write_tx.rollback().await?;
    Ok(())
}

// ── BLD-1 part 1 D1/D3/D13: inputs, steps and input_tables ────────────

/// The `input_tables` column, read raw: D11's readers use exactly this
/// value, so a test that only looked at `get_definition`'s decoded shape
/// would not prove it was written.
async fn input_tables_of(pool: &PgPool, id: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT input_tables FROM pipeline_definition WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// D3: a create through today's three fields becomes one input and one
/// `transform` step, and the store writes `source`, `transforms` and
/// `input_tables` from that one definition.
#[sqlx::test(migrations = "../../migrations")]
async fn a_legacy_create_becomes_one_input_and_one_transform_step(
    pool: PgPool,
) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create should succeed");
    let definition = pipelines::get_definition(&pool, &created.id)
        .await
        .expect("get_definition should succeed")
        .expect("definition should exist");

    assert_eq!(
        definition.inputs,
        vec![pipelines::PipelineInput {
            name: "orders".to_owned(),
            zone: "bronze".to_owned(),
            table: "orders".to_owned(),
        }],
        "the table name becomes the input name"
    );
    assert_eq!(
        definition.steps,
        vec![pipelines::PipelineStep::Transform {
            name: "transformed".to_owned(),
            reads: "orders".to_owned(),
            transforms: vec![
                "dedupe(order_id)".to_owned(),
                "select(order_id,total)".to_owned()
            ],
        }]
    );
    assert_eq!(definition.source_zone, "bronze");
    assert_eq!(definition.source_table, "orders");
    assert_eq!(
        input_tables_of(&pool, &created.id).await,
        vec!["bronze.orders".to_owned()],
        "a pipeline that reads one table is a reader of exactly that table"
    );
    Ok(())
}

/// D3: a create with no transforms has one input and no steps — the plain
/// copy today's wizard produced.
#[sqlx::test(migrations = "../../migrations")]
async fn a_legacy_create_without_transforms_has_one_input_and_no_steps(
    pool: PgPool,
) -> sqlx::Result<()> {
    let mut plain = input();
    plain.transforms = Vec::new();
    let created = pipelines::create_pipeline(&pool, &plain, None)
        .await
        .expect("create should succeed");
    let definition = pipelines::get_definition(&pool, &created.id)
        .await
        .expect("get_definition should succeed")
        .expect("definition should exist");

    assert_eq!(definition.inputs.len(), 1);
    assert_eq!(
        definition.steps,
        [] as [pipelines::PipelineStep; 0],
        "no transforms means no steps"
    );
    Ok(())
}

/// D13 and AGENTS.md rule 2: the migration's backfill and the store's own
/// rule are the SAME rule, and this is what proves it — the SQL functions
/// the migration's `UPDATE` uses are called directly on the same fixtures
/// the Rust function sees.
#[sqlx::test(migrations = "../../migrations")]
async fn the_migration_backfill_matches_the_store_rule(pool: PgPool) -> sqlx::Result<()> {
    // R1-B4's fixtures: a plain location; one with no dot (an empty zone, the
    // table as the whole location); one with two (the table keeps the rest);
    // a name that is not a usable identifier; and a table named `Transformed`,
    // whose step must avoid it without regard to case.
    let fixtures = [
        ("bronze.orders", vec!["dedupe(id)".to_owned()]),
        ("silver.orders_clean", Vec::new()),
        ("orders", vec!["select(id)".to_owned()]),
        ("serving.sales.orders", vec!["select(id)".to_owned()]),
        ("__reserved.table", vec!["select(id)".to_owned()]),
        ("2024.orders", Vec::new()),
        ("bronze.transformed", vec!["select(id)".to_owned()]),
        ("bronze.Transformed", vec!["select(id)".to_owned()]),
    ];
    for (location, transforms) in fixtures {
        // The same split the store uses (`split_zone_table`): at the first
        // dot, an empty zone for a location with none.
        let (zone, table) = location
            .split_once('.')
            .map_or(("", location), |(zone, table)| (zone, table));
        let expected = pipelines::legacy_definition(zone, table, &transforms);

        let (input_json, steps_json): (serde_json::Value, serde_json::Value) = sqlx::query_as(
            "SELECT jsonb_build_array(pipeline_legacy_input($1)), \
             pipeline_legacy_steps($1, $2)",
        )
        .bind(location)
        .bind(serde_json::json!(transforms))
        .fetch_one(&pool)
        .await?;

        let sql_inputs: Vec<pipelines::PipelineInput> = serde_json::from_value(input_json).unwrap();
        let sql_steps: Vec<pipelines::PipelineStep> = serde_json::from_value(steps_json).unwrap();
        assert_eq!(
            (sql_inputs, sql_steps),
            expected,
            "the migration and the store disagree for {location}"
        );
    }
    Ok(())
}

/// D3: a table name that is not a usable name becomes `input_1`, so a
/// pipeline still has a name its steps can read.
#[sqlx::test(migrations = "../../migrations")]
async fn a_table_name_that_is_not_a_usable_name_becomes_input_1(pool: PgPool) -> sqlx::Result<()> {
    let mut reserved = input();
    reserved.source_table = "__reserved".to_owned();
    let created = pipelines::create_pipeline(&pool, &reserved, None)
        .await
        .expect("create should succeed");
    let definition = pipelines::get_definition(&pool, &created.id)
        .await
        .expect("get_definition should succeed")
        .expect("definition should exist");
    assert_eq!(definition.inputs[0].name, "input_1");
    assert_eq!(definition.inputs[0].table, "__reserved");
    Ok(())
}

/// R1-B4: the migration's backfill itself, run over rows inserted in the
/// legacy shape (the state every row was in when `0140` ran), equals D3's
/// rule — and a row that already has a definition is left alone, which is the
/// "running it again is a no-op" claim the comment makes.
#[sqlx::test(migrations = "../../migrations")]
async fn the_migration_backfill_fills_legacy_rows_and_skips_defined_ones(
    pool: PgPool,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO pipeline_definition \
            (id, name, kind, status, owner, source, target, schedule, transforms) \
         VALUES ('pl-b4-dotted', 'b4-dotted', 'batch', 'draft', 'o', \
                 'serving.sales.orders', 'silver.t', 'manual', '[]'::jsonb), \
                ('pl-b4-transformed', 'b4-transformed', 'batch', 'draft', 'o', \
                 'bronze.Transformed', 'silver.t', 'manual', '[\"select(id)\"]'::jsonb), \
                ('pl-b4-nodot', 'b4-nodot', 'batch', 'draft', 'o', \
                 'orders', 'silver.t', 'manual', '[]'::jsonb)",
    )
    .execute(&pool)
    .await?;

    sqlx::query("SELECT pipeline_backfill_legacy_definition()")
        .execute(&pool)
        .await?;

    for (id, location, transforms) in [
        ("pl-b4-dotted", "serving.sales.orders", Vec::<String>::new()),
        (
            "pl-b4-transformed",
            "bronze.Transformed",
            vec!["select(id)".to_owned()],
        ),
        ("pl-b4-nodot", "orders", Vec::new()),
    ] {
        let (zone, table) = location
            .split_once('.')
            .map_or(("", location), |(zone, table)| (zone, table));
        let definition = pipelines::get_definition(&pool, id)
            .await
            .expect("get_definition")
            .expect("the row exists");
        assert_eq!(
            (definition.inputs, definition.steps),
            pipelines::legacy_definition(zone, table, &transforms),
            "the migration and the store disagree for {location}"
        );
        assert_eq!(
            input_tables_of(&pool, id).await,
            vec![location.to_owned()],
            "input_tables is the whole location, not its two split parts"
        );
    }
    Ok(())
}

/// D13: a snapshot written before `inputs`/`steps` existed still reads (the
/// serde default) and restores to D3's shape — the same shape the migration
/// gave that version's live row.
#[sqlx::test(migrations = "../../migrations")]
async fn an_old_snapshot_without_inputs_restores_to_the_legacy_shape(
    pool: PgPool,
) -> sqlx::Result<()> {
    let old = serde_json::json!({
        "kind": "incremental",
        "sourceZone": "bronze",
        "sourceTable": "orders",
        "incrementalColumn": null,
        "transforms": ["dedupe(order_id)"],
        "fbicEnabled": false,
        "targetZone": "silver",
        "targetTable": "orders_clean",
        "schedule": "manual",
        "owner": "Current user",
        "description": null,
        "maxRetries": 2,
        "dependsOn": [],
        "name": "orders_hourly_rollup",
        "status": "draft"
    });
    let snapshot: pipelines::PipelineDefinitionSnapshot = serde_json::from_value(old).unwrap();
    assert!(
        snapshot.inputs.is_empty(),
        "an old snapshot carries no inputs"
    );

    let (inputs, steps) = pipelines::snapshot_definition(&snapshot);
    assert_eq!(
        (inputs, steps),
        pipelines::legacy_definition("bronze", "orders", &["dedupe(order_id)".to_owned()])
    );
    // Nothing about this test needs the pool; `#[sqlx::test]` is used so the
    // migrations (and therefore the backfill) are the ones this branch has.
    let _ = &pool;
    Ok(())
}

/// D13: a row whose `inputs` was never filled (a backfill that missed it)
/// still reads as one input, because the store falls back to the same rule
/// instead of reporting a pipeline with no inputs at all.
#[sqlx::test(migrations = "../../migrations")]
async fn a_row_with_no_stored_inputs_reads_as_the_legacy_shape(pool: PgPool) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create should succeed");
    sqlx::query("UPDATE pipeline_definition SET inputs = '[]', steps = '[]' WHERE id = $1")
        .bind(&created.id)
        .execute(&pool)
        .await?;
    let definition = pipelines::get_definition(&pool, &created.id)
        .await
        .expect("get_definition should succeed")
        .expect("definition should exist");
    assert_eq!(definition.inputs.len(), 1);
    assert_eq!(definition.inputs[0].name, "orders");
    assert_eq!(definition.steps.len(), 1);
    Ok(())
}

/// D3/D11: an update that carries the new shape rewrites `source`,
/// `transforms` and `input_tables` together, so the target-lag readers and
/// the orchestrator cannot see the old definition.
#[sqlx::test(migrations = "../../migrations")]
async fn an_update_carrying_inputs_and_steps_rewrites_every_legacy_column(
    pool: PgPool,
) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create should succeed");
    let mut update = pipelines::UpdatePipelineInput {
        published: None,
        on_column_change: None,
        incremental_strategy: "append".to_owned(),
        partition_granularity: "day".to_owned(),
        lookback_hours: 0,
        inputs: Vec::new(),
        steps: Vec::new(),
        run_as: pipelines::RunAsChange::Keep,
        ..update_input_for(&created)
    };
    update.inputs = vec![
        pipelines::PipelineInput {
            name: "orders".to_owned(),
            zone: "bronze".to_owned(),
            table: "orders".to_owned(),
        },
        pipelines::PipelineInput {
            name: "customers".to_owned(),
            zone: "silver".to_owned(),
            table: "customers".to_owned(),
        },
    ];
    update.steps = vec![pipelines::PipelineStep::Sql {
        name: "joined".to_owned(),
        sql: "SELECT * FROM orders".to_owned(),
    }];
    let updated = pipelines::update_pipeline(&pool, &created.id, &update, None)
        .await
        .expect("update should succeed")
        .expect("the pipeline exists");

    assert_eq!(
        updated.source, "bronze.orders",
        "source stays the first input"
    );
    let definition = pipelines::get_definition(&pool, &created.id)
        .await
        .expect("get_definition should succeed")
        .expect("definition should exist");
    assert_eq!(definition.inputs.len(), 2);
    assert_eq!(
        definition.transforms,
        Vec::<String>::new(),
        "a multi-input pipeline is not one input and one transform step"
    );
    assert_eq!(
        input_tables_of(&pool, &created.id).await,
        vec!["bronze.orders".to_owned(), "silver.customers".to_owned()]
    );
    Ok(())
}

// ── BLD-16 (BLD-1 part 2) / J1, J2: the three new step kinds ───────────

/// The join JSON of the plan's J2 example, byte for byte the shape the API
/// contract (section 4) defines.
fn j2_join_json() -> serde_json::Value {
    serde_json::json!({
        "name": "joined", "kind": "join",
        "left": "orders", "right": "customers", "joinType": "left",
        "on": [ { "left": "customer_id", "right": "id" } ],
        "columns": [
            { "side": "left",  "column": "order_id" },
            { "side": "left",  "column": "amount" },
            { "side": "right", "column": "country" },
            { "side": "right", "column": "id", "name": "customer_ref" }
        ]
    })
}

/// J2: the stored shape is strings and lists of strings with serde defaults,
/// and it round-trips through the API's own JSON shape — no second mapping
/// can drift between what a route accepted and what the column holds.
#[test]
fn a_join_step_round_trips_through_json_in_the_api_shape() {
    let step: pipelines::PipelineStep =
        serde_json::from_value(j2_join_json()).expect("J2's join JSON decodes");
    assert_eq!(
        step,
        pipelines::PipelineStep::Join {
            name: "joined".to_owned(),
            left: "orders".to_owned(),
            right: "customers".to_owned(),
            join_type: "left".to_owned(),
            on: vec![pipelines::JoinPair {
                left: "customer_id".to_owned(),
                right: "id".to_owned(),
            }],
            columns: vec![
                pipelines::JoinColumn {
                    side: "left".to_owned(),
                    column: "order_id".to_owned(),
                    name: String::new(),
                },
                pipelines::JoinColumn {
                    side: "left".to_owned(),
                    column: "amount".to_owned(),
                    name: String::new(),
                },
                pipelines::JoinColumn {
                    side: "right".to_owned(),
                    column: "country".to_owned(),
                    name: String::new(),
                },
                pipelines::JoinColumn {
                    side: "right".to_owned(),
                    column: "id".to_owned(),
                    name: "customer_ref".to_owned(),
                },
            ],
        }
    );
    // An output column with no name holds `""` (the default) and serializes
    // without the key, so the wire value round-trips exactly.
    assert_eq!(
        serde_json::to_value(&step).expect("serializes"),
        j2_join_json()
    );
}

/// J2: the aggregate JSON of the plan's example, decoded to the typed shape
/// and encoded back to the same JSON value — a measure with no column keeps
/// its `""` (skipped on serialize), and `having`/`havingMatch` ride along.
#[test]
fn an_aggregate_step_round_trips_through_json_in_the_api_shape() {
    let json = serde_json::json!({
        "name": "by_country", "kind": "aggregate", "reads": "joined",
        "groupBy": ["country"],
        "measures": [
            { "function": "sum",   "column": "amount", "name": "revenue" },
            { "function": "count", "name": "order_count" }
        ],
        "havingMatch": "all",
        "having": [ { "column": "revenue", "operator": ">", "value": "1000" } ]
    });
    let step: pipelines::PipelineStep =
        serde_json::from_value(json.clone()).expect("the aggregate JSON decodes");
    assert_eq!(
        step,
        pipelines::PipelineStep::Aggregate {
            name: "by_country".to_owned(),
            reads: "joined".to_owned(),
            group_by: vec!["country".to_owned()],
            measures: vec![
                pipelines::Measure {
                    function: "sum".to_owned(),
                    column: "amount".to_owned(),
                    name: "revenue".to_owned(),
                },
                pipelines::Measure {
                    function: "count".to_owned(),
                    column: String::new(),
                    name: "order_count".to_owned(),
                },
            ],
            having_match: "all".to_owned(),
            having: vec![pipelines::StepCondition {
                column: "revenue".to_owned(),
                operator: ">".to_owned(),
                value: "1000".to_owned(),
            }],
        }
    );
    assert_eq!(serde_json::to_value(&step).expect("serializes"), json);
}

/// J2: the filter's mode lives under the `match` key (not `matchMode`), so a
/// step stored with "any" keeps it through a save from a console that knows
/// the kind (J1's reason for a kind of its own).
#[test]
fn a_filter_step_reads_match_from_the_match_key() {
    let json = serde_json::json!({
        "name": "big_or_local", "kind": "filter", "reads": "by_country",
        "match": "any",
        "conditions": [
            { "column": "revenue", "operator": ">=", "value": "5000" },
            { "column": "country", "operator": "=",  "value": "ID" }
        ]
    });
    let step: pipelines::PipelineStep =
        serde_json::from_value(json.clone()).expect("the filter JSON decodes");
    assert_eq!(
        step,
        pipelines::PipelineStep::Filter {
            name: "big_or_local".to_owned(),
            reads: "by_country".to_owned(),
            match_mode: "any".to_owned(),
            conditions: vec![
                pipelines::StepCondition {
                    column: "revenue".to_owned(),
                    operator: ">=".to_owned(),
                    value: "5000".to_owned(),
                },
                pipelines::StepCondition {
                    column: "country".to_owned(),
                    operator: "=".to_owned(),
                    value: "ID".to_owned(),
                },
            ],
        }
    );
    assert_eq!(serde_json::to_value(&step).expect("serializes"), json);
}

/// J2: every field has `#[serde(default)]`, so a step that names a new kind
/// but carries none of its fields decodes with empty ones — the compiler, not
/// serde, refuses it with a path (D7).
#[test]
fn a_new_kind_with_missing_fields_decodes_with_empty_fields() {
    let step: pipelines::PipelineStep =
        serde_json::from_value(serde_json::json!({"name": "j", "kind": "join"}))
            .expect("a bare join decodes with empty fields");
    assert_eq!(
        step,
        pipelines::PipelineStep::Join {
            name: "j".to_owned(),
            left: String::new(),
            right: String::new(),
            join_type: String::new(),
            on: Vec::new(),
            columns: Vec::new(),
        }
    );
}

/// The `steps` JSONB column holds the new kinds with no migration (the
/// column has no check on `kind`), and `get_definition` reads back exactly
/// what `create_pipeline` wrote.
#[sqlx::test(migrations = "../../migrations")]
async fn a_definition_with_a_join_step_is_stored_and_read_back(pool: PgPool) -> sqlx::Result<()> {
    let mut body = input();
    body.inputs = vec![
        pipelines::PipelineInput {
            name: "orders".to_owned(),
            zone: "silver".to_owned(),
            table: "orders".to_owned(),
        },
        pipelines::PipelineInput {
            name: "customers".to_owned(),
            zone: "silver".to_owned(),
            table: "customers".to_owned(),
        },
    ];
    body.steps = vec![serde_json::from_value(j2_join_json()).expect("J2's join decodes")];
    let created = pipelines::create_pipeline(&pool, &body, None)
        .await
        .expect("create should succeed");
    let definition = pipelines::get_definition(&pool, &created.id)
        .await
        .expect("get_definition should succeed")
        .expect("definition should exist");
    assert_eq!(definition.steps, body.steps);
    Ok(())
}

/// J1: `definition_columns`' `_` arm gives a new kind no `transforms`, so
/// the legacy column cannot describe part of a join as if it were the whole
/// pipeline (D3's reason for the narrow arm).
#[test]
fn a_definition_with_a_new_kind_writes_no_legacy_transforms() {
    let inputs = vec![pipelines::PipelineInput {
        name: "orders".to_owned(),
        zone: "silver".to_owned(),
        table: "orders".to_owned(),
    }];
    let join: pipelines::PipelineStep =
        serde_json::from_value(j2_join_json()).expect("J2's join decodes");
    let columns = pipelines::definition_columns(&inputs, &[join], &[]);
    assert_eq!(columns.transforms, Vec::<String>::new());
}

// ── BLD-1 part 1 D11: target lag follows every input ─────────────────

/// A pipeline whose definition reads `inputs`, created in `tenant`, with an
/// optional target lag.
async fn lag_pipeline_with_inputs(
    pool: &PgPool,
    name: &str,
    tenant_id: Uuid,
    inputs: &[(&str, &str)],
    target: (&str, &str),
    target_lag: Option<pipelines::TargetLag>,
) -> pipelines::Pipeline {
    let mut create = input();
    create.name = name.to_owned();
    create.inputs = inputs
        .iter()
        .enumerate()
        .map(|(index, (zone, table))| pipelines::PipelineInput {
            name: format!("in_{index}"),
            zone: (*zone).to_owned(),
            table: (*table).to_owned(),
        })
        .collect();
    create.steps = Vec::new();
    create.transforms = Vec::new();
    create.target_zone = target.0.to_owned();
    create.target_table = target.1.to_owned();
    create.tenant_id = Some(tenant_id);
    create.target_lag = target_lag;
    create.depends_on = Vec::new();
    pipelines::create_pipeline(pool, &create, None)
        .await
        .expect("create the lag fixture")
}

/// D11: a pipeline with two inputs is a reader of BOTH producers' targets —
/// `lag_reader_predicate` asks the `input_tables` column, not the single
/// `source`.
#[sqlx::test(migrations = "../../migrations")]
async fn a_two_input_pipeline_reads_both_producers(pool: PgPool) -> sqlx::Result<()> {
    let tenant: Uuid = create_tenant(&pool, &tenant_input("lag-two-inputs"))
        .await
        .unwrap()
        .id
        .parse()
        .unwrap();
    // Two producers, each writing one of the tables the reader reads.
    lag_pipeline_with_inputs(
        &pool,
        "lag-producer-a",
        tenant,
        &[("bronze", "orders")],
        ("silver", "a"),
        None,
    )
    .await;
    lag_pipeline_with_inputs(
        &pool,
        "lag-producer-b",
        tenant,
        &[("bronze", "customers")],
        ("silver", "b"),
        None,
    )
    .await;
    let reader = lag_pipeline_with_inputs(
        &pool,
        "lag-reader",
        tenant,
        &[("silver", "a"), ("silver", "b")],
        ("gold", "joined"),
        Some(pipelines::TargetLag::Lag { minutes: 5 }),
    )
    .await;
    assert_eq!(
        reader.input_tables,
        vec!["silver.a".to_owned(), "silver.b".to_owned()],
        "the store writes every input's location"
    );

    for target in ["silver.a", "silver.b"] {
        let count =
            pipelines::count_lag_pipelines_reading(&pool, "someone-else", target, Some(tenant))
                .await
                .unwrap();
        assert_eq!(count, 1, "the reader must be counted for {target}");
    }
    Ok(())
}

/// D11: the write-time cycle check follows a SECOND input too. A cycle that
/// only exists through the reader's second input is refused when the target
/// lag is set, exactly as one through the first always was.
#[sqlx::test(migrations = "../../migrations")]
async fn the_cycle_check_sees_a_cycle_through_a_second_input(pool: PgPool) -> sqlx::Result<()> {
    let tenant: Uuid = create_tenant(&pool, &tenant_input("lag-cycle-two"))
        .await
        .unwrap()
        .id
        .parse()
        .unwrap();
    // `a` reads `x` and `silver.b`; `b` reads `silver.a` with no lag yet.
    lag_pipeline_with_inputs(
        &pool,
        "lag-cycle-b",
        tenant,
        &[("bronze", "customers")],
        ("silver", "b"),
        None,
    )
    .await;
    lag_pipeline_with_inputs(
        &pool,
        "lag-cycle-a",
        tenant,
        &[("silver", "x"), ("silver", "b")],
        ("silver", "a"),
        Some(pipelines::TargetLag::Lag { minutes: 5 }),
    )
    .await;
    // Make `b` a lag pipeline reading `a`: that closes a cycle through a's
    // SECOND input, so the write must be refused.
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT id FROM pipeline_definition WHERE name = 'lag-cycle-b'")
            .fetch_all(&pool)
            .await?;
    let b_id = rows[0].0.clone();
    let b_pipeline = pipelines::get_pipeline(&pool, &b_id)
        .await
        .unwrap()
        .unwrap();
    let mut update = update_input_for(&b_pipeline);
    update.inputs = vec![pipelines::PipelineInput {
        name: "a_in".to_owned(),
        zone: "silver".to_owned(),
        table: "a".to_owned(),
    }];
    update.transforms = Vec::new();
    // Keep the target the fixture created: `update_input_for`'s own default
    // would move it and break the edge the cycle needs.
    update.target_zone = "silver".to_owned();
    update.target_table = "b".to_owned();
    pipelines::update_pipeline(&pool, &b_id, &update, None)
        .await
        .unwrap();
    let refusal =
        pipelines::set_target_lag(&pool, &b_id, Some(pipelines::TargetLag::Lag { minutes: 5 }))
            .await;
    assert!(
        matches!(refusal, Err(StoreError::Validation(_))),
        "a cycle through a second input must be refused, got {refusal:?}"
    );
    Ok(())
}

// ── BLD-1 part 1 review R1-B5: a definition that cannot be read ────────

/// R1-B5: `steps` this crate wrote and cannot decode is a refusal, never an
/// empty definition — an empty `steps` compiles to a plain copy, which would
/// overwrite the pipeline's output with unfiltered rows (principle 3).
#[sqlx::test(migrations = "../../migrations")]
async fn an_undecodable_steps_column_is_refused(pool: PgPool) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create should succeed");
    sqlx::query("UPDATE pipeline_definition SET steps = '[{\"unknown\": true}]' WHERE id = $1")
        .bind(&created.id)
        .execute(&pool)
        .await?;

    let refused = pipelines::get_definition(&pool, &created.id).await;
    assert!(
        matches!(refused, Err(StoreError::CorruptDefinition)),
        "an unreadable definition must be refused, got {refused:?}"
    );
    Ok(())
}

/// R1-B5, the write side: a version snapshot is built from the same row, so a
/// corrupt one must not record an empty definition that a restore would then
/// replay. `delete_pipeline` snapshots the PRE-delete row, which is corrupt:
/// it fails closed and deletes nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn an_undecodable_definition_writes_no_snapshot(pool: PgPool) -> sqlx::Result<()> {
    let created = pipelines::create_pipeline(&pool, &input(), None)
        .await
        .expect("create should succeed");
    sqlx::query("UPDATE pipeline_definition SET inputs = '\"not an array\"' WHERE id = $1")
        .bind(&created.id)
        .execute(&pool)
        .await?;

    let refused = pipelines::delete_pipeline(&pool, &created.id, None).await;
    assert!(
        matches!(refused, Err(StoreError::CorruptDefinition)),
        "the delete must fail closed, got {refused:?}"
    );
    assert!(
        pipelines::get_pipeline(&pool, &created.id)
            .await
            .expect("get_pipeline")
            .is_some(),
        "a refused delete leaves the row"
    );
    let versions: (i64,) = sqlx::query_as(
        "SELECT count(*) FROM pipeline_definition_version \
         WHERE pipeline_id = $1 AND event = 'deleted'",
    )
    .bind(&created.id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        versions.0, 0,
        "no snapshot may be written for a corrupt row"
    );
    Ok(())
}

/// R1-B9 / D10a: a write that clears the author really clears the column, in
/// the same transaction as the definition — the state a pipeline is in after a
/// service identity changed what it reads, and it does not run until an
/// administrator assigns one (D2).
#[sqlx::test(migrations = "../../migrations")]
async fn update_can_clear_the_author(pool: PgPool) -> sqlx::Result<()> {
    let author = seed_user(&pool, "clear-author@test.invalid").await;
    let mut create = input();
    create.run_as = Some(author);
    let created = pipelines::create_pipeline(&pool, &create, None)
        .await
        .expect("create should succeed");
    assert_eq!(created.run_as, Some(author));

    let mut update = pipelines::UpdatePipelineInput {
        published: None,
        on_column_change: None,
        incremental_strategy: "append".to_owned(),
        partition_granularity: "day".to_owned(),
        lookback_hours: 0,
        inputs: Vec::new(),
        steps: Vec::new(),
        run_as: pipelines::RunAsChange::Clear,
        ..update_input_for(&created)
    };
    update.transforms = vec!["select(id)".to_owned()];
    let updated = pipelines::update_pipeline(&pool, &created.id, &update, None)
        .await
        .expect("update should succeed")
        .expect("the pipeline exists");
    assert_eq!(updated.run_as, None, "the author is cleared");
    assert_eq!(
        pipelines::get_pipeline(&pool, &created.id)
            .await
            .expect("get_pipeline")
            .expect("the row exists")
            .run_as,
        None,
    );
    Ok(())
}

// ── BLD-20: one pipeline per output table ────────────────────────────────
//
// The guard lives in `create_pipeline` and `update_pipeline_with_event` (the
// shared body behind both `update_pipeline` and `restore_pipeline`), so every
// save path is covered. These tests exercise the store seam directly: the
// advisory lock + SELECT run against a real Postgres from the testcontainer.

/// A create fixture with an explicit name and output table.
fn claimed_input(name: &str, zone: &str, table: &str) -> CreatePipelineInput {
    CreatePipelineInput {
        published: Vec::new(),
        on_column_change: "replace".to_owned(),

        name: name.to_owned(),
        target_zone: zone.to_owned(),
        target_table: table.to_owned(),
        ..named_input(name)
    }
}

/// An update input that writes the given output table.
fn update_target(p: &pipelines::Pipeline, zone: &str, table: &str) -> UpdatePipelineInput {
    UpdatePipelineInput {
        published: None,
        on_column_change: None,

        target_zone: zone.to_owned(),
        target_table: table.to_owned(),
        ..update_input_for(p)
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_second_pipeline_cannot_claim_the_same_output_table(pool: PgPool) -> sqlx::Result<()> {
    pipelines::create_pipeline(
        &pool,
        &claimed_input("pl-a", "silver", "orders_clean"),
        None,
    )
    .await
    .unwrap();
    let err = pipelines::create_pipeline(
        &pool,
        &claimed_input("pl-b", "silver", "orders_clean"),
        None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, StoreError::FieldConflict(_)),
        "the second writer must get a 409 FieldConflict, got {err:?}"
    );
    assert!(
        err.to_string()
            .contains("another pipeline already writes the output table"),
        "the refusal must say what happened in plain English, got {err}"
    );
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM pipeline_definition")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 1, "the refused create must not leave a second row");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn output_table_conflict_ignores_case_and_padding(pool: PgPool) -> sqlx::Result<()> {
    pipelines::create_pipeline(
        &pool,
        &claimed_input("pl-a", "silver", "orders_clean"),
        None,
    )
    .await
    .unwrap();
    let err = pipelines::create_pipeline(
        &pool,
        &claimed_input("pl-b", "Silver", " Orders_Clean "),
        None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, StoreError::FieldConflict(_)),
        "same table with different casing/padding must still conflict, got {err:?}"
    );
    assert!(
        err.to_string().contains("silver.orders_clean"),
        "the 409 must name the normalized output table, got {err}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn legacy_gold_and_serving_targets_claim_the_same_output_table(
    pool: PgPool,
) -> sqlx::Result<()> {
    // BLD-19 (04e6ff031) maps `gold` to `serving` at the API write boundary:
    // a legacy `gold.foo` row and a new `serving.foo` save name one physical
    // ClickHouse table. The store guard must reject both orderings (PR #703).
    let gold = pipelines::create_pipeline(&pool, &claimed_input("pl-gold", "gold", "foo"), None)
        .await
        .unwrap();
    let err =
        pipelines::create_pipeline(&pool, &claimed_input("pl-serving", "serving", "foo"), None)
            .await
            .unwrap_err();
    assert!(
        matches!(err, StoreError::FieldConflict(_)),
        "a legacy gold row must conflict with a serving save, got {err:?}"
    );
    assert!(
        err.to_string().contains("serving.foo"),
        "the 409 must name the canonical serving table, got {err}"
    );

    // The other ordering: a serving row blocks a case/padded legacy gold save.
    pipelines::delete_pipeline(&pool, &gold.id, None)
        .await
        .unwrap();
    pipelines::create_pipeline(&pool, &claimed_input("pl-serving", "serving", "foo"), None)
        .await
        .unwrap();
    let err = pipelines::create_pipeline(
        &pool,
        &claimed_input("pl-gold-again", " GOLD ", " Foo "),
        None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, StoreError::FieldConflict(_)),
        "a serving row must conflict with a legacy gold save, got {err:?}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_same_table_in_a_different_zone_is_allowed(pool: PgPool) -> sqlx::Result<()> {
    pipelines::create_pipeline(
        &pool,
        &claimed_input("pl-a", "silver", "orders_clean"),
        None,
    )
    .await
    .unwrap();
    let created =
        pipelines::create_pipeline(&pool, &claimed_input("pl-b", "gold", "orders_clean"), None)
            .await
            .expect("a different zone is a different output table and must be allowed");
    assert_eq!(created.target, "gold.orders_clean");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn updating_a_pipeline_with_its_own_output_table_succeeds(pool: PgPool) -> sqlx::Result<()> {
    let a = pipelines::create_pipeline(
        &pool,
        &claimed_input("pl-a", "silver", "orders_clean"),
        None,
    )
    .await
    .unwrap();
    let updated = pipelines::update_pipeline(
        &pool,
        &a.id,
        &update_target(&a, "silver", "orders_clean"),
        None,
    )
    .await
    .expect("keeping one's own output table is not a conflict")
    .expect("the row exists");
    assert_eq!(updated.target, "silver.orders_clean");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn updating_a_pipeline_to_steal_another_output_table_is_refused(
    pool: PgPool,
) -> sqlx::Result<()> {
    let a = pipelines::create_pipeline(
        &pool,
        &claimed_input("pl-a", "silver", "orders_clean"),
        None,
    )
    .await
    .unwrap();
    let b = pipelines::create_pipeline(&pool, &claimed_input("pl-b", "gold", "events_clean"), None)
        .await
        .unwrap();
    let err = pipelines::update_pipeline(
        &pool,
        &b.id,
        &update_target(&b, "SILVER", "Orders_Clean"),
        None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, StoreError::FieldConflict(_)),
        "stealing A's table (even with different casing) must conflict, got {err:?}"
    );
    let still_b = pipelines::get_pipeline(&pool, &b.id)
        .await
        .expect("get_pipeline")
        .expect("B still exists");
    assert_eq!(
        still_b.target, "gold.events_clean",
        "the refused write changed nothing"
    );
    let _ = a;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn restoring_a_snapshot_that_claims_a_taken_output_table_is_refused(
    pool: PgPool,
) -> sqlx::Result<()> {
    let a = pipelines::create_pipeline(
        &pool,
        &claimed_input("pl-a", "silver", "orders_clean"),
        None,
    )
    .await
    .unwrap();
    // Move A off `silver.orders_clean`, freeing it, then let B claim it.
    pipelines::update_pipeline(&pool, &a.id, &update_target(&a, "gold", "a_only"), None)
        .await
        .unwrap();
    pipelines::create_pipeline(
        &pool,
        &claimed_input("pl-b", "silver", "orders_clean"),
        None,
    )
    .await
    .unwrap();
    // A's version 1 snapshot still names `silver.orders_clean`. Restoring it
    // now must be refused instead of overwriting B's table.
    let snapshot = pipelines::get_definition_version(&pool, &a.id, 1)
        .await
        .expect("get_definition_version")
        .expect("A's version 1 exists");
    let restore = UpdatePipelineInput {
        published: None,
        on_column_change: None,

        target_zone: snapshot.target_zone,
        target_table: snapshot.target_table,
        ..update_input_for(&a)
    };
    let err = pipelines::restore_pipeline(&pool, &a.id, &restore, None, 1)
        .await
        .unwrap_err();
    assert!(
        matches!(err, StoreError::FieldConflict(_)),
        "a restore that would steal B's table must conflict, got {err:?}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn deleting_a_pipeline_frees_its_output_table(pool: PgPool) -> sqlx::Result<()> {
    let a = pipelines::create_pipeline(
        &pool,
        &claimed_input("pl-a", "silver", "orders_clean"),
        None,
    )
    .await
    .unwrap();
    assert!(
        pipelines::delete_pipeline(&pool, &a.id, None)
            .await
            .unwrap()
    );
    let b = pipelines::create_pipeline(
        &pool,
        &claimed_input("pl-b", "silver", "orders_clean"),
        None,
    )
    .await
    .expect("a hard-deleted pipeline's output table is free again");
    assert_eq!(b.target, "silver.orders_clean");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn concurrent_claims_of_one_output_table_admit_exactly_one_writer(
    pool: PgPool,
) -> sqlx::Result<()> {
    let input_a = claimed_input("pl-a", "silver", "orders_clean");
    let input_b = claimed_input("pl-b", "silver", "orders_clean");
    let (a, b) = tokio::join!(
        pipelines::create_pipeline(&pool, &input_a, None),
        pipelines::create_pipeline(&pool, &input_b, None),
    );
    let winners = usize::from(a.is_ok()) + usize::from(b.is_ok());
    assert_eq!(
        winners, 1,
        "exactly one concurrent claim may win, got {a:?} / {b:?}"
    );
    let ((Err(err), _) | (_, Err(err))) = (a, b) else {
        unreachable!("one of the two must have lost")
    };
    assert!(
        matches!(err, StoreError::FieldConflict(_)),
        "the loser must get a 409 FieldConflict, got {err:?}"
    );
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM pipeline_definition")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 1, "the advisory lock must serialize to one row");
    Ok(())
}

// ── BLD-17: a step published as its own table, and the column change ─────
//
// The store's half of `BLD-17` S1-T1: `published` (the list as sent),
// `published_tables` (its `"<zone>.<table>"` locations, derived once by
// `definition_columns`) and `on_column_change` (P9), plus the `BLD-20` claim
// generalised to every table a pipeline writes (P3). The compiler's own rules
// live in `lakehouse-api`; these tests hold the row and the claim.

/// One stored published step, in the shape the route writes (its zone already
/// canonicalised; the store keeps exactly what it was handed).
fn published_step(step: &str, zone: &str, table: &str) -> pipelines::PublishedStep {
    pipelines::PublishedStep {
        step: step.to_owned(),
        zone: zone.to_owned(),
        table: table.to_owned(),
    }
}

/// D1/D2/D3: both new columns round-trip through create and both read paths,
/// and `published_tables` is already there for the readers that match tables.
#[sqlx::test(migrations = "../../migrations")]
async fn a_published_step_and_the_column_choice_are_stored_and_read_back(
    pool: PgPool,
) -> sqlx::Result<()> {
    let mut fixture = input();
    fixture.published = vec![published_step("paid", "silver", "orders_paid")];
    fixture.on_column_change = "fail".to_owned();
    let created = pipelines::create_pipeline(&pool, &fixture, None)
        .await
        .expect("create with a published step");
    assert_eq!(
        created.published_tables,
        vec!["silver.orders_paid".to_owned()],
        "the row must carry the published table's location for the readers"
    );

    let definition = pipelines::get_definition(&pool, &created.id)
        .await
        .expect("read definition")
        .expect("the pipeline exists");
    assert_eq!(
        definition.published,
        vec![published_step("paid", "silver", "orders_paid")]
    );
    assert_eq!(definition.on_column_change, "fail");

    let pipeline = pipelines::get_pipeline(&pool, &created.id)
        .await
        .expect("read pipeline")
        .expect("the pipeline exists");
    assert_eq!(pipeline.published_tables, vec!["silver.orders_paid"]);
    Ok(())
}

/// D1: `published` and `published_tables` are one list in one order — the
/// column is derived from the JSONB, never written independently.
#[sqlx::test(migrations = "../../migrations")]
async fn published_tables_are_derived_from_the_published_list(pool: PgPool) -> sqlx::Result<()> {
    let mut fixture = input();
    fixture.published = vec![
        published_step("paid", "silver", "orders_paid"),
        published_step("by_country", "serving", "orders_by_country"),
    ];
    let created = pipelines::create_pipeline(&pool, &fixture, None)
        .await
        .expect("create with two published steps");

    let (stored, locations): (serde_json::Value, Vec<String>) =
        sqlx::query_as("SELECT published, published_tables FROM pipeline_definition WHERE id = $1")
            .bind(&created.id)
            .fetch_one(&pool)
            .await?;
    let decoded: Vec<pipelines::PublishedStep> =
        serde_json::from_value(stored).expect("the stored list decodes");
    assert_eq!(decoded, fixture.published);
    assert_eq!(
        locations,
        decoded
            .iter()
            .map(pipelines::PublishedStep::location)
            .collect::<Vec<_>>(),
        "published_tables must be the same entries, in the same order"
    );
    Ok(())
}

/// D3: an update that does not send the fields leaves both columns alone, so
/// a console that does not know them cannot unpublish a step by saving.
#[sqlx::test(migrations = "../../migrations")]
async fn an_update_without_published_keeps_the_stored_list(pool: PgPool) -> sqlx::Result<()> {
    let mut fixture = named_input("keeps its published list");
    fixture.published = vec![published_step("paid", "silver", "orders_paid")];
    fixture.on_column_change = "fail".to_owned();
    let created = pipelines::create_pipeline(&pool, &fixture, None)
        .await
        .expect("create with a published step");

    let updated = pipelines::update_pipeline(
        &pool,
        &created.id,
        &UpdatePipelineInput {
            published: None,
            on_column_change: None,
            ..update_input_for(&created)
        },
        None,
    )
    .await
    .expect("update without the new fields")
    .expect("the row exists");
    assert_eq!(updated.published_tables, vec!["silver.orders_paid"]);

    let definition = pipelines::get_definition(&pool, &created.id)
        .await
        .expect("read definition")
        .expect("the pipeline exists");
    assert_eq!(
        definition.published,
        vec![published_step("paid", "silver", "orders_paid")]
    );
    assert_eq!(definition.on_column_change, "fail");
    Ok(())
}

/// D3: a snapshot written before migration `0163` has neither key; it reads
/// as "publishes nothing" and `replace`, and restoring it writes just that.
#[sqlx::test(migrations = "../../migrations")]
async fn a_snapshot_written_before_0163_restores_no_published_step_and_replace(
    pool: PgPool,
) -> sqlx::Result<()> {
    let mut fixture = named_input("snapshot before 0163");
    fixture.published = vec![published_step("paid", "silver", "orders_paid")];
    fixture.on_column_change = "fail".to_owned();
    let created = pipelines::create_pipeline(&pool, &fixture, None)
        .await
        .expect("create with a published step");

    // A version row shaped exactly as `0053`'s writer would have written it:
    // the snapshot object carries none of `0163`'s keys.
    let snapshot = pipelines::get_definition_version(&pool, &created.id, 1)
        .await
        .expect("read version 1")
        .expect("version 1 exists");
    let mut legacy = serde_json::to_value(&snapshot).expect("snapshot serializes");
    let object = legacy.as_object_mut().expect("the snapshot is an object");
    assert!(object.remove("published").is_some());
    assert!(object.remove("onColumnChange").is_some());
    sqlx::query(
        "INSERT INTO pipeline_definition_version \
         (pipeline_id, version, snapshot, event, changed_by, changed_at) \
         VALUES ($1, 2, $2, 'updated', NULL, now())",
    )
    .bind(&created.id)
    .bind(&legacy)
    .execute(&pool)
    .await?;

    let old = pipelines::get_definition_version(&pool, &created.id, 2)
        .await
        .expect("read the legacy snapshot")
        .expect("version 2 exists");
    assert!(
        old.published.is_empty(),
        "a snapshot written before 0163 published nothing"
    );
    assert_eq!(
        old.on_column_change, "replace",
        "a snapshot written before 0163 restores the run-as-before choice (P10)"
    );

    // Restore it the way the route rebuilds the input from the snapshot.
    let restored = pipelines::restore_pipeline(
        &pool,
        &created.id,
        &UpdatePipelineInput {
            published: Some(old.published.clone()),
            on_column_change: Some(old.on_column_change.clone()),
            ..update_input_for(&created)
        },
        None,
        2,
    )
    .await
    .expect("restore the legacy snapshot")
    .expect("the row exists");
    assert!(
        restored.published_tables.is_empty(),
        "the restored row publishes nothing"
    );
    let definition = pipelines::get_definition(&pool, &created.id)
        .await
        .expect("read the restored definition")
        .expect("the pipeline exists");
    assert_eq!(definition.published, Vec::new());
    assert_eq!(definition.on_column_change, "replace");
    Ok(())
}

/// P10: a row written by code that predates `0163` (its INSERT omits the new
/// columns) reads `replace` with no published step, not an error.
#[sqlx::test(migrations = "../../migrations")]
async fn a_pipeline_made_before_0163_reads_replace_and_no_published_step(
    pool: PgPool,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO pipeline_definition (id, name, kind, source, target, schedule) \
         VALUES ('pl-legacy-0163', 'legacy before 0163', 'batch', \
                 'bronze.orders', 'silver.legacy_before_0163', 'manual')",
    )
    .execute(&pool)
    .await?;

    let definition = pipelines::get_definition(&pool, "pl-legacy-0163")
        .await
        .expect("read the legacy definition")
        .expect("the row exists");
    assert!(
        definition.published.is_empty(),
        "a row made before 0163 publishes nothing"
    );
    assert_eq!(definition.on_column_change, "replace");

    let pipeline = pipelines::get_pipeline(&pool, "pl-legacy-0163")
        .await
        .expect("read the legacy pipeline")
        .expect("the row exists");
    assert_eq!(pipeline.published_tables, Vec::<String>::new());
    Ok(())
}

/// P3/BLD-20: another pipeline's output is not free for this one to publish.
#[sqlx::test(migrations = "../../migrations")]
async fn a_published_table_another_pipeline_writes_as_output_is_refused(
    pool: PgPool,
) -> sqlx::Result<()> {
    pipelines::create_pipeline(&pool, &claimed_input("pl-a", "silver", "orders_paid"), None)
        .await
        .expect("the first pipeline claims its own output");

    let mut b = named_input("pl-b");
    b.published = vec![published_step("paid", "silver", "orders_paid")];
    let err = pipelines::create_pipeline(&pool, &b, None)
        .await
        .expect_err("publishing another pipeline's output must be refused");
    assert!(
        matches!(err, StoreError::FieldConflict(_)),
        "the refusal is BLD-20's 409, got {err:?}"
    );
    assert!(
        err.to_string().contains("silver.orders_paid"),
        "the 409 must name the claimed table, got {err}"
    );
    Ok(())
}

/// P3/BLD-20: a table another pipeline publishes is not free to be an output.
#[sqlx::test(migrations = "../../migrations")]
async fn an_output_another_pipeline_publishes_is_refused(pool: PgPool) -> sqlx::Result<()> {
    let mut a = named_input("pl-a");
    a.published = vec![published_step("paid", "silver", "orders_shared")];
    pipelines::create_pipeline(&pool, &a, None)
        .await
        .expect("the first pipeline publishes a step");

    let err = pipelines::create_pipeline(
        &pool,
        &claimed_input("pl-b", "silver", "orders_shared"),
        None,
    )
    .await
    .expect_err("an output equal to another pipeline's published table must be refused");
    assert!(
        matches!(err, StoreError::FieldConflict(_)),
        "the refusal is BLD-20's 409, got {err:?}"
    );
    assert!(
        err.to_string().contains("silver.orders_shared"),
        "the 409 must name the claimed table, got {err}"
    );
    Ok(())
}

/// BLD-19 folding on the published side too: a legacy `gold.<t>` published
/// entry is the physical `serving.<t>` table, so it collides with a `serving`
/// output.
#[sqlx::test(migrations = "../../migrations")]
async fn a_legacy_gold_published_table_collides_with_a_serving_output(
    pool: PgPool,
) -> sqlx::Result<()> {
    let mut a = named_input("pl-gold-publisher");
    a.published = vec![published_step("paid", "gold", "foo")];
    let a = pipelines::create_pipeline(&pool, &a, None)
        .await
        .expect("the legacy spelling is stored as sent");
    assert_eq!(a.published_tables, vec!["gold.foo".to_owned()]);

    let err =
        pipelines::create_pipeline(&pool, &claimed_input("pl-serving", "serving", "foo"), None)
            .await
            .expect_err("gold.foo and serving.foo are one table");
    assert!(
        matches!(err, StoreError::FieldConflict(_)),
        "the refusal is BLD-20's 409, got {err:?}"
    );
    assert!(
        err.to_string().contains("serving.foo"),
        "the 409 must name the canonical table, got {err}"
    );
    Ok(())
}

/// P3: a pipeline claiming its own published table again is not a conflict.
#[sqlx::test(migrations = "../../migrations")]
async fn a_pipeline_updating_itself_keeps_its_own_published_tables(
    pool: PgPool,
) -> sqlx::Result<()> {
    let mut a = named_input("pl-self");
    a.published = vec![published_step("paid", "silver", "orders_paid")];
    let a = pipelines::create_pipeline(&pool, &a, None)
        .await
        .expect("create with a published step");

    let updated = pipelines::update_pipeline(
        &pool,
        &a.id,
        &UpdatePipelineInput {
            published: Some(vec![published_step("paid", "silver", "orders_paid")]),
            on_column_change: Some("add".to_owned()),
            ..update_input_for(&a)
        },
        None,
    )
    .await
    .expect("keeping one's own published table is not a conflict")
    .expect("the row exists");
    assert_eq!(updated.published_tables, vec!["silver.orders_paid"]);
    Ok(())
}

// ── BLD-17 P8: a published table is an output everywhere ────────────────
//
// "Which pipeline writes this table" is the question lineage, the target-lag
// readers, the cycle check and the re-upload chain ask. A published table is
// one of its pipeline's answers to it, the way its target is.

/// A pipeline with one published step, for the reader/cycle fixtures below.
async fn create_published_fixture(
    pool: &PgPool,
    name: &str,
    tenant_id: Option<Uuid>,
    source: &str,
    target: &str,
    published: Vec<pipelines::PublishedStep>,
    target_lag: Option<pipelines::TargetLag>,
) -> pipelines::Pipeline {
    let (source_zone, source_table) = source.split_once('.').expect("source is zone.table");
    let (target_zone, target_table) = target.split_once('.').expect("target is zone.table");
    let mut fixture = input();
    fixture.name = name.to_owned();
    fixture.source_zone = source_zone.to_owned();
    fixture.source_table = source_table.to_owned();
    fixture.target_zone = target_zone.to_owned();
    fixture.target_table = target_table.to_owned();
    fixture.inputs = Vec::new();
    fixture.steps = Vec::new();
    fixture.published = published;
    "add".clone_into(&mut fixture.on_column_change);
    fixture.tenant_id = tenant_id;
    fixture.depends_on = Vec::new();
    fixture.target_lag = target_lag;
    pipelines::create_pipeline(pool, &fixture, None)
        .await
        .expect("create the published fixture pipeline")
}

/// P8: a downstream lag pipeline reading a published table is found as
/// downstream of the pipeline that publishes it.
#[sqlx::test(migrations = "../../migrations")]
async fn a_downstream_lag_pipeline_reading_a_published_table_is_found_as_downstream(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant: Uuid = create_tenant(&pool, &tenant_input("published-downstream"))
        .await
        .expect("tenant")
        .id
        .parse()
        .expect("uuid");
    let publisher = create_published_fixture(
        &pool,
        "published_downstream_a",
        Some(tenant),
        "bronze.orders",
        "silver.pub_down_a_out",
        vec![published_step("paid", "silver", "pub_down_a_paid")],
        Some(pipelines::TargetLag::Downstream),
    )
    .await;
    let reader = create_lag_reader_fixture(
        &pool,
        "published_downstream_b",
        Some(tenant),
        "silver.pub_down_a_paid",
        "silver.pub_down_b_out",
        Some(pipelines::TargetLag::Lag { minutes: 5 }),
        Vec::new(),
    )
    .await;

    // The reader reads `silver.pub_down_a_paid`; the publisher writes it as
    // a PUBLISHED step, so it is one of the reader's upstreams.
    let upstreams = pipelines::upstream_downstream_pipelines(&pool, &reader)
        .await
        .expect("upstream pipelines");
    assert!(
        upstreams.iter().any(|p| p.id == publisher.id),
        "the pipeline publishing the read table must be found: {upstreams:?}"
    );
    Ok(())
}

/// P8: a table a lag pipeline PUBLISHES has a reader — the batched
/// "downstream without readers" check must see it.
#[sqlx::test(migrations = "../../migrations")]
async fn a_pipeline_whose_published_table_is_read_has_a_reader(pool: PgPool) -> sqlx::Result<()> {
    let tenant: Uuid = create_tenant(&pool, &tenant_input("published-reader"))
        .await
        .expect("tenant")
        .id
        .parse()
        .expect("uuid");
    let candidate = create_published_fixture(
        &pool,
        "published_reader_candidate",
        Some(tenant),
        "bronze.orders",
        "silver.pub_reader_candidate_out",
        vec![published_step(
            "paid",
            "silver",
            "pub_reader_candidate_paid",
        )],
        None,
    )
    .await;
    // The reader does not read the candidate's TARGET; it reads the table the
    // candidate PUBLISHES. That is still the candidate having a reader.
    create_lag_reader_fixture(
        &pool,
        "published_reader_reader",
        Some(tenant),
        "silver.pub_reader_candidate_paid",
        "silver.pub_reader_sink",
        Some(pipelines::TargetLag::Lag { minutes: 5 }),
        Vec::new(),
    )
    .await;

    let readers = pipelines::count_lag_pipelines_reading(
        &pool,
        &candidate.id,
        "silver.pub_reader_candidate_out",
        Some(tenant),
    )
    .await
    .expect("count the readers");
    assert_eq!(
        readers, 1,
        "the pipeline reading the published table is a reader"
    );
    let without = pipelines::lag_pipelines_without_readers(
        &pool,
        &[(
            candidate.id.as_str(),
            "silver.pub_reader_candidate_out",
            Some(tenant),
        )],
    )
    .await
    .expect("batched readers");
    assert!(
        without.is_empty(),
        "the batched answer must agree with the count: {without:?}"
    );
    Ok(())
}

/// P8: a target-lag cycle can run through published tables — A reads B's
/// published table while B reads A's.
#[sqlx::test(migrations = "../../migrations")]
async fn a_cycle_through_a_published_table_is_found(pool: PgPool) -> sqlx::Result<()> {
    let tenant: Uuid = create_tenant(&pool, &tenant_input("published-cycle"))
        .await
        .expect("tenant")
        .id
        .parse()
        .expect("uuid");
    // A reads B's published table; B reads A's. Both are created without a
    // lag first: `create_pipeline`'s own target-lag check now refuses that
    // pair (the same rule this test proves it applies), so the lag is given
    // by the write below and the detector is asked directly.
    let b = create_published_fixture(
        &pool,
        "published_cycle_b",
        Some(tenant),
        "silver.pub_cycle_a_paid",
        "silver.pub_cycle_b_out",
        vec![published_step("paid", "silver", "pub_cycle_b_paid")],
        None,
    )
    .await;
    let a = create_published_fixture(
        &pool,
        "published_cycle_a",
        Some(tenant),
        "silver.pub_cycle_b_paid",
        "silver.pub_cycle_a_out",
        vec![published_step("paid", "silver", "pub_cycle_a_paid")],
        None,
    )
    .await;
    sqlx::query("UPDATE pipeline_definition SET target_lag_seconds = 300 WHERE id = ANY($1)")
        .bind(vec![a.id.clone(), b.id.clone()])
        .execute(&pool)
        .await?;

    let cycle = pipelines::find_target_lag_cycle(&pool, &a.id)
        .await
        .expect("the cycle check");
    let cycle = cycle.expect("a cycle through the published tables must be found");
    assert_eq!(cycle.first().map(String::as_str), Some(a.id.as_str()));
    assert_eq!(cycle.last().map(String::as_str), Some(a.id.as_str()));
    assert_eq!(
        cycle.len(),
        3,
        "two pipelines and the closing hop: {cycle:?}"
    );
    Ok(())
}

/// `OPS-42`: `runnable_pipeline_health_summary` counts only `ready` and
/// `paused` authored pipelines and tracks the newest `created_at` /
/// `pipeline_definition_version.changed_at` among them.
#[sqlx::test(migrations = "../../migrations")]
async fn runnable_pipeline_health_summary_counts_ready_and_paused_and_tracks_last_write(
    pool: PgPool,
) -> sqlx::Result<()> {
    // Clear any seeded rows so the test starts from a known empty table.
    sqlx::query("DELETE FROM pipeline_definition_version")
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM pipeline_definition")
        .execute(&pool)
        .await?;

    let (count, last_write) = pipelines::runnable_pipeline_health_summary(&pool)
        .await
        .expect("empty summary query");
    assert_eq!(count, 0);
    assert!(last_write.is_none());

    // A draft pipeline is not runnable, so it does not affect count or timestamp.
    let mut draft_in = input();
    draft_in.name = "health_summary_draft".to_owned();
    let draft = pipelines::create_pipeline(&pool, &draft_in, None)
        .await
        .expect("create draft");
    assert_eq!(draft.status, "draft");

    let (count, last_write) = pipelines::runnable_pipeline_health_summary(&pool)
        .await
        .expect("draft-only summary query");
    assert_eq!(count, 0);
    assert!(last_write.is_none());

    // Promote one to ready and another to paused: both are runnable.
    let mut ready_in = input();
    ready_in.name = "health_summary_ready".to_owned();
    let ready = pipelines::create_pipeline(&pool, &ready_in, None)
        .await
        .expect("create ready");
    pipelines::set_status(&pool, &ready.id, "ready")
        .await
        .expect("set ready");

    let mut paused_in = input();
    paused_in.name = "health_summary_paused".to_owned();
    let paused = pipelines::create_pipeline(&pool, &paused_in, None)
        .await
        .expect("create paused");
    pipelines::set_status(&pool, &paused.id, "paused")
        .await
        .expect("set paused");

    let (count, first_write) = pipelines::runnable_pipeline_health_summary(&pool)
        .await
        .expect("two runnable summary query");
    assert_eq!(count, 2);
    let first_write = first_write.expect("runnable pipelines must report a last_write_at");

    // A later versioned edit on a runnable pipeline advances `last_write_at`.
    let update = UpdatePipelineInput {
        published: None,
        on_column_change: None,
        incremental_strategy: ready_in.incremental_strategy.clone(),
        partition_granularity: ready_in.partition_granularity.clone(),
        lookback_hours: ready_in.lookback_hours,
        inputs: Vec::new(),
        steps: Vec::new(),
        run_as: pipelines::RunAsChange::Keep,
        kind: ready_in.kind.clone(),
        source_zone: ready_in.source_zone.clone(),
        source_table: ready_in.source_table.clone(),
        incremental_column: ready_in.incremental_column.clone(),
        transforms: ready_in.transforms.clone(),
        fbic_enabled: ready_in.fbic_enabled,
        target_zone: ready_in.target_zone.clone(),
        target_table: ready_in.target_table.clone(),
        schedule: "0 * * * *".to_owned(),
        owner: None,
        description: None,
        max_retries: None,
        depends_on: None,
        connector_id: pipelines::ConnectorChange::Keep,
    };
    pipelines::update_pipeline(&pool, &ready.id, &update, None)
        .await
        .expect("update ready pipeline");

    let (count, after_update) = pipelines::runnable_pipeline_health_summary(&pool)
        .await
        .expect("post-update summary query");
    assert_eq!(count, 2);
    let after_update = after_update.expect("last_write_at after update");
    assert!(
        after_update >= first_write,
        "last_write_at must advance or stay monotonic after an update"
    );
    Ok(())
}

/// BLD-22 / LH-EXTRA-16: `list_runnable_pipelines` loads all runnable rows in
/// ONE SQL query and skips any row with corrupt definition JSON instead of
/// failing the entire catalog load.
#[sqlx::test(migrations = "../../migrations")]
async fn runnable_skips_corrupt_row_out_of_thousand_without_failing(
    pool: PgPool,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO pipeline_definition \
            (id, name, kind, status, owner, source, target, schedule, transforms, inputs, steps, published) \
         SELECT \
            'pl-bulk-' || lpad(g::text, 4, '0'), \
            'bulk-pipeline-' || lpad(g::text, 4, '0'), \
            'batch', \
            'ready', \
            'ops', \
            'silver.orders', \
            'serving.orders_' || lpad(g::text, 4, '0'), \
            '0 * * * *', \
            '[]'::jsonb, \
            '[]'::jsonb, \
            '[]'::jsonb, \
            '[]'::jsonb \
         FROM generate_series(1, 1000) AS g",
    )
    .execute(&pool)
    .await?;

    // Corrupt one row's `steps` JSONB column (scalar string instead of array).
    let updated =
        sqlx::query("UPDATE pipeline_definition SET steps = '\"corrupt\"'::jsonb WHERE id = $1")
            .bind("pl-bulk-0500")
            .execute(&pool)
            .await?;
    assert_eq!(updated.rows_affected(), 1);

    let page = pipelines::list_runnable_pipelines(&pool)
        .await
        .expect("a single corrupt row must not fail list_runnable_pipelines");

    assert_eq!(page.pipelines.len(), 999);
    assert_eq!(page.skipped.len(), 1);
    assert_eq!(page.skipped[0].id, "pl-bulk-0500");
    assert_eq!(page.skipped[0].reason, "corrupt_definition");
    assert!(
        !page.pipelines.iter().any(|p| p.id == "pl-bulk-0500"),
        "corrupt row must not appear in valid pipelines"
    );
    Ok(())
}

/// BLD-24 D4a: `list_active_lag_pipelines_ordered` returns only `ready`
/// pipelines with a numeric `target_lag_seconds` (excluding `paused`, `draft`,
/// `downstream`, and non-lag pipelines), ordered by `last_check_at ASC NULLS
/// FIRST, id ASC`.
#[sqlx::test(migrations = "../../migrations")]
async fn list_active_lag_pipelines_ordered_filters_and_orders_oldest_first(
    pool: PgPool,
) -> sqlx::Result<()> {
    use lakehouse_store::pipelines::TargetLag;

    let seed = |name: &str, lag: Option<TargetLag>| {
        let mut inp = input();
        inp.name = name.to_owned();
        inp.target_lag = lag;
        inp
    };

    let p_null_b = pipelines::create_pipeline(
        &pool,
        &seed("lag-null-b", Some(TargetLag::Lag { minutes: 5 })),
        None,
    )
    .await
    .expect("create p_null_b");
    pipelines::set_status(&pool, &p_null_b.id, "ready")
        .await
        .expect("ready");

    let p_old = pipelines::create_pipeline(
        &pool,
        &seed("lag-old", Some(TargetLag::Lag { minutes: 5 })),
        None,
    )
    .await
    .expect("create p_old");
    pipelines::set_status(&pool, &p_old.id, "ready")
        .await
        .expect("ready");

    let p_new = pipelines::create_pipeline(
        &pool,
        &seed("lag-new", Some(TargetLag::Lag { minutes: 5 })),
        None,
    )
    .await
    .expect("create p_new");
    pipelines::set_status(&pool, &p_new.id, "ready")
        .await
        .expect("ready");

    // Excluded: paused, draft, downstream, no lag.
    let p_paused = pipelines::create_pipeline(
        &pool,
        &seed("lag-paused", Some(TargetLag::Lag { minutes: 5 })),
        None,
    )
    .await
    .expect("create paused");
    pipelines::set_status(&pool, &p_paused.id, "paused")
        .await
        .expect("paused");

    let _p_draft = pipelines::create_pipeline(
        &pool,
        &seed("lag-draft", Some(TargetLag::Lag { minutes: 5 })),
        None,
    )
    .await
    .expect("create draft");

    let p_downstream = pipelines::create_pipeline(
        &pool,
        &seed("lag-downstream", Some(TargetLag::Downstream)),
        None,
    )
    .await
    .expect("create downstream");
    pipelines::set_status(&pool, &p_downstream.id, "ready")
        .await
        .expect("ready");

    let p_none = pipelines::create_pipeline(&pool, &seed("lag-none", None), None)
        .await
        .expect("create none");
    pipelines::set_status(&pool, &p_none.id, "ready")
        .await
        .expect("ready");

    let t1 = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
    let t2 = time::OffsetDateTime::from_unix_timestamp(1_800_000_060).unwrap();
    for (p, ts) in [(&p_old, t1), (&p_new, t2)] {
        pipelines::upsert_lag_state(
            &pool,
            &pipelines::LagStateUpdate {
                pipeline_id: p.id.clone(),
                tenant_id: p.tenant_id,
                consumed_tokens: None,
                consumed_at: None,
                pending_since: None,
                requested_run_key: None,
                requested_tokens: None,
                requested_at: None,
                request_attempt: 0,
                last_check_at: ts,
                last_status: "met".to_owned(),
                behind_streak: 0,
            },
        )
        .await
        .expect("upsert lag state");
    }

    let ordered = pipelines::list_active_lag_pipelines_ordered(&pool)
        .await
        .expect("list active lag pipelines");
    let ids: Vec<&str> = ordered.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![p_null_b.id.as_str(), p_old.id.as_str(), p_new.id.as_str()],
        "NULL last_check_at must come first, then oldest to newest, excluding paused/draft/downstream/non-lag"
    );

    let t0 = time::OffsetDateTime::from_unix_timestamp(1_800_000_100).unwrap();
    let cycle =
        pipelines::record_lag_check_cycle(&pool, t0, t0 + time::Duration::seconds(2), 2, 1, true)
            .await
            .expect("record lag check cycle");
    assert_eq!(cycle.checked_count, 2);
    assert_eq!(cycle.waiting_count, 1);
    assert!(cycle.budget_exhausted);

    let summary = pipelines::lag_check_health_summary(&pool)
        .await
        .expect("lag check health summary");
    assert_eq!(summary.active_lag_count, 3);
    assert!(summary.last_lag_write_at.is_some());
    assert_eq!(summary.latest_cycle, Some(cycle));
    Ok(())
}

/// BLD-24 D4b (`LH-EXTRA-16`): `list_runnable_pipeline_triggers` returns slim
/// trigger metadata for `status = 'ready'` pipelines only (excluding `paused`
/// and `draft` live), and `filter_ready_pipeline_ids` re-filters IDs against
/// `status = 'ready'` (`BLD-24` D4a Opus R1 S2).
#[sqlx::test(migrations = "../../migrations")]
async fn runnable_pipeline_triggers_and_ready_filter_exclude_paused_and_draft(
    pool: PgPool,
) -> sqlx::Result<()> {
    let tenant_id: Uuid = create_tenant(&pool, &tenant_input("trigger-tenant"))
        .await
        .expect("create tenant")
        .id
        .parse()
        .expect("tenant id is a uuid");

    let mut ready_in = input();
    ready_in.name = "trigger-ready".to_owned();
    ready_in.tenant_id = Some(tenant_id);
    ready_in.depends_on = vec!["file_ingest_job".to_owned()];
    ready_in.published = vec![pipelines::PublishedStep {
        step: "s1".to_owned(),
        zone: "silver".to_owned(),
        table: "published_mid".to_owned(),
    }];
    let ready = pipelines::create_pipeline(&pool, &ready_in, None)
        .await
        .expect("create ready");
    pipelines::set_status(&pool, &ready.id, "ready")
        .await
        .expect("ready");

    let mut paused_in = input();
    paused_in.name = "trigger-paused".to_owned();
    paused_in.tenant_id = Some(tenant_id);
    let paused = pipelines::create_pipeline(&pool, &paused_in, None)
        .await
        .expect("create paused");
    pipelines::set_status(&pool, &paused.id, "paused")
        .await
        .expect("paused");

    let mut draft_in = input();
    draft_in.name = "trigger-draft".to_owned();
    draft_in.tenant_id = Some(tenant_id);
    let draft = pipelines::create_pipeline(&pool, &draft_in, None)
        .await
        .expect("create draft");

    let triggers = pipelines::list_runnable_pipeline_triggers(&pool)
        .await
        .expect("list runnable pipeline triggers");
    assert_eq!(triggers.len(), 1);
    let t = &triggers[0];
    assert_eq!(t.id, ready.id);
    assert_eq!(t.status, "ready");
    assert_eq!(t.tenant_id, Some(tenant_id));
    assert!(
        !t.created_at.is_empty(),
        "created_at must be populated on RunnablePipelineTrigger"
    );
    time::OffsetDateTime::parse(
        &t.created_at,
        &time::format_description::well_known::Rfc3339,
    )
    .expect("created_at must be valid RFC 3339");
    assert_eq!(t.depends_on, vec!["file_ingest_job".to_owned()]);
    assert_eq!(t.source_zone, "bronze");
    assert_eq!(t.source_table, "orders");
    assert_eq!(t.target_zone, "silver");
    assert_eq!(t.target_table, ready_in.target_table);
    assert_eq!(t.inputs.len(), 1);
    assert_eq!(t.published.len(), 1);
    assert_eq!(t.published[0].table, "published_mid");

    let ready_ids = pipelines::filter_ready_pipeline_ids(
        &pool,
        &[ready.id.clone(), paused.id.clone(), draft.id.clone()],
    )
    .await
    .expect("filter ready ids");
    assert_eq!(ready_ids.len(), 1);
    assert!(ready_ids.contains(&ready.id));
    Ok(())
}

/// BLD-24 D4b (`LH-EXTRA-16`): `record_pipeline_trigger_checks` inserts a
/// batch, ignores unknown/deleted pipeline IDs cleanly, orders newest first in
/// `list_pipeline_trigger_checks`, and prunes per `(pipeline_id, sensor_kind)`
/// to `TRIGGER_CHECK_RETENTION_PER_PIPELINE` (50) rows.
#[sqlx::test(migrations = "../../migrations")]
async fn pipeline_trigger_checks_insert_query_and_bounded_retention(
    pool: PgPool,
) -> sqlx::Result<()> {
    let mut p_in = input();
    p_in.name = "trigger-check-retention".to_owned();
    let pl = pipelines::create_pipeline(&pool, &p_in, None)
        .await
        .expect("create pipeline");

    let base = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
    let total = usize::try_from(pipelines::TRIGGER_CHECK_RETENTION_PER_PIPELINE).unwrap() + 15;
    let mut batch = Vec::with_capacity(total + 2);
    for i in 0..total {
        batch.push(pipelines::NewPipelineTriggerCheck {
            pipeline_id: pl.id.clone(),
            sensor_kind: "dependency".to_owned(),
            status: if i % 5 == 0 { "SUCCESS" } else { "SKIPPED" }.to_owned(),
            checked_at: base + time::Duration::seconds(i64::try_from(i).unwrap() * 30),
            run_id: (i % 5 == 0).then(|| format!("run-{i}")),
            skip_reason: (i % 5 != 0).then(|| format!("waiting-{i}")),
        });
    }
    // Separate sensor_kind keeps its own independent retention budget.
    batch.push(pipelines::NewPipelineTriggerCheck {
        pipeline_id: pl.id.clone(),
        sensor_kind: "chain".to_owned(),
        status: "SKIPPED".to_owned(),
        checked_at: base,
        run_id: None,
        skip_reason: Some("no re-upload".to_owned()),
    });
    // Non-existent / concurrently deleted pipeline ID is silently skipped without failing the batch.
    batch.push(pipelines::NewPipelineTriggerCheck {
        pipeline_id: "pl-deleted-concurrently".to_owned(),
        sensor_kind: "dependency".to_owned(),
        status: "SKIPPED".to_owned(),
        checked_at: base,
        run_id: None,
        skip_reason: Some("ignored".to_owned()),
    });

    let recorded = pipelines::record_pipeline_trigger_checks(&pool, &batch)
        .await
        .expect("record trigger checks");
    assert_eq!(recorded, total + 1);

    let dep_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pipeline_trigger_check WHERE pipeline_id = $1 AND sensor_kind = 'dependency'",
    )
    .bind(&pl.id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        dep_count,
        pipelines::TRIGGER_CHECK_RETENTION_PER_PIPELINE,
        "retention must cap dependency rows at 50"
    );

    let chain_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pipeline_trigger_check WHERE pipeline_id = $1 AND sensor_kind = 'chain'",
    )
    .bind(&pl.id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(chain_count, 1, "chain rows have independent retention");

    let newest = pipelines::list_pipeline_trigger_checks(&pool, &pl.id, 10)
        .await
        .expect("list trigger checks");
    assert_eq!(newest.len(), 10);
    assert_eq!(
        newest[0].checked_at,
        base + time::Duration::seconds(i64::try_from(total - 1).unwrap() * 30),
        "newest check must appear first"
    );
    Ok(())
}
