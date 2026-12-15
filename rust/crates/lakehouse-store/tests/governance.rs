//! Integration tests for `lakehouse_store::governance` against a real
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
//!
//! Every test below provisions a database with all migrations applied, so
//! the `0003_governance` seed fixtures are present.

#![allow(clippy::unwrap_used, clippy::expect_used)]

// Force-links `lakehouse-test-support` so its `#[ctor]` Postgres
// testcontainer bootstrap actually runs for this test binary (an
// unreferenced dev-dependency's rlib member can otherwise be dropped
// by the linker before its ctor section is ever considered).
use lakehouse_test_support as _;

use lakehouse_store::StoreError;
use lakehouse_store::governance::{
    CreateClassificationRuleInput, CreatePolicyInput, CreateQualityRuleInput,
    CreateResidencyRuleInput, DatasetSla, UpdateQualityRuleInput, create_classification_rule,
    create_policy, create_quality_rule, create_residency_rule, delete_classification_rule,
    delete_dataset_sla, delete_policy, delete_quality_rule, expected_interval_minutes_for,
    list_classification_rules, list_dataset_sla, list_policies, list_quality_rules,
    list_residency_rules, set_policy_status, update_quality_rule, upsert_dataset_sla,
};
use sqlx::PgPool;

/// The seed lands the two `mock/governance.ts` policy fixtures, in fixture
/// order.
#[sqlx::test(migrations = "../../migrations")]
async fn seed_populates_policies(pool: PgPool) -> sqlx::Result<()> {
    let policies = list_policies(&pool).await.unwrap();
    assert_eq!(policies.len(), 2);
    assert_eq!(policies[0].name, "tenant_row_filter_default");
    assert_eq!(policies[0].status, "ready");
    Ok(())
}

