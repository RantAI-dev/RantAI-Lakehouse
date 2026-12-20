//! Integration tests for `lakehouse_auth::repository` against a real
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
//! Every test below provisions a database with all migrations applied
//! (including `0002_seed_identity`), so the `mock/identity.ts` fixture set
//! is present.

#![allow(clippy::unwrap_used, clippy::expect_used)]

// Force-links `lakehouse-test-support` so its `#[ctor]` Postgres
// testcontainer bootstrap actually runs for this test binary (an
// unreferenced dev-dependency's rlib member can otherwise be dropped
// by the linker before its ctor section is ever considered).
use lakehouse_test_support as _;

use lakehouse_auth::AuthError;
use lakehouse_auth::repository::{
    active_oidc_mapped_roles, load_principal_for_user, user_holds_unrestricted,
};
use lakehouse_auth::session::{
    DEFAULT_SESSION_TTL, create_session, revoke_session, validate_session,
};
use sqlx::PgPool;
use uuid::Uuid;

/// Rina Wijaya (seeded) holds `Analyst` + `Approver` and belongs to
/// `meridian-group`. `load_principal_for_user` must merge both roles'
/// permissions and collect the tenant membership.
#[sqlx::test(migrations = "../../migrations")]
async fn loads_a_seeded_users_merged_permissions_and_tenants(pool: PgPool) -> sqlx::Result<()> {
    let rina_id = Uuid::parse_str("33333333-3333-4333-8333-000000000001").unwrap();
    let meridian_group = Uuid::parse_str("11111111-1111-4111-8111-000000000001").unwrap();

    let principal = load_principal_for_user(&pool, rina_id, "local".to_owned(), false)
        .await
        .unwrap();

    assert_eq!(principal.display_name, "Rina Wijaya");
    assert_eq!(principal.provider, "local");
    // Analyst -> query:read, catalog:read, lineage:read
    assert!(principal.has("query:read"));
    assert!(principal.has("catalog:read"));
    // Approver -> agent:approve, policy:review
    assert!(principal.has("agent:approve"));
    assert!(principal.has("policy:review"));
    // Never granted to either role.
    assert!(!principal.has("pipeline:run"));
    assert!(principal.in_tenant(meridian_group));
    Ok(())
}