/// `activate: false` -> `"draft"`; `activate: true` -> `"ready"`; an absent
/// `owner` falls back to `"Current user"` — the exact defaults
/// `mock/governance.ts`'s `createPolicy` used.
#[sqlx::test(migrations = "../../migrations")]
async fn create_policy_applies_mock_defaults(pool: PgPool) -> sqlx::Result<()> {
    let draft = create_policy(
        &pool,
        &CreatePolicyInput {
            name: "draft_policy".to_owned(),
            kind: "Row filter".to_owned(),
            subjects: "All".to_owned(),
            resources: "All".to_owned(),
            effect: "Deny".to_owned(),
            conditions: None,
            activate: false,
            owner: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(draft.status, "draft");
    assert_eq!(draft.owner, "Current user");
    assert_eq!(draft.version, 1);

    let ready = create_policy(
        &pool,
        &CreatePolicyInput {
            name: "ready_policy".to_owned(),
            kind: "Row filter".to_owned(),
            subjects: "All".to_owned(),
            resources: "All".to_owned(),
            effect: "Permit".to_owned(),
            conditions: Some("region = 'ID'".to_owned()),
            activate: true,
            owner: Some("Security".to_owned()),
        },
    )
    .await
    .unwrap();
    assert_eq!(ready.status, "ready");
    assert_eq!(ready.owner, "Security");
    Ok(())
}

/// Policy names are unique, matching `mock/governance.ts`'s fixture set
/// (every name distinct).
#[sqlx::test(migrations = "../../migrations")]
async fn duplicate_policy_name_is_a_conflict(pool: PgPool) -> sqlx::Result<()> {
    let err = create_policy(
        &pool,
        &CreatePolicyInput {
            name: "tenant_row_filter_default".to_owned(),
            kind: "Row filter".to_owned(),
            subjects: "All".to_owned(),
            resources: "All".to_owned(),
            effect: "Deny".to_owned(),
            conditions: None,
            activate: false,
            owner: None,
        },
    )
    .await
    .expect_err("seeded name must collide");
    assert!(matches!(err, StoreError::Conflict), "{err:?}");
    Ok(())
}

/// A freshly authored quality rule reports no verdict or run time at all
/// (WS1 finding J18) — nothing in the workspace ever evaluates a quality
/// rule, so `create_quality_rule` cannot honestly hand back a `"warning"`
/// verdict or a run timestamp, even though the underlying row's NOT NULL
/// columns default to `'warning'`/`now()`. Renamed from
/// `create_quality_rule_starts_warning`, which asserted the fabrication.
#[sqlx::test(migrations = "../../migrations")]
async fn create_quality_rule_reports_no_verdict_or_run_time(pool: PgPool) -> sqlx::Result<()> {
    let rule = create_quality_rule(
        &pool,
        &CreateQualityRuleInput {
            blocks_publish: false,
            name: "new_rule".to_owned(),
            asset: "gold.revenue".to_owned(),
            dimension: "completeness".to_owned(),
            threshold: ">= 99%".to_owned(),
            severity: "high".to_owned(),
        },
    )
    .await
    .unwrap();
    assert_eq!(rule.last_status, None);
    assert_eq!(rule.last_run_at, None);
    Ok(())
}

/// A freshly authored classification rule starts `confidence: 1`,
/// `reviewStatus: "needs-review"` — matching `mock/governance.ts`'s
/// `createClassificationRule`. Optional fields round-trip when present and
/// absent alike.
#[sqlx::test(migrations = "../../migrations")]
async fn create_classification_rule_starts_needs_review(pool: PgPool) -> sqlx::Result<()> {
    let with_column = create_classification_rule(
        &pool,
        &CreateClassificationRuleInput {
            asset: "core.customer.customer_360".to_owned(),
            column: Some("phone".to_owned()),
            classification: "confidential".to_owned(),
            masking_rule: Some("mask_phone".to_owned()),
        },
    )
    .await
    .unwrap();
    assert_eq!(with_column.confidence, 1);
    assert_eq!(with_column.review_status, "needs-review");
    assert_eq!(with_column.column.as_deref(), Some("phone"));

    let without_column = create_classification_rule(
        &pool,
        &CreateClassificationRuleInput {
            asset: "core.customer.customer_360".to_owned(),
            column: None,
            classification: "internal".to_owned(),
            masking_rule: None,
        },
    )
    .await
    .unwrap();
    assert!(without_column.column.is_none());
    assert!(without_column.masking_rule.is_none());
    Ok(())
}

/// A freshly authored residency rule starts `violations7d: 0`, matching
/// `mock/governance.ts`'s `createResidencyRule`.
#[sqlx::test(migrations = "../../migrations")]
async fn create_residency_rule_starts_zero_violations(pool: PgPool) -> sqlx::Result<()> {
    let rule = create_residency_rule(
        &pool,
        &CreateResidencyRuleInput {
            tenant: "meridian-retail".to_owned(),
            classification: "restricted".to_owned(),
            approved_sites: vec!["Jakarta on-prem".to_owned()],
            cross_site_allowed: false,
            allowed_output: "Aggregates only".to_owned(),
        },
    )
    .await
    .unwrap();
    assert_eq!(rule.violations7d, 0);
    assert_eq!(rule.approved_sites, vec!["Jakarta on-prem".to_owned()]);
    Ok(())
}

/// **Gap fix.** A rule created via `create_quality_rule` must appear in
/// `list_quality_rules` — the store-layer half of the fix for "an authored
/// rule created a 201 that never showed up anywhere" (see the module doc
/// comment on `lakehouse_store::governance` and
/// `routes::governance::quality`).
#[sqlx::test(migrations = "../../migrations")]
async fn list_quality_rules_surfaces_an_authored_rule(pool: PgPool) -> sqlx::Result<()> {
    let before = list_quality_rules(&pool).await.unwrap().len();
    create_quality_rule(
        &pool,
        &CreateQualityRuleInput {
            blocks_publish: false,
            name: "gap_fix_test_rule".to_owned(),
            asset: "serving.demo".to_owned(),
            dimension: "completeness".to_owned(),
            threshold: ">= 90%".to_owned(),
            severity: "high".to_owned(),
        },
    )
    .await
    .unwrap();
    let after = list_quality_rules(&pool).await.unwrap();
    assert_eq!(after.len(), before + 1);
    assert!(after.iter().any(|r| r.name == "gap_fix_test_rule"));
    Ok(())
}

/// Same fix, classification side.
#[sqlx::test(migrations = "../../migrations")]
async fn list_classification_rules_surfaces_an_authored_rule(pool: PgPool) -> sqlx::Result<()> {
    let before = list_classification_rules(&pool).await.unwrap().len();
    create_classification_rule(
        &pool,
        &CreateClassificationRuleInput {
            asset: "gap.fix.asset".to_owned(),
            column: None,
            classification: "internal".to_owned(),
            masking_rule: None,
        },
    )
    .await
    .unwrap();
    let after = list_classification_rules(&pool).await.unwrap();
    assert_eq!(after.len(), before + 1);
    assert!(after.iter().any(|r| r.asset == "gap.fix.asset"));
    Ok(())
}

/// Same fix, residency side.
#[sqlx::test(migrations = "../../migrations")]
async fn list_residency_rules_surfaces_an_authored_rule(pool: PgPool) -> sqlx::Result<()> {
    let before = list_residency_rules(&pool).await.unwrap().len();
    create_residency_rule(
        &pool,
        &CreateResidencyRuleInput {
            tenant: "gap-fix-tenant".to_owned(),
            classification: "internal".to_owned(),
            approved_sites: vec!["Jakarta on-prem".to_owned()],
            cross_site_allowed: false,
            allowed_output: "Aggregates only".to_owned(),
        },
    )
    .await
    .unwrap();
    let after = list_residency_rules(&pool).await.unwrap();
    assert_eq!(after.len(), before + 1);
    assert!(after.iter().any(|r| r.tenant == "gap-fix-tenant"));
    Ok(())
}

/// The `0003_governance` seed is safe to apply twice, same convention as
/// `tests/identity.rs`'s `seed_is_idempotent_when_applied_twice`.
#[sqlx::test(migrations = "../../migrations")]
async fn seed_is_idempotent_when_applied_twice(pool: PgPool) -> sqlx::Result<()> {
    let seed = include_str!("../../../migrations/0004_seed_governance.sql");
    sqlx::raw_sql(seed).execute(&pool).await?;

    assert_eq!(list_policies(&pool).await.unwrap().len(), 2);
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM quality_rule")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count.0, 2);
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM classification_rule")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count.0, 2);
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM residency_rule")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count.0, 2);
    Ok(())
}

// ── Dataset SLA (WS5 item E1, Y6) ────────────────────────────────────────

/// No SLA authored for a table yet -> `None`, and the table starts empty
/// (no seed for `dataset_sla`).
#[sqlx::test(migrations = "../../migrations")]
async fn expected_interval_minutes_for_is_none_with_no_authored_row(
    pool: PgPool,
) -> sqlx::Result<()> {
    assert_eq!(
        list_dataset_sla(&pool).await.unwrap(),
        [] as [lakehouse_store::governance::DatasetSla; 0]
    );
    let interval = expected_interval_minutes_for(&pool, "gold.orders")
        .await
        .unwrap();
    assert_eq!(interval, None);
    Ok(())
}

/// `upsert_dataset_sla` inserts on first call and updates in place on a
/// second call for the same `table_name` (the `ON CONFLICT` upsert), and
/// `list_dataset_sla`/`expected_interval_minutes_for` both see the result.
#[sqlx::test(migrations = "../../migrations")]
async fn upsert_dataset_sla_round_trips_insert_then_update(pool: PgPool) -> sqlx::Result<()> {
    let created = upsert_dataset_sla(
        &pool,
        &DatasetSla {
            table_name: "gold.orders".to_owned(),
            expected_interval_minutes: 60,
            owner: Some("Data Engineering".to_owned()),
        },
    )
    .await
    .unwrap();
    assert_eq!(created.expected_interval_minutes, 60);
    assert_eq!(created.owner.as_deref(), Some("Data Engineering"));

    let listed = list_dataset_sla(&pool).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].table_name, "gold.orders");

    let interval = expected_interval_minutes_for(&pool, "gold.orders")
        .await
        .unwrap();
    assert_eq!(interval, Some(60));

    let updated = upsert_dataset_sla(
        &pool,
        &DatasetSla {
            table_name: "gold.orders".to_owned(),
            expected_interval_minutes: 30,
            owner: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(updated.expected_interval_minutes, 30);
    assert_eq!(updated.owner, None);
    assert_eq!(
        list_dataset_sla(&pool).await.unwrap().len(),
        1,
        "upsert must not duplicate the row"
    );
    Ok(())
}

/// The database `CHECK (expected_interval_minutes > 0)` rejects a
/// zero-or-negative interval — this is the actual guarantee behind the
/// route-level rejection in `routes::governance::put_sla` (WS5 plan review
/// U12: both layers are tested, not just one).
#[sqlx::test(migrations = "../../migrations")]
async fn upsert_dataset_sla_rejects_a_non_positive_interval_at_the_database(
    pool: PgPool,
) -> sqlx::Result<()> {
    let err = upsert_dataset_sla(
        &pool,
        &DatasetSla {
            table_name: "gold.orders".to_owned(),
            expected_interval_minutes: 0,
            owner: None,
        },
    )
    .await
    .expect_err("the CHECK constraint must reject a zero interval");
    assert!(matches!(err, StoreError::Database(_)), "{err:?}");
    Ok(())
}

/// Deleting a rule returns what was deleted, once; an unknown id — or one
/// that is not a UUID at all — deletes nothing and is not an error.
#[sqlx::test(migrations = "../../migrations")]
async fn delete_quality_rule_returns_the_rule_and_only_once(pool: PgPool) -> sqlx::Result<()> {
    let created = create_quality_rule(
        &pool,
        &CreateQualityRuleInput {
            blocks_publish: false,
            name: "orders_id_unique".to_owned(),
            asset: "silver.orders".to_owned(),
            dimension: "uniqueness".to_owned(),
            threshold: "id unique".to_owned(),
            severity: "high".to_owned(),
        },
    )
    .await
    .unwrap();
    let before = list_quality_rules(&pool).await.unwrap().len();

    let deleted = delete_quality_rule(&pool, &created.id).await.unwrap();
    assert_eq!(deleted.map(|r| r.name), Some("orders_id_unique".to_owned()));
    assert_eq!(list_quality_rules(&pool).await.unwrap().len(), before - 1);

    assert!(
        delete_quality_rule(&pool, &created.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        delete_quality_rule(&pool, "not-a-uuid")
            .await
            .unwrap()
            .is_none()
    );
    Ok(())
}

/// Rewriting a rule changes what it checks and keeps its name and id; a
/// dimension left out stays as it was; an unknown id rewrites nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn update_quality_rule_rewrites_it_in_place(pool: PgPool) -> sqlx::Result<()> {
    let created = create_quality_rule(
        &pool,
        &CreateQualityRuleInput {
            blocks_publish: false,
            name: "email_complete".to_owned(),
            asset: "serving.mart_customer_segment".to_owned(),
            dimension: "completeness".to_owned(),
            threshold: ">= 95%".to_owned(),
            severity: "high".to_owned(),
        },
    )
    .await
    .unwrap();
    let rewrite = UpdateQualityRuleInput {
        blocks_publish: None,
        asset: "silver.customers".to_owned(),
        threshold: "email not null >= 95%".to_owned(),
        severity: "medium".to_owned(),
        dimension: None,
    };

    let updated = update_quality_rule(&pool, &created.id, &rewrite)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.id, created.id);
    assert_eq!(updated.name, "email_complete");
    assert_eq!(updated.asset, "silver.customers");
    assert_eq!(updated.threshold, "email not null >= 95%");
    assert_eq!(updated.severity, "medium");
    assert_eq!(updated.dimension, "completeness");
    let listed = list_quality_rules(&pool).await.unwrap();
    assert!(listed.contains(&updated));

    let with_dimension = UpdateQualityRuleInput {
        blocks_publish: None,
        dimension: Some("validity".to_owned()),
        ..rewrite.clone()
    };
    let updated = update_quality_rule(&pool, &created.id, &with_dimension)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.dimension, "validity");

    for unknown in ["00000000-0000-4000-8000-000000000000", "not-a-uuid"] {
        assert!(
            update_quality_rule(&pool, unknown, &rewrite)
                .await
                .unwrap()
                .is_none()
        );
    }
    Ok(())
}

fn masking_policy(name: &str, activate: bool) -> CreatePolicyInput {
    CreatePolicyInput {
        name: name.to_owned(),
        kind: "Column mask".to_owned(),
        subjects: "Analyst".to_owned(),
        resources: "bronze.customers".to_owned(),
        effect: "Permit with obligation".to_owned(),
        conditions: Some(
            r#"{"roles":["Analyst"],"table":"bronze.customers","mask":["email"]}"#.to_owned(),
        ),
        activate,
        owner: None,
    }
}

/// A draft can be enforced and an enforced policy stopped; each change of
/// status is a new version, and asking for the status it already has is
/// not one.
#[sqlx::test(migrations = "../../migrations")]
async fn set_policy_status_enforces_and_stops_a_policy(pool: PgPool) -> sqlx::Result<()> {
    let draft = create_policy(&pool, &masking_policy("mask_email", false))
        .await
        .unwrap();
    assert_eq!((draft.status.as_str(), draft.version), ("draft", 1));

    let enforced = set_policy_status(&pool, &draft.id, "ready")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((enforced.status.as_str(), enforced.version), ("ready", 2));
    assert_eq!(enforced.conditions, draft.conditions);

    let again = set_policy_status(&pool, &draft.id, "ready")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((again.status.as_str(), again.version), ("ready", 2));
    assert_eq!(again.updated_at, enforced.updated_at);

    let stopped = set_policy_status(&pool, &draft.id, "draft")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((stopped.status.as_str(), stopped.version), ("draft", 3));

    for unknown in ["00000000-0000-4000-8000-000000000000", "not-a-uuid"] {
        assert!(
            set_policy_status(&pool, unknown, "ready")
                .await
                .unwrap()
                .is_none()
        );
    }
    Ok(())
}