/// Platform Admin's `*:*` must round-trip through the real column, not
/// just through unit-tested parsing logic.
#[sqlx::test(migrations = "../../migrations")]
async fn platform_admin_wildcard_grants_everything_end_to_end(pool: PgPool) -> sqlx::Result<()> {
    let fajar_id = Uuid::parse_str("33333333-3333-4333-8333-000000000006").unwrap();
    let principal = load_principal_for_user(&pool, fajar_id, "local".to_owned(), false)
        .await
        .unwrap();
    assert!(principal.has("anything:whatsoever"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_unknown_user_id_is_not_found(pool: PgPool) -> sqlx::Result<()> {
    let err = load_principal_for_user(&pool, Uuid::nil(), "local".to_owned(), false)
        .await
        .unwrap_err();
    assert!(matches!(err, AuthError::NotFound));
    Ok(())
}

/// `app_user.last_activity_at`, or `None` when no sign-in has been recorded.
async fn last_activity(pool: &PgPool, user_id: Uuid) -> Option<time::OffsetDateTime> {
    sqlx::query_scalar("SELECT last_activity_at FROM app_user WHERE id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("read app_user.last_activity_at")
}

/// ADM-23 review 1 / QA `LH-EXTRA-04`: building a principal is NOT a
/// sign-in. `routes::render` loads a public board owner, a pipeline loads
/// its run-as account, `routes::catalog_grants` checks another user's
/// grants, and the assistant's tools list candidate users — none of those
/// people did anything, so none of them may be stamped "active now".
#[sqlx::test(migrations = "../../migrations")]
async fn loading_another_users_principal_records_no_activity(pool: PgPool) -> sqlx::Result<()> {
    let rina_id = Uuid::parse_str("33333333-3333-4333-8333-000000000001").unwrap();
    assert_eq!(
        last_activity(&pool, rina_id).await,
        None,
        "0168 clears values that were never a sign-in"
    );

    let principal = load_principal_for_user(&pool, rina_id, "render".to_owned(), false)
        .await
        .unwrap();
    assert_eq!(principal.display_name, "Rina Wijaya");

    assert_eq!(
        last_activity(&pool, rina_id).await,
        None,
        "a board owner whose principal is loaded for a render did not sign in"
    );
    Ok(())
}

/// The positive half of the same rule: a request that carries the user's own
/// live session IS activity. A freshly inserted account is used so the
/// process-local gate cannot have been primed by another test in the same
/// binary (plain `cargo test` runs them in one process).
#[sqlx::test(migrations = "../../migrations")]
async fn a_live_session_request_records_activity(pool: PgPool) -> sqlx::Result<()> {
    let user_id = insert_local_user(&pool, "session-activity").await;
    let token = create_session(
        &pool,
        user_id,
        DEFAULT_SESSION_TTL,
        None,
        None,
        &[] as &[String],
    )
    .await
    .unwrap();
    assert_eq!(last_activity(&pool, user_id).await, None);

    validate_session(&pool, &token).await.unwrap();

    assert!(
        last_activity(&pool, user_id).await.is_some(),
        "a request with a live session records the user's activity"
    );
    Ok(())
}

/// `0020_extend_role_grants.sql` end to end: Bayu Pratama (seeded Data
/// Engineer) must hold the two tokens that migration adds to that role
/// (`workload:cancel`, `alert:write` — gating `POST /api/ops/workloads/{id}/
/// cancel` and `/api/alerts` CRUD in `lakehouse_api::policy`), but neither
/// of the two deliberately Platform-Admin-only tokens from the same
/// change (`agent:manage`, `storage:restore`) — this is a real column
/// read, not just a parsed literal, so it catches the migration failing to
/// apply as much as it catches a typo in the token string.
#[sqlx::test(migrations = "../../migrations")]
async fn data_engineer_gains_workload_cancel_and_alert_write_from_0020(
    pool: PgPool,
) -> sqlx::Result<()> {
    let bayu_id = Uuid::parse_str("33333333-3333-4333-8333-000000000002").unwrap();
    let principal = load_principal_for_user(&pool, bayu_id, "local".to_owned(), false)
        .await
        .unwrap();

    assert!(principal.has("pipeline:read"), "still holds pipeline:*");
    assert!(principal.has("workload:cancel"));
    assert!(principal.has("alert:write"));
    assert!(!principal.has("agent:manage"));
    assert!(!principal.has("storage:restore"));
    Ok(())
}

/// The same migration, from the other side: Platform Admin's `*:*` still
/// satisfies every one of the four new tokens, including the two
/// deliberately admin-only ones with no explicit grant row.
#[sqlx::test(migrations = "../../migrations")]
async fn platform_admin_satisfies_all_four_new_tokens_from_0020(pool: PgPool) -> sqlx::Result<()> {
    let fajar_id = Uuid::parse_str("33333333-3333-4333-8333-000000000006").unwrap();
    let principal = load_principal_for_user(&pool, fajar_id, "local".to_owned(), false)
        .await
        .unwrap();

    assert!(principal.has("agent:manage"));
    assert!(principal.has("workload:cancel"));
    assert!(principal.has("storage:restore"));
    assert!(principal.has("alert:write"));
    Ok(())
}

// ── WS7 item E4: an active, unexpired access_grant widens `permissions`
//    (never `role_names`) ─────────────────────────────────────────────────

/// Inserts one `access_grant` row directly (never through
/// `lakehouse_store::agents::decide_access_request` — this test exercises
/// ONLY `load_principal_for_user`'s read side, WS7 item E4, independent of
/// how the row got there), against a synthetic `approval_item` row it also
/// creates (both `access_grant.approval_id` and `.user_id` are `NOT NULL`
/// foreign keys, so a real referenced row is required either way).
async fn insert_active_grant(
    pool: &PgPool,
    user_id: Uuid,
    permission: &str,
    expires_at: time::OffsetDateTime,
) {
    let approval_id = format!("appr-test-{}", Uuid::new_v4());
    sqlx::query(
        "INSERT INTO approval_item (id, kind, requested_by_user_id, action, status) \
         VALUES ($1, 'access', $2, $3, 'approved')",
    )
    .bind(&approval_id)
    .bind(user_id)
    .bind(format!("access:{permission}"))
    .execute(pool)
    .await
    .expect("seed a synthetic approved access_item");

    let grant_id = format!("grant-test-{}", Uuid::new_v4());
    sqlx::query(
        "INSERT INTO access_grant (id, approval_id, user_id, permission, expires_at) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&grant_id)
    .bind(&approval_id)
    .bind(user_id)
    .bind(permission)
    .bind(expires_at)
    .execute(pool)
    .await
    .expect("seed an access_grant row");
}

/// Failing-test-first for WS7 item E4: before this task,
/// `load_principal_for_user` never read `access_grant` at all, so a
/// principal holding a real, active, unexpired grant for a permission
/// their ROLES do not carry would still fail `principal.has(...)` for it.
/// Quoted failure text (`cargo test -p lakehouse-auth
/// repository::load_principal 2>&1 | tail -30` against the pre-E4 state —
/// run as `cargo test -p lakehouse-auth --test repository`, since this
/// crate's own convention keeps every DB-backed `load_principal_for_user`
/// test in this file, not `src/repository.rs`): `assertion failed:
/// principal.has("catalog:write")` (Rina/Analyst holds `query:read,
/// catalog:read, lineage:read` — never `catalog:write`).
#[sqlx::test(migrations = "../../migrations")]
async fn load_principal_for_user_includes_an_active_access_grant(pool: PgPool) -> sqlx::Result<()> {
    // Rina Wijaya (seeded Analyst): query:read, catalog:read, lineage:read
    // — never catalog:write on her own.
    let rina_id = Uuid::parse_str("33333333-3333-4333-8333-000000000001").unwrap();
    insert_active_grant(
        &pool,
        rina_id,
        "catalog:write",
        time::OffsetDateTime::now_utc() + time::Duration::days(7),
    )
    .await;

    let principal = load_principal_for_user(&pool, rina_id, "local".to_owned(), false)
        .await
        .unwrap();
    assert!(principal.has("catalog:write"));
    // The grant never fabricates a role — Rina's role_names stays exactly
    // her real memberships.
    assert!(!principal.role_names.iter().any(|r| r == "catalog:write"));
    Ok(())
}

/// The before/after half of the same acceptance criterion, from the other
/// side: an EXPIRED grant must never widen access — `expires_at > now()`
/// is checked at read time, not merely by the (separate, cleanup-only)
/// revocation sweep.
#[sqlx::test(migrations = "../../migrations")]
async fn load_principal_for_user_ignores_an_expired_grant(pool: PgPool) -> sqlx::Result<()> {
    let rina_id = Uuid::parse_str("33333333-3333-4333-8333-000000000001").unwrap();
    insert_active_grant(
        &pool,
        rina_id,
        "catalog:write",
        time::OffsetDateTime::now_utc() - time::Duration::days(1),
    )
    .await;

    let principal = load_principal_for_user(&pool, rina_id, "local".to_owned(), false)
        .await
        .unwrap();
    assert!(!principal.has("catalog:write"));
    Ok(())
}

// ── The first tenant is the lowest `tenant_id`, whatever the insert order
//    ───────────────────────────────────────────────────────────────────────

/// A principal's FIRST tenant is who acts when a request carries no
/// `X-Tenant` header — the chat, the saved-query tools and the catalog
/// sample and profile fall back to it — so it must be the same tenant on
/// every request, whatever order the memberships happen to sit in.
///
/// The two memberships below are written with the HIGHER tenant id first, so
/// an unordered read (a sequential scan, which is what the planner picks for
/// this table) hands them back in the order they were written. The lower id
/// must still come first.
#[sqlx::test(migrations = "../../migrations")]
async fn the_first_tenant_is_the_lowest_id_whatever_the_insert_order(
    pool: PgPool,
) -> sqlx::Result<()> {
    let user_id = Uuid::new_v4();
    sqlx::query("INSERT INTO app_user (id, name, username, email) VALUES ($1, $2, $3, $4)")
        .bind(user_id)
        .bind("Tenant Order Probe")
        .bind(format!("tenant-order-{user_id}"))
        .bind(format!("tenant-order-{user_id}@meridian.example"))
        .execute(&pool)
        .await
        .unwrap();

    let lower = Uuid::parse_str("11111111-1111-4111-8111-000000000001").unwrap();
    let higher = Uuid::parse_str("11111111-1111-4111-8111-000000000002").unwrap();

    // The higher id first: the order the rows are written in must not
    // survive into the principal.
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
        .bind(user_id)
        .bind(higher)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
        .bind(user_id)
        .bind(lower)
        .execute(&pool)
        .await
        .unwrap();

    let principal = load_principal_for_user(&pool, user_id, "local".to_owned(), false)
        .await
        .unwrap();

    assert_eq!(principal.tenant_ids, vec![lower, higher]);
    Ok(())
}

// ── SEC-93 / QA LH-ADM-12-01: the protected-user check sees SSO grants ───

/// A local account with a local identity row, no roles, for the "nothing
/// here is an SSO account" half of the tests below.
async fn insert_local_user(pool: &PgPool, label: &str) -> Uuid {
    let user_id = Uuid::new_v4();
    sqlx::query("INSERT INTO app_user (id, name, username, email) VALUES ($1, $2, $3, $4)")
        .bind(user_id)
        .bind(format!("{label} user"))
        .bind(format!("{label}-{user_id}"))
        .bind(format!("{label}-{user_id}@meridian.example"))
        .execute(pool)
        .await
        .expect("insert a local-only test user");
    user_id
}

/// A user whose only way in is an external provider: an `auth_identity`
/// row with `provider <> 'local'` and no password hash (the schema's
/// `auth_identity_local_password_shape` CHECK refuses one).
async fn insert_sso_user(pool: &PgPool, label: &str) -> Uuid {
    let user_id = insert_local_user(pool, label).await;
    sqlx::query(
        "INSERT INTO auth_identity (provider, external_subject, app_user_id) \
         VALUES ('oidc:test', $1, $2)",
    )
    .bind(format!("subject-{user_id}"))
    .bind(user_id)
    .execute(pool)
    .await
    .expect("link an external identity");
    user_id
}

/// SEC-93 / QA LH-ADM-12-01 (2): an account whose `IdP` group is mapped to
/// Platform Admin holds `*:*` at runtime while `app_user_role` stays empty.
/// The protected-user check must read that mapping (recorded on the
/// session by `0045_session_oidc_mapped_roles.sql`), or a delegated
/// identity manager can change an administrator's account.
#[sqlx::test(migrations = "../../migrations")]
async fn an_sso_mapped_platform_admin_holds_the_unrestricted_grant(
    pool: PgPool,
) -> sqlx::Result<()> {
    let user_id = insert_sso_user(&pool, "sso-mapped-admin").await;

    let local_roles: i64 =
        sqlx::query_scalar("SELECT count(*) FROM app_user_role WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(local_roles, 0, "the mapped role is never written locally");

    // Exactly what `routes::auth::oidc_callback` records at sign-in.
    let _session = create_session(
        &pool,
        user_id,
        DEFAULT_SESSION_TTL,
        None,
        None,
        &["Platform Admin".to_owned()],
    )
    .await
    .expect("mint a session with a mapped role");

    let holds = user_holds_unrestricted(&pool, user_id)
        .await
        .expect("read the account's effective grants");
    assert!(
        holds,
        "the mapped Platform Admin must count as an unrestricted account"
    );
    Ok(())
}

/// SEC-93 / QA LH-ADM-12-01 (2), fail closed: with no session row to read
/// a mapping from, the server cannot determine an SSO account's
/// `IdP`-derived grants, so the account is protected rather than left open
/// to a delegated manager.
#[sqlx::test(migrations = "../../migrations")]
async fn an_sso_account_with_no_recorded_mapping_is_protected(pool: PgPool) -> sqlx::Result<()> {
    let user_id = insert_sso_user(&pool, "sso-no-session").await;
    let holds = user_holds_unrestricted(&pool, user_id)
        .await
        .expect("read the account's effective grants");
    assert!(
        holds,
        "an SSO account whose grants cannot be determined is protected"
    );
    Ok(())
}

/// `PR #825 review 1`: a recorded mapping that grants no `*:*` is a KNOWN
/// answer, not an unknown one. An SSO Analyst must stay manageable by a
/// delegated identity manager.
#[sqlx::test(migrations = "../../migrations")]
async fn an_sso_account_mapped_to_an_ordinary_role_is_not_protected(
    pool: PgPool,
) -> sqlx::Result<()> {
    let user_id = insert_sso_user(&pool, "sso-analyst").await;
    let _session = create_session(
        &pool,
        user_id,
        DEFAULT_SESSION_TTL,
        None,
        None,
        &["Analyst".to_owned()],
    )
    .await
    .expect("mint a session mapped to an ordinary role");

    let holds = user_holds_unrestricted(&pool, user_id)
        .await
        .expect("read the account's effective grants");
    assert!(
        !holds,
        "a recorded non-unrestricted mapping is known and is not protected"
    );
    Ok(())
}

/// The same decision for a sign-in that mapped no group at all:
/// `0045_session_oidc_mapped_roles.sql` stores that as an empty array
/// (`NOT NULL DEFAULT '{}'`), which is a recorded mapping too, not an
/// unknown one (`PR #825 review 1`).
#[sqlx::test(migrations = "../../migrations")]
async fn an_sso_account_whose_session_mapped_no_roles_is_not_protected(
    pool: PgPool,
) -> sqlx::Result<()> {
    let user_id = insert_sso_user(&pool, "sso-empty-mapping").await;
    let _session = create_session(
        &pool,
        user_id,
        DEFAULT_SESSION_TTL,
        None,
        None,
        &[] as &[String],
    )
    .await
    .expect("mint a session with no mapped roles");

    let holds = user_holds_unrestricted(&pool, user_id)
        .await
        .expect("read the account's effective grants");
    assert!(
        !holds,
        "a recorded empty mapping is known and is not protected"
    );
    Ok(())
}

/// The other side of the same rule: a local account without the grant is
/// still ordinary, so the check did not become "everyone is protected".
#[sqlx::test(migrations = "../../migrations")]
async fn a_local_account_without_the_grant_is_not_protected(pool: PgPool) -> sqlx::Result<()> {
    let rina_id = Uuid::parse_str("33333333-3333-4333-8333-000000000001").unwrap();
    assert!(
        !user_holds_unrestricted(&pool, rina_id)
            .await
            .expect("read Rina's grants")
    );

    let fajar_id = Uuid::parse_str("33333333-3333-4333-8333-000000000006").unwrap();
    assert!(
        user_holds_unrestricted(&pool, fajar_id)
            .await
            .expect("read the seeded admin's grants")
    );
    Ok(())
}

// ── QA LH-ADM-6-01: render access sees live SSO-mapped roles ─────────────

/// QA `LH-ADM-6-01`: `render::principal_of` rebuilds an SSO user's
/// permissions from the live sessions' `oidc_mapped_roles`. Only unrevoked,
/// unexpired sessions count, so signing out withdraws the mapped roles.
#[sqlx::test(migrations = "../../migrations")]
async fn active_oidc_mapped_roles_reads_only_live_sessions(pool: PgPool) -> sqlx::Result<()> {
    let user_id = insert_sso_user(&pool, "sso-live-mapped-roles").await;
    assert!(
        active_oidc_mapped_roles(&pool, user_id)
            .await
            .expect("read mapped roles")
            .is_empty(),
        "no session means no mapped roles"
    );

    let _live = create_session(
        &pool,
        user_id,
        DEFAULT_SESSION_TTL,
        None,
        None,
        &["Platform Admin".to_owned()],
    )
    .await
    .expect("mint a live mapped session");
    let revoked = create_session(
        &pool,
        user_id,
        DEFAULT_SESSION_TTL,
        None,
        None,
        &["Analyst".to_owned()],
    )
    .await
    .expect("mint a second mapped session");
    revoke_session(&pool, &revoked)
        .await
        .expect("revoke the second session");
    let _expired = create_session(
        &pool,
        user_id,
        time::Duration::seconds(-1),
        None,
        None,
        &["Dashboard Viewer".to_owned()],
    )
    .await
    .expect("mint an expired mapped session");

    assert_eq!(
        active_oidc_mapped_roles(&pool, user_id)
            .await
            .expect("read mapped roles"),
        vec!["Platform Admin".to_owned()],
        "only the live session's mapped role counts"
    );
    assert_eq!(
        active_oidc_mapped_roles(&pool, Uuid::new_v4())
            .await
            .expect("read mapped roles for an unknown user"),
        Vec::<String>::new()
    );
    Ok(())
}