/// Deleting a policy returns what was deleted — with the status it had —
/// once; an unknown id deletes nothing and is not an error.
#[sqlx::test(migrations = "../../migrations")]
async fn delete_policy_returns_the_policy_and_only_once(pool: PgPool) -> sqlx::Result<()> {
    let created = create_policy(&pool, &masking_policy("mask_email", true))
        .await
        .unwrap();
    let before = list_policies(&pool).await.unwrap().len();

    let deleted = delete_policy(&pool, &created.id).await.unwrap().unwrap();
    assert_eq!(deleted.name, "mask_email");
    assert_eq!(deleted.status, "ready");
    assert_eq!(list_policies(&pool).await.unwrap().len(), before - 1);

    assert!(delete_policy(&pool, &created.id).await.unwrap().is_none());
    assert!(delete_policy(&pool, "not-a-uuid").await.unwrap().is_none());
    Ok(())
}

/// A classification rule can be taken back: the delete returns the rule
/// that stopped applying, once, and leaves an older rule for the same
/// column in place to apply again.
#[sqlx::test(migrations = "../../migrations")]
async fn delete_classification_rule_returns_the_rule_and_only_once(
    pool: PgPool,
) -> sqlx::Result<()> {
    let input = |level: &str| CreateClassificationRuleInput {
        asset: "bronze.customers".to_owned(),
        column: Some("phone".to_owned()),
        classification: level.to_owned(),
        masking_rule: None,
    };
    let older = create_classification_rule(&pool, &input("confidential"))
        .await
        .unwrap();
    let newer = create_classification_rule(&pool, &input("restricted"))
        .await
        .unwrap();

    let deleted = delete_classification_rule(&pool, &newer.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(deleted.classification, "restricted");
    assert_eq!(deleted.column.as_deref(), Some("phone"));
    let left: Vec<String> = list_classification_rules(&pool)
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.asset == "bronze.customers")
        .map(|r| r.id)
        .collect();
    assert_eq!(left, vec![older.id]);

    assert!(
        delete_classification_rule(&pool, &newer.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        delete_classification_rule(&pool, "not-a-uuid")
            .await
            .unwrap()
            .is_none()
    );
    Ok(())
}

/// A freshness SLA can be removed, which leaves the table with none; a
/// table that has none removes nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn delete_dataset_sla_removes_one_tables_target(pool: PgPool) -> sqlx::Result<()> {
    for table in ["silver.orders", "serving.mart_orders"] {
        upsert_dataset_sla(
            &pool,
            &DatasetSla {
                table_name: table.to_owned(),
                expected_interval_minutes: 60,
                owner: None,
            },
        )
        .await
        .unwrap();
    }

    let removed = delete_dataset_sla(&pool, "silver.orders")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(removed.expected_interval_minutes, 60);
    let left: Vec<String> = list_dataset_sla(&pool)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.table_name)
        .collect();
    assert!(left.contains(&"serving.mart_orders".to_owned()));
    assert!(!left.contains(&"silver.orders".to_owned()));

    assert!(
        delete_dataset_sla(&pool, "silver.orders")
            .await
            .unwrap()
            .is_none()
    );
    Ok(())
}

/// BLD-17 P11: a rule's `blocks_publish` is stored on create, read back on
/// the list, and an update that does not send it keeps it — an editor that
/// does not know the switch cannot silently stop blocking.
#[sqlx::test(migrations = "../../migrations")]
async fn a_rule_is_stored_with_blocks_publish_and_an_update_without_it_keeps_it(
    pool: PgPool,
) -> sqlx::Result<()> {
    let created = create_quality_rule(
        &pool,
        &CreateQualityRuleInput {
            blocks_publish: true,
            name: "publishing_gate".to_owned(),
            asset: "silver.orders_clean".to_owned(),
            dimension: "completeness".to_owned(),
            threshold: "rows >= 1".to_owned(),
            severity: "high".to_owned(),
        },
    )
    .await
    .unwrap();
    assert!(
        created.blocks_publish,
        "a rule created with the switch on must read back on"
    );
    let listed = list_quality_rules(&pool).await.unwrap();
    let stored = listed
        .iter()
        .find(|rule| rule.id == created.id)
        .expect("the created rule is listed");
    assert!(stored.blocks_publish);

    let updated = update_quality_rule(
        &pool,
        &created.id,
        &UpdateQualityRuleInput {
            blocks_publish: None,
            asset: "silver.orders_clean".to_owned(),
            threshold: "rows >= 2".to_owned(),
            severity: "medium".to_owned(),
            dimension: None,
        },
    )
    .await
    .unwrap()
    .expect("the rule exists");
    assert_eq!(updated.threshold, "rows >= 2");
    assert!(
        updated.blocks_publish,
        "an update without the field keeps the stored switch"
    );

    let cleared = update_quality_rule(
        &pool,
        &created.id,
        &UpdateQualityRuleInput {
            blocks_publish: Some(false),
            asset: updated.asset.clone(),
            threshold: updated.threshold.clone(),
            severity: updated.severity.clone(),
            dimension: None,
        },
    )
    .await
    .unwrap()
    .expect("the rule exists");
    assert!(!cleared.blocks_publish, "Some(false) turns the switch off");
    Ok(())
}
