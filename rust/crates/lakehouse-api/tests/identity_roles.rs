//! ADM-4 T1: an administrator changes what a user may do — a user's role
//! set (D1) and a user's tenant membership (D2) — under the escalation
//! rules of D5, and every change is audited (D6).
//!
//! Before this, roles and tenants could be granted only at invite time
//! (`POST /api/identity/users`) and a tenant could be added afterwards
//! (`PUT /api/identity/users/{id}/tenants/{tenant_id}`), but nothing
//! could take a role away or take a tenant away.
//!
//! The tests live in a module named `identity` so the plan's
//! `cargo test -p lakehouse-api identity` filter runs them: an
//! integration test's name is its function's path inside the test
//! binary, and a bare function name would never match that filter.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use lakehouse_store::uploads::claim_table;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

use common::{
    TestApp, create_principal_with_permissions, session_cookie_for_user, spin_up, spin_up_with_env,
};

mod identity {
    use super::*;

    /// The seeded `Meridian Group` tenant (`0002_seed_identity.sql`).
    const MERIDIAN_GROUP: &str = "11111111-1111-4111-8111-000000000001";

    /// The seeded `Meridian Retail` tenant (`0002_seed_identity.sql`).
    const MERIDIAN_RETAIL: &str = "11111111-1111-4111-8111-000000000002";

    /// One audit row, as the audit test reads it: the action, the
    /// resource it names, the principal that acted, and its arguments.
    type AuditRow = (String, Option<String>, Option<String>, Option<Value>);

    // ── helpers ──────────────────────────────────────────────────────────

    /// Send a request with an optional session cookie and an optional
    /// JSON body; return the status and the parsed body.
    async fn request(
        app: &TestApp,
        method: &str,
        uri: &str,
        cookie: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", cookie);
        }
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let payload = body.map_or_else(String::new, |value| value.to_string());
        let response = app
            .router
            .clone()
            .oneshot(builder.body(Body::from(payload)).expect("build request"))
            .await
            .expect("router never fails a request outright");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// `PUT /api/identity/users/{id}/roles` with the given role names.
    async fn set_roles(
        app: &TestApp,
        cookie: &str,
        user: Uuid,
        roles: &[&str],
    ) -> (StatusCode, Value) {
        request(
            app,
            "PUT",
            &format!("/api/identity/users/{user}/roles"),
            Some(cookie),
            Some(json!({ "roles": roles })),
        )
        .await
    }

    /// `DELETE /api/identity/users/{id}/tenants/{tenant_id}`.
    async fn remove_from_tenant(
        app: &TestApp,
        cookie: &str,
        user: Uuid,
        tenant: &str,
    ) -> (StatusCode, Value) {
        request(
            app,
            "DELETE",
            &format!("/api/identity/users/{user}/tenants/{tenant}"),
            Some(cookie),
            None,
        )
        .await
    }

    /// The role names a user holds, read straight from the database (not
    /// through the route), so a test can tell "the route answered with
    /// this" from "the route answered with this AND the database agrees".
    async fn stored_roles(pool: &PgPool, user: Uuid) -> Vec<String> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT r.name FROM app_user_role ur JOIN role r ON r.id = ur.role_id \
             WHERE ur.user_id = $1 ORDER BY r.name",
        )
        .bind(user)
        .fetch_all(pool)
        .await
        .expect("read the user's role memberships");
        rows.into_iter().map(|(name,)| name).collect()
    }

    /// Leave the deployment with exactly ONE user holding the unrestricted
    /// `*:*` grant: the seeded Platform Admin (`fajar@meridian.example`)
    /// gives theirs up.
    ///
    /// Needed by the "the last administrator cannot be demoted" test: with
    /// the seeded admin still in place, there would always be a second
    /// administrator and the rule could never be reached.
    async fn leave_one_administrator(pool: &PgPool) {
        sqlx::query(
            "DELETE FROM app_user_role \
             WHERE role_id = (SELECT id FROM role WHERE name = 'Platform Admin')",
        )
        .execute(pool)
        .await
        .expect("the seeded Platform Admin gives up the unrestricted role");
    }

    // ── the tests ────────────────────────────────────────────────────────

    /// ADM-4 D1: the route REPLACES the user's local role set with exactly
    /// the names the request carries, and the database agrees.
    #[tokio::test]
    async fn setting_the_roles_replaces_the_users_role_set() {
        let app = spin_up().await;
        let admin = create_principal_with_permissions(&app.pool, "*:*").await;
        let admin_cookie = session_cookie_for_user(&app.pool, admin).await;
        let target = create_principal_with_permissions(&app.pool, "query:read").await;
        assert_eq!(stored_roles(&app.pool, target).await.len(), 1);

        let (status, body) = set_roles(&app, &admin_cookie, target, &["Analyst", "Approver"]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["roles"], json!(["Analyst", "Approver"]));

        let stored = stored_roles(&app.pool, target).await;
        assert_eq!(stored, vec!["Analyst".to_owned(), "Approver".to_owned()]);

        // A second call replaces the set again — it does not add to it.
        let (status, body) = set_roles(&app, &admin_cookie, target, &["Data Engineer"]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["roles"], json!(["Data Engineer"]));
        assert_eq!(
            stored_roles(&app.pool, target).await,
            vec!["Data Engineer".to_owned()]
        );
    }

    /// ADM-4 D1: an unknown role name is a 400, and the user's roles are
    /// left exactly as they were.
    #[tokio::test]
    async fn an_unknown_role_name_is_a_400_and_changes_nothing() {
        let app = spin_up().await;
        let admin = create_principal_with_permissions(&app.pool, "*:*").await;
        let admin_cookie = session_cookie_for_user(&app.pool, admin).await;
        let target = create_principal_with_permissions(&app.pool, "query:read").await;
        let before = stored_roles(&app.pool, target).await;

        let (status, body) = set_roles(&app, &admin_cookie, target, &["No Such Role"]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap_or_default()
                .contains("No Such Role"),
            "the refusal names the role that does not exist: {body}"
        );
        assert_eq!(
            stored_roles(&app.pool, target).await,
            before,
            "a refused change must leave the roles alone"
        );
    }

    /// ADM-4 D5: only an unrestricted caller may GRANT a role that holds
    /// `*:*`. Anyone else gets the same 404 an unknown user gets, body for
    /// body, so a probe learns nothing.
    #[tokio::test]
    async fn a_caller_without_the_unrestricted_grant_gets_404_for_granting_platform_admin() {
        let app = spin_up().await;
        let caller = create_principal_with_permissions(&app.pool, "identity:write").await;
        let caller_cookie = session_cookie_for_user(&app.pool, caller).await;
        let target = create_principal_with_permissions(&app.pool, "query:read").await;
        let before = stored_roles(&app.pool, target).await;

        let (status, body) = set_roles(&app, &caller_cookie, target, &["Platform Admin"]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // The same answer as for a user id that does not exist at all.
        let (unknown_status, unknown_body) = request(
            &app,
            "PUT",
            &format!("/api/identity/users/{}/roles", Uuid::new_v4()),
            Some(&caller_cookie),
            Some(json!({ "roles": ["Platform Admin"] })),
        )
        .await;
        assert_eq!(unknown_status, StatusCode::NOT_FOUND, "{unknown_body}");
        assert_eq!(
            body, unknown_body,
            "no oracle for which accounts hold the unrestricted grant"
        );

        assert_eq!(
            stored_roles(&app.pool, target).await,
            before,
            "a refused change must leave the roles alone"
        );
    }

    /// SEC-93 / QA LH-ADM-16-04: an invite is a role grant, so it obeys
    /// ADM-4 D5's grant rule too. Before this, a delegated identity
    /// manager (a role with `identity:read` + `identity:write`, and no
    /// `*:*`) could invite a user straight into Platform Admin — the
    /// account came back active with `*:*` and its temporary password.
    ///
    /// The refusal is the SAME 404 the role-assignment route answers with,
    /// and nothing is created.
    #[tokio::test]
    async fn a_caller_without_the_unrestricted_grant_cannot_invite_a_platform_admin() {
        let app = spin_up().await;
        let caller =
            create_principal_with_permissions(&app.pool, "identity:read, identity:write").await;
        let caller_cookie = session_cookie_for_user(&app.pool, caller).await;
        let username = format!("escalated-{}", Uuid::new_v4().simple());

        let (status, body) = request(
            &app,
            "POST",
            "/api/identity/users",
            Some(&caller_cookie),
            Some(json!({
                "name": "Escalated Invite",
                "username": username,
                "roles": ["Platform Admin"],
                "tenants": ["Meridian Retail"],
                "password": { "mode": "generate" },
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(
            body["error"], "record not found",
            "the same refusal the role-assignment rule gives: {body}"
        );

        let created: i64 = sqlx::query_scalar("SELECT count(*) FROM app_user WHERE username = $1")
            .bind(&username)
            .fetch_one(&app.pool)
            .await
            .expect("count the refused invite");
        assert_eq!(created, 0, "a refused invite creates no account");

        // SEC-93 / QA LH-ADM-16-04: the refused grant is on the trail, with
        // the role names it asked for (an invite has no target id yet).
        let rows: Vec<(Option<String>, String, Option<Value>)> = sqlx::query_as(
            "SELECT resource_id, outcome, args FROM audit_event \
             WHERE action = 'identity.user.invite'",
        )
        .fetch_all(&app.pool)
        .await
        .expect("read the invite audit rows");
        assert_eq!(rows.len(), 1, "one row for the refused invite: {rows:?}");
        assert_eq!(rows[0].0, None);
        assert_eq!(rows[0].1, "refused");
        assert_eq!(
            rows[0].2.as_ref().expect("the row names the roles")["roles"],
            json!(["Platform Admin"])
        );
        // QA LH-ADM-16-06 (`ADM-28`): a denied invite also names the
        // username that was being created.
        assert_eq!(
            rows[0].2.as_ref().expect("the row names the username")["username"],
            json!(username)
        );
    }

    /// SEC-93 / QA LH-EXTRA-10 and QA LH-ADM-16-06: every refused
    /// `identity.user.*` write against a protected account leaves exactly
    /// ONE `refused` row naming the actor, the attempted action and the
    /// target id — and the caller's answer is byte-identical to the one an
    /// unknown id gets.
    #[tokio::test]
    async fn refused_writes_against_a_protected_user_are_audited_with_the_target() {
        let app = spin_up().await;
        let caller =
            create_principal_with_permissions(&app.pool, "identity:read, identity:write").await;
        let caller_cookie = session_cookie_for_user(&app.pool, caller).await;
        let target = create_principal_with_permissions(&app.pool, "*:*").await;
        let missing = Uuid::new_v4();

        let actions = [
            "identity.user.roles.set",
            "identity.user.deactivate",
            "identity.user.reactivate",
            "identity.user.password_reset",
        ];
        for (method, suffix, body) in [
            ("PUT", "roles", Some(json!({ "roles": ["Analyst"] }))),
            ("POST", "deactivate", None),
            ("POST", "reactivate", None),
            ("POST", "reset-password", None),
        ] {
            let (status, refusal) = request(
                &app,
                method,
                &format!("/api/identity/users/{target}/{suffix}"),
                Some(&caller_cookie),
                body.clone(),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "{method} …/{suffix}: {refusal}"
            );

            let (missing_status, missing_refusal) = request(
                &app,
                method,
                &format!("/api/identity/users/{missing}/{suffix}"),
                Some(&caller_cookie),
                body,
            )
            .await;
            assert_eq!(missing_status, StatusCode::NOT_FOUND);
            assert_eq!(
                refusal, missing_refusal,
                "the protected refusal stays byte-identical to an unknown id"
            );
        }

        let rows: Vec<(String, Option<String>, Option<String>, String)> = sqlx::query_as(
            "SELECT action, resource_id, principal_id, outcome FROM audit_event \
             WHERE action = ANY($1) AND outcome = 'refused' ORDER BY action",
        )
        .bind(&actions[..])
        .fetch_all(&app.pool)
        .await
        .expect("read the refused rows");
        assert_eq!(rows.len(), 4, "one row per refused write: {rows:?}");
        // The query orders by action, so compare against the sorted set.
        let mut expected = actions;
        expected.sort_unstable();
        assert_eq!(
            rows.iter()
                .map(|(action, ..)| action.as_str())
                .collect::<Vec<_>>(),
            expected,
            "one row per attempted action"
        );
        for (action, resource_id, principal_id, outcome) in &rows {
            assert_eq!(
                resource_id.as_deref(),
                Some(target.to_string().as_str()),
                "{action} names the target as the caller gave it"
            );
            assert_eq!(
                principal_id.as_deref(),
                Some(caller.to_string().as_str()),
                "{action} names the actor"
            );
            assert_eq!(outcome, "refused", "{action}");
        }
    }

    /// SEC-93 / QA LH-ADM-16-06: an administrator's self-deactivation is
    /// refused with the same 400 as before, and the attempt is on the trail
    /// with the caller's own id.
    #[tokio::test]
    async fn an_administrator_self_deactivation_is_refused_and_audited() {
        let app = spin_up().await;
        let admin = create_principal_with_permissions(&app.pool, "*:*").await;
        let admin_cookie = session_cookie_for_user(&app.pool, admin).await;

        let (status, refusal) = request(
            &app,
            "POST",
            &format!("/api/identity/users/{admin}/deactivate"),
            Some(&admin_cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refusal}");

        let rows: Vec<(Option<String>, Option<String>, String)> = sqlx::query_as(
            "SELECT resource_id, principal_id, outcome FROM audit_event \
             WHERE action = 'identity.user.deactivate'",
        )
        .fetch_all(&app.pool)
        .await
        .expect("read the refusal row");
        assert_eq!(rows.len(), 1, "exactly one row: {rows:?}");
        assert_eq!(rows[0].0.as_deref(), Some(admin.to_string().as_str()));
        assert_eq!(rows[0].1.as_deref(), Some(admin.to_string().as_str()));
        assert_eq!(rows[0].2, "refused");

        let status_after: String = sqlx::query_scalar("SELECT status FROM app_user WHERE id = $1")
            .bind(admin)
            .fetch_one(&app.pool)
            .await
            .expect("re-read the administrator");
        assert_eq!(status_after, "active", "the refused change wrote nothing");
    }

    /// SEC-93 / QA LH-EXTRA-10: a refusal the GATE makes (the caller lacks
    /// `identity:write`) names the account the attempt was aimed at.
    #[tokio::test]
    async fn a_gate_refusal_of_an_identity_write_names_the_target() {
        let app = spin_up().await;
        let nobody = create_principal_with_permissions(&app.pool, "query:read").await;
        let cookie = session_cookie_for_user(&app.pool, nobody).await;
        let target = create_principal_with_permissions(&app.pool, "query:read").await;

        let (status, _) = request(
            &app,
            "POST",
            &format!("/api/identity/users/{target}/deactivate"),
            Some(&cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let row: (Option<String>, String) = sqlx::query_as(
            "SELECT resource_id, outcome FROM audit_event \
             WHERE action = 'identity.user.deactivate'",
        )
        .fetch_one(&app.pool)
        .await
        .expect("read the gate's refusal row");
        assert_eq!(row.0.as_deref(), Some(target.to_string().as_str()));
        assert_eq!(row.1, "refused");
    }

    /// SEC-93 / QA LH-ADM-12-01 (2): an OIDC account whose `IdP` group is
    /// mapped to Platform Admin holds `*:*` at runtime while its record's
    /// `roles` stays empty. The protected-user rule reads the effective
    /// grants, so a delegated identity manager is refused every write
    /// against it with the SAME 404 a local administrator gets.
    #[tokio::test]
    async fn delegated_writes_against_an_sso_mapped_admin_are_refused() {
        let app = spin_up().await;
        let caller =
            create_principal_with_permissions(&app.pool, "identity:read, identity:write").await;
        let caller_cookie = session_cookie_for_user(&app.pool, caller).await;

        // The target: no `app_user_role` rows, an external identity, and a
        // session recording the mapped role exactly as the OIDC callback does.
        let target = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO app_user (id, name, username, email) VALUES ($1, 'SSO Admin', $2, $3)",
        )
        .bind(target)
        .bind(format!("sso-admin-{}", target.simple()))
        .bind(format!("sso-admin-{target}@meridian.example"))
        .execute(&app.pool)
        .await
        .expect("insert the SSO-linked target");
        sqlx::query(
            "INSERT INTO auth_identity (provider, external_subject, app_user_id) \
             VALUES ('oidc:test', $1, $2)",
        )
        .bind(format!("subject-{target}"))
        .bind(target)
        .execute(&app.pool)
        .await
        .expect("link the external identity");
        let _session = lakehouse_auth::session::create_session(
            &app.pool,
            target,
            lakehouse_auth::session::DEFAULT_SESSION_TTL,
            None,
            None,
            &["Platform Admin".to_owned()],
        )
        .await
        .expect("record the mapped role on a session");

        for (method, suffix, body) in [
            ("PUT", "roles", Some(json!({ "roles": ["Analyst"] }))),
            ("POST", "deactivate", None),
            ("POST", "reactivate", None),
            ("POST", "reset-password", None),
        ] {
            let (status, refusal) = request(
                &app,
                method,
                &format!("/api/identity/users/{target}/{suffix}"),
                Some(&caller_cookie),
                body,
            )
            .await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "{method} …/{suffix} against an SSO admin: {refusal}"
            );
            assert_eq!(
                refusal["error"], "record not found",
                "the same answer a local administrator gets: {refusal}"
            );
        }

        let (status, has_local_roles): (String, bool) = sqlx::query_as(
            "SELECT status, EXISTS (SELECT 1 FROM app_user_role WHERE user_id = $1) \
             FROM app_user WHERE id = $1",
        )
        .bind(target)
        .fetch_one(&app.pool)
        .await
        .expect("re-read the untouched account");
        assert_eq!(status, "active", "no refused write changed the status");
        assert!(!has_local_roles, "no refused write granted a local role");

        // SEC-93 / QA LH-ADM-12-01 (1): the Users list names the mapped role
        // read-only, so the account is not shown as role-less.
        let (status, list) = request(
            &app,
            "GET",
            "/api/identity/users",
            Some(&caller_cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let row = list
            .as_array()
            .expect("a list of users")
            .iter()
            .find(|user| user["id"] == target.to_string())
            .expect("the SSO account in the list");
        assert_eq!(row["roles"], json!([]), "no local roles");
        assert_eq!(
            row["ssoRoles"],
            json!(["Platform Admin"]),
            "the mapped role is served read-only: {row}"
        );
    }

    /// `PR #825 review 1`: a recorded mapping that grants no `*:*` is a
    /// known answer, so an SSO Analyst stays manageable by a delegated
    /// identity manager. Before the review fix, the fail-closed rule
    /// protected every external account, so these two ordinary writes were
    /// refused with the protected-user 404.
    #[tokio::test]
    async fn a_delegated_identity_manager_can_manage_an_sso_analyst() {
        let app = spin_up().await;
        let caller =
            create_principal_with_permissions(&app.pool, "identity:read, identity:write").await;
        let caller_cookie = session_cookie_for_user(&app.pool, caller).await;

        let target = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO app_user (id, name, username, email) VALUES ($1, 'SSO Analyst', $2, $3)",
        )
        .bind(target)
        .bind(format!("sso-analyst-{}", target.simple()))
        .bind(format!("sso-analyst-{target}@meridian.example"))
        .execute(&app.pool)
        .await
        .expect("insert the SSO-linked target");
        sqlx::query(
            "INSERT INTO auth_identity (provider, external_subject, app_user_id) \
             VALUES ('oidc:test', $1, $2)",
        )
        .bind(format!("subject-{target}"))
        .bind(target)
        .execute(&app.pool)
        .await
        .expect("link the external identity");
        let _session = lakehouse_auth::session::create_session(
            &app.pool,
            target,
            lakehouse_auth::session::DEFAULT_SESSION_TTL,
            None,
            None,
            &["Analyst".to_owned()],
        )
        .await
        .expect("record the ordinary mapped role on a session");

        let (status, body) = set_roles(&app, &caller_cookie, target, &["Approver"]).await;
        assert_eq!(status, StatusCode::OK, "the role change: {body}");
        assert_eq!(body["roles"], json!(["Approver"]));

        let (status, body) = request(
            &app,
            "POST",
            &format!("/api/identity/users/{target}/deactivate"),
            Some(&caller_cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "the status change: {body}");
        assert_eq!(body["status"], "inactive");
    }

    /// ADM-4 D5, the other side of the same rule: only an unrestricted
    /// caller may change the roles of a user who HOLDS `*:*`. The rule is
    /// about the TARGET here, not about the role being granted.
    #[tokio::test]
    async fn a_caller_without_the_unrestricted_grant_gets_404_for_an_unrestricted_user() {
        let app = spin_up().await;
        let caller = create_principal_with_permissions(&app.pool, "identity:write").await;
        let caller_cookie = session_cookie_for_user(&app.pool, caller).await;
        let target = create_principal_with_permissions(&app.pool, "*:*").await;

        let (status, body) = set_roles(&app, &caller_cookie, target, &["Analyst"]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(
            stored_roles(&app.pool, target).await.len(),
            1,
            "the unrestricted user keeps its role"
        );
    }

    /// ADM-4 D5: a change that would leave NO active user holding `*:*`
    /// is refused with a 409, and the change is rolled back with it.
    ///
    /// The deployment is left with exactly one user holding `*:*` — the
    /// one making the call — so the change it asks for is the one that
    /// would leave nobody.
    #[tokio::test]
    async fn the_last_unrestricted_user_cannot_lose_the_unrestricted_grant() {
        let app = spin_up().await;
        leave_one_administrator(&app.pool).await;
        let admin = create_principal_with_permissions(&app.pool, "*:*").await;
        let admin_cookie = session_cookie_for_user(&app.pool, admin).await;

        // The deployment now has exactly one unrestricted user: `admin`.
        let (status, body) = set_roles(&app, &admin_cookie, admin, &["Analyst"]).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            stored_roles(&app.pool, admin).await.len(),
            1,
            "the refused change must be rolled back"
        );
    }

    /// ADM-4 D5: a caller may not remove their OWN unrestricted grant, even
    /// when the deployment would still have an administrator afterwards.
    /// The refusal is a 400 about the request — the caller is the target,
    /// so it is not a "no such record" answer.
    #[tokio::test]
    async fn a_caller_may_not_remove_their_own_unrestricted_grant() {
        let app = spin_up().await;
        let admin = create_principal_with_permissions(&app.pool, "*:*").await;
        let admin_cookie = session_cookie_for_user(&app.pool, admin).await;
        // A second administrator, so the deployment-wide rule (409) does
        // not apply and the self-rule does.
        let _second = create_principal_with_permissions(&app.pool, "*:*").await;

        let (status, body) = set_roles(&app, &admin_cookie, admin, &["Analyst"]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            stored_roles(&app.pool, admin).await.len(),
            1,
            "the caller keeps the unrestricted role"
        );
    }

    /// ADM-4 D2 / ADM-30: a user can be taken out of a tenant while they
    /// still hold another one, and the membership really goes away.
    #[tokio::test]
    async fn removing_a_user_from_a_tenant_takes_the_membership_away() {
        let app = spin_up().await;
        let admin = create_principal_with_permissions(&app.pool, "*:*").await;
        let admin_cookie = session_cookie_for_user(&app.pool, admin).await;
        let target = create_principal_with_permissions(&app.pool, "query:read").await;
        for tenant in [MERIDIAN_GROUP, MERIDIAN_RETAIL] {
            sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
                .bind(target)
                .bind(uuid::Uuid::parse_str(tenant).unwrap())
                .execute(&app.pool)
                .await
                .expect("put the target in a tenant first");
        }

        let (status, body) = remove_from_tenant(&app, &admin_cookie, target, MERIDIAN_GROUP).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body["tenants"]
                .as_array()
                .is_some_and(|tenants| !tenants.iter().any(|t| t == MERIDIAN_GROUP)),
            "the tenant is gone from the user's tenants: {body}"
        );
        assert_eq!(
            body["tenants"],
            json!(["Meridian Retail"]),
            "the user keeps their other tenant: {body}"
        );

        let memberships: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM app_user_tenant WHERE user_id = $1 AND tenant_id = $2",
        )
        .bind(target)
        .bind(uuid::Uuid::parse_str(MERIDIAN_GROUP).unwrap())
        .fetch_one(&app.pool)
        .await
        .expect("count the memberships");
        assert_eq!(memberships, 0, "the membership row is gone");

        let remaining: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM app_user_tenant WHERE user_id = $1 AND tenant_id = $2",
        )
        .bind(target)
        .bind(uuid::Uuid::parse_str(MERIDIAN_RETAIL).unwrap())
        .fetch_one(&app.pool)
        .await
        .expect("count the remaining membership");
        assert_eq!(remaining, 1, "the other tenant's membership stays");
    }

    /// ADM-30 / QA `LH-EXTRA-06`: a user's last tenant cannot be removed.
    /// The refusal is a 409 with a fixed sentence, the membership row
    /// stays exactly as it was, and the attempt is on the audit trail as
    /// refused (not as an executed removal).
    #[tokio::test]
    async fn removing_a_users_last_tenant_is_refused_and_changes_nothing() {
        let app = spin_up().await;
        let admin = create_principal_with_permissions(&app.pool, "*:*").await;
        let admin_cookie = session_cookie_for_user(&app.pool, admin).await;
        let target = create_principal_with_permissions(&app.pool, "query:read").await;
        sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
            .bind(target)
            .bind(uuid::Uuid::parse_str(MERIDIAN_GROUP).unwrap())
            .execute(&app.pool)
            .await
            .expect("put the target in its only tenant");

        let (status, body) = remove_from_tenant(&app, &admin_cookie, target, MERIDIAN_GROUP).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "A user's last tenant cannot be removed.");

        let memberships: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM app_user_tenant WHERE user_id = $1 AND tenant_id = $2",
        )
        .bind(target)
        .bind(uuid::Uuid::parse_str(MERIDIAN_GROUP).unwrap())
        .fetch_one(&app.pool)
        .await
        .expect("count the membership");
        assert_eq!(
            memberships, 1,
            "the refused removal leaves the membership row alone"
        );

        let rows: Vec<(String, Option<String>, String, Option<Value>)> = sqlx::query_as(
            "SELECT action, resource_id, outcome, args FROM audit_event \
             WHERE action = 'identity.user.tenant.remove'",
        )
        .fetch_all(&app.pool)
        .await
        .expect("read the tenant removal audit rows");
        assert_eq!(
            rows.len(),
            1,
            "one refused row and no executed row: {rows:?}"
        );
        assert_eq!(rows[0].1.as_deref(), Some(target.to_string().as_str()));
        assert_eq!(rows[0].2, "refused");
        assert_eq!(
            rows[0]
                .3
                .as_ref()
                .and_then(|args| args["tenantId"].as_str()),
            Some(MERIDIAN_GROUP)
        );
    }

    /// ADM-30 / QA `LH-EXTRA-06`: removing a tenant the user is not in is
    /// still the same idempotent 200 even when they hold one other tenant
    /// — nothing was removed, so the last-tenant guard does not fire.
    #[tokio::test]
    async fn removing_a_tenant_the_user_is_not_in_succeeds_without_touching_their_only_tenant() {
        let app = spin_up().await;
        let admin = create_principal_with_permissions(&app.pool, "*:*").await;
        let admin_cookie = session_cookie_for_user(&app.pool, admin).await;
        let target = create_principal_with_permissions(&app.pool, "query:read").await;
        sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
            .bind(target)
            .bind(uuid::Uuid::parse_str(MERIDIAN_GROUP).unwrap())
            .execute(&app.pool)
            .await
            .expect("put the target in its only tenant");

        let (status, body) = remove_from_tenant(&app, &admin_cookie, target, MERIDIAN_RETAIL).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["tenants"], json!(["Meridian Group"]));
        let memberships: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM app_user_tenant WHERE user_id = $1 AND tenant_id = $2",
        )
        .bind(target)
        .bind(uuid::Uuid::parse_str(MERIDIAN_GROUP).unwrap())
        .fetch_one(&app.pool)
        .await
        .expect("count the membership");
        assert_eq!(memberships, 1, "the only tenant stays");
    }

    /// ADM-4 D2: the "who may" rule is the add's rule — an unrestricted
    /// caller, or a member of that tenant. Anyone else gets the same 404
    /// as for a tenant that does not exist.
    #[tokio::test]
    async fn removing_a_user_from_a_tenant_needs_the_caller_to_be_allowed_there() {
        let app = spin_up().await;
        let caller = create_principal_with_permissions(&app.pool, "identity:write").await;
        let caller_cookie = session_cookie_for_user(&app.pool, caller).await;
        let target = create_principal_with_permissions(&app.pool, "query:read").await;

        let (status, body) = remove_from_tenant(&app, &caller_cookie, target, MERIDIAN_GROUP).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // The same answer as for a tenant that does not exist.
        let (unknown_status, unknown_body) = remove_from_tenant(
            &app,
            &caller_cookie,
            target,
            "99999999-9999-4999-8999-000000000099",
        )
        .await;
        assert_eq!(unknown_status, StatusCode::NOT_FOUND, "{unknown_body}");
        assert_eq!(body, unknown_body, "one body for both");
    }

    /// ADM-4 D6: both changes are audited, naming the actor, the target,
    /// and — for a role change — the role names before and after.
    #[tokio::test]
    async fn the_changes_are_audited_with_the_actor_the_target_and_the_roles() {
        let app = spin_up().await;
        let admin = create_principal_with_permissions(&app.pool, "*:*").await;
        let admin_cookie = session_cookie_for_user(&app.pool, admin).await;
        let target = create_principal_with_permissions(&app.pool, "query:read").await;
        for tenant in [MERIDIAN_GROUP, MERIDIAN_RETAIL] {
            sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
                .bind(target)
                .bind(uuid::Uuid::parse_str(tenant).unwrap())
                .execute(&app.pool)
                .await
                .expect("put the target in a tenant first");
        }

        let (status, body) = set_roles(&app, &admin_cookie, target, &["Analyst"]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = remove_from_tenant(&app, &admin_cookie, target, MERIDIAN_RETAIL).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let rows: Vec<AuditRow> = sqlx::query_as(
            "SELECT action, resource_id, principal_id, args FROM audit_event \
             WHERE action IN ('identity.user.roles.set', 'identity.user.tenant.remove') \
             ORDER BY at",
        )
        .fetch_all(&app.pool)
        .await
        .expect("read the audit rows");
        assert_eq!(rows.len(), 2, "one row per change: {rows:?}");

        let roles_row = rows
            .iter()
            .find(|(action, _, _, _)| action == "identity.user.roles.set")
            .expect("the role change is audited");
        assert_eq!(roles_row.1.as_deref(), Some(target.to_string().as_str()));
        assert_eq!(roles_row.2.as_deref(), Some(admin.to_string().as_str()));
        let args = roles_row.3.as_ref().expect("the role change carries args");
        let old_roles = args["oldRoles"]
            .as_array()
            .expect("the audit names the roles the user held");
        assert_eq!(old_roles.len(), 1, "one role before the change: {args}");
        assert_eq!(args["newRoles"], json!(["Analyst"]), "new: {args}");

        let tenant_row = rows
            .iter()
            .find(|(action, _, _, _)| action == "identity.user.tenant.remove")
            .expect("the tenant removal is audited");
        assert_eq!(tenant_row.1.as_deref(), Some(target.to_string().as_str()));
        assert_eq!(tenant_row.2.as_deref(), Some(admin.to_string().as_str()));
    }
    mod role_admin {
        //! `WEB-3` S3a-D2: a role can be edited and deleted, and the two
        //! refusals say what stands in the way.

        use super::*;
        use std::collections::HashMap;

        use wiremock::matchers::{body_string_contains, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        /// The seeded `Analyst` role, which people hold (`0002_seed_identity.sql`).
        const SEEDED_ANALYST: &str = "22222222-2222-4222-8222-000000000001";

        /// The upload table Meridian Group — the tenant that owns the shared
        /// catalog — holds once an upload claims it.
        const GROUP_TABLE: &str = "group_orders";

        /// The upload table Meridian Retail holds once an upload claims it.
        const RETAIL_TABLE: &str = "retail_orders";

        /// `POST /api/identity/roles` and return the new role's id.
        async fn create_role(app: &TestApp, cookie: &str, name: &str) -> String {
            let (status, body) = request(
                app,
                "POST",
                "/api/identity/roles",
                Some(cookie),
                Some(json!({ "name": name, "permissions": "query:read", "description": "first" })),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            body["id"].as_str().expect("the new role's id").to_owned()
        }

        /// `PUT /api/identity/roles/{id}`.
        async fn update_role(
            app: &TestApp,
            cookie: &str,
            id: &str,
            name: &str,
            permissions: &str,
        ) -> (StatusCode, Value) {
            request(
                app,
                "PUT",
                &format!("/api/identity/roles/{id}"),
                Some(cookie),
                Some(json!({
                    "name": name,
                    "permissions": permissions,
                    "description": "changed",
                })),
            )
            .await
        }

        /// `POST /api/governance/policies` — an access rule whose structured
        /// `conditions` name `role`, `true` for enforced and `false` for a
        /// draft. Returns the rule's id.
        async fn create_rule_naming(
            app: &TestApp,
            cookie: &str,
            name: &str,
            role: &str,
            activate: bool,
        ) -> String {
            let (status, body) = request(
                app,
                "POST",
                "/api/governance/policies",
                Some(cookie),
                Some(json!({
                    "name": name,
                    "kind": "Masking",
                    "subjects": format!("Everyone who holds {role}"),
                    "resources": "serving.mart_customer_segment",
                    "effect": "Permit with obligation",
                    "conditions": json!({
                        "roles": [role],
                        "table": "serving.mart_customer_segment",
                        "mask": ["email"],
                    })
                    .to_string(),
                    "activate": activate,
                })),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            body["id"].as_str().expect("the new rule's id").to_owned()
        }

        /// The app's deployment with a `ClickHouse` stand-in for the one
        /// lookup a rule-writing request makes: `SEC-83` has `POST
        /// /api/governance/policies` check the bound table before it stores
        /// (`SEC-80`'s presence check, asked through `system.columns` for a
        /// `serving.` table). These tests never test absence, so the
        /// stand-in answers only that one table, present, and mounts
        /// nothing else: wiremock's 404 keeps any other query loud.
        async fn spin_up_with_the_rule_table_present() -> TestApp {
            let ch = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("system.columns"))
                .and(body_string_contains("database = 'serving'"))
                .and(body_string_contains("table = 'mart_customer_segment'"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "meta": [
                        {"name": "name", "type": "String"},
                        {"name": "type", "type": "String"}
                    ],
                    "data": [{"name": "email", "type": "String"}],
                    "rows": 1,
                })))
                .mount(&ch)
                .await;
            let mut env = HashMap::new();
            env.insert("CH_URL".to_owned(), ch.uri());
            spin_up_with_env(&env).await
        }

        /// Both tenants claim their upload table, the way an upload does.
        async fn claim_the_uploads(pool: &PgPool) {
            for (tenant, table) in [
                (MERIDIAN_GROUP, GROUP_TABLE),
                (MERIDIAN_RETAIL, RETAIL_TABLE),
            ] {
                let claimed = claim_table(
                    pool,
                    tenant.parse::<Uuid>().expect("a seeded tenant id"),
                    table,
                    &format!("upload-{table}"),
                )
                .await
                .expect("claim the upload table");
                assert!(claimed, "the tenant must hold the claim on {table}");
            }
        }

        /// A principal that holds exactly `permissions` and belongs to
        /// exactly `tenant`, as a session cookie.
        async fn cookie_in_tenant(pool: &PgPool, permissions: &str, tenant: &str) -> String {
            let user = create_principal_with_permissions(pool, permissions).await;
            sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
                .bind(user)
                .bind(tenant.parse::<Uuid>().expect("a seeded tenant id"))
                .execute(pool)
                .await
                .expect("add the membership");
            session_cookie_for_user(pool, user).await
        }

        /// `POST /api/governance/policies` — an access rule whose structured
        /// `conditions` name `role` and bind an upload table, enforced. The
        /// caller must hold `policy:write`, belong to the tenant whose
        /// reach covers `table`, and the table must be present, or the
        /// route refuses (`SEC-83`). Returns the rule's id.
        async fn create_rule_naming_table(
            app: &TestApp,
            cookie: &str,
            name: &str,
            role: &str,
            table: &str,
        ) -> String {
            let (status, body) = request(
                app,
                "POST",
                "/api/governance/policies",
                Some(cookie),
                Some(json!({
                    "name": name,
                    "kind": "Masking",
                    "subjects": format!("Everyone who holds {role}"),
                    "resources": "tenant-scoped tables",
                    "effect": "Permit with obligation",
                    "conditions": json!({
                        "roles": [role],
                        "table": table,
                        "mask": ["email"],
                    })
                    .to_string(),
                    "activate": true,
                })),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            body["id"].as_str().expect("the new rule's id").to_owned()
        }

        /// The deployment of the reach tests: the catalog's tenant named,
        /// an Iceberg query database, and a `ClickHouse` stand-in answering
        /// the `DESCRIBE` of both claimed upload tables present — the
        /// presence check `POST /api/governance/policies` makes for a
        /// `bronze.` table (`SEC-80`'s model). Any other `DESCRIBE` finds
        /// no mock, so wiremock's 404 keeps it loud.
        async fn spin_up_with_the_upload_tables_present() -> TestApp {
            let ch = MockServer::start().await;
            for table in [GROUP_TABLE, RETAIL_TABLE] {
                Mock::given(method("POST"))
                    .and(body_string_contains("DESCRIBE TABLE"))
                    .and(body_string_contains(format!("bronze.{table}")))
                    .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                        "meta": [
                            {"name": "name", "type": "String"},
                            {"name": "type", "type": "String"}
                        ],
                        "data": [{"name": "email", "type": "String"}],
                        "rows": 1,
                    })))
                    .with_priority(1)
                    .mount(&ch)
                    .await;
            }
            let mut env = HashMap::new();
            env.insert("CH_URL".to_owned(), ch.uri());
            env.insert("CATALOG_TENANT_ID".to_owned(), MERIDIAN_GROUP.to_owned());
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            spin_up_with_env(&env).await
        }

        /// The stored name and conditions of an access rule.
        async fn stored_rule(pool: &PgPool, id: &str) -> (String, Option<String>) {
            sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT name, conditions FROM policy WHERE id = $1",
            )
            .bind(uuid::Uuid::parse_str(id).expect("a uuid"))
            .fetch_one(pool)
            .await
            .expect("read the policy row")
        }

        /// `DELETE /api/identity/roles/{id}`.
        async fn delete_role(app: &TestApp, cookie: &str, id: &str) -> (StatusCode, Value) {
            request(
                app,
                "DELETE",
                &format!("/api/identity/roles/{id}"),
                Some(cookie),
                None,
            )
            .await
        }

        /// The stored name, permissions and description of `id`.
        async fn stored_role(pool: &PgPool, id: &str) -> Option<(String, String, String)> {
            sqlx::query_as::<_, (String, String, String)>(
                "SELECT name, permissions, description FROM role WHERE id = $1",
            )
            .bind(uuid::Uuid::parse_str(id).expect("a uuid"))
            .fetch_optional(pool)
            .await
            .expect("read the role row")
        }

        #[tokio::test]
        async fn a_role_is_rewritten_and_both_bundles_are_audited() {
            let app = spin_up().await;
            let admin = create_principal_with_permissions(&app.pool, "identity:write").await;
            let admin_cookie = session_cookie_for_user(&app.pool, admin).await;
            let id = create_role(&app, &admin_cookie, "Reviewers").await;

            let (status, body) =
                update_role(&app, &admin_cookie, &id, "Senior Reviewers", "policy:write").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["name"], json!("Senior Reviewers"));
            assert_eq!(body["permissions"], json!("policy:write"));
            assert_eq!(body["description"], json!("changed"));
            assert_eq!(
                stored_role(&app.pool, &id).await,
                Some((
                    "Senior Reviewers".to_owned(),
                    "policy:write".to_owned(),
                    "changed".to_owned()
                ))
            );

            let (action, resource_id, principal_id, args): AuditRow = sqlx::query_as(
                "SELECT action, resource_id, principal_id, args FROM audit_event \
             WHERE action = 'identity.role.update'",
            )
            .fetch_one(&app.pool)
            .await
            .expect("the rewrite is audited");
            assert_eq!(action, "identity.role.update");
            assert_eq!(resource_id.as_deref(), Some(id.as_str()));
            assert_eq!(principal_id.as_deref(), Some(admin.to_string().as_str()));
            let args = args.expect("the audit names what changed");
            assert_eq!(args["oldName"], json!("Reviewers"));
            assert_eq!(args["newName"], json!("Senior Reviewers"));
            assert_eq!(args["oldPermissions"], json!("query:read"));
            assert_eq!(args["newPermissions"], json!("policy:write"));
        }

        #[tokio::test]
        async fn a_rename_onto_a_taken_name_is_409_and_changes_nothing() {
            let app = spin_up().await;
            let admin = create_principal_with_permissions(&app.pool, "identity:write").await;
            let admin_cookie = session_cookie_for_user(&app.pool, admin).await;
            let id = create_role(&app, &admin_cookie, "Reviewers").await;

            // `Analyst` is the seeded role's name; `role_name_unique` refuses it.
            let (status, body) =
                update_role(&app, &admin_cookie, &id, "Analyst", "query:read").await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(
                stored_role(&app.pool, &id).await,
                Some((
                    "Reviewers".to_owned(),
                    "query:read".to_owned(),
                    "first".to_owned()
                )),
                "the refused rename leaves the row alone"
            );
        }

        /// `WEB-3` review R2: an access rule names a role by NAME in its
        /// structured `conditions`, so renaming the role would take the
        /// rule's masks and row filters away from everyone who holds it —
        /// silently, and for data the role must not see. While any rule
        /// names the old name the rename is refused with 409, and neither
        /// the role nor the rule is written. A draft counts too: it is
        /// enforced the moment someone makes it ready. The holder here is
        /// an operator, so both rules sit in reach and both are named.
        #[tokio::test]
        async fn a_rename_is_refused_while_an_access_rule_names_the_role() {
            let app = spin_up_with_the_rule_table_present().await;
            let admin = create_principal_with_permissions(&app.pool, "*:*").await;
            let admin_cookie = session_cookie_for_user(&app.pool, admin).await;
            let id = create_role(&app, &admin_cookie, "Reviewers").await;
            let draft =
                create_rule_naming(&app, &admin_cookie, "Draft masking", "Reviewers", false).await;
            let live =
                create_rule_naming(&app, &admin_cookie, "Live row filter", "Reviewers", true).await;

            let (status, body) =
                update_role(&app, &admin_cookie, &id, "Senior Reviewers", "query:read").await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            let sentence = body["error"]
                .as_str()
                .expect("the refusal is a fixed sentence");
            // The sentence counts every rule that names the role and names
            // up to three of them, newest first (`SEC-83` follow-up). The store's
            // order is `created_at DESC, name`, and the two requests may
            // land on the same timestamp, so either order is the sentence.
            let live_first = "This role is named by 2 access rules (Live row filter, \
                              Draft masking…). Change those rules first, or keep the \
                              role's name.";
            let draft_first = "This role is named by 2 access rules (Draft masking, \
                               Live row filter…). Change those rules first, or keep \
                               the role's name.";
            assert!(
                sentence == live_first || sentence == draft_first,
                "{sentence}"
            );

            assert_eq!(
                stored_role(&app.pool, &id).await,
                Some((
                    "Reviewers".to_owned(),
                    "query:read".to_owned(),
                    "first".to_owned()
                )),
                "the refused rename leaves the role alone"
            );
            assert_eq!(stored_rule(&app.pool, &draft).await.0, "Draft masking");
            assert!(
                stored_rule(&app.pool, &live)
                    .await
                    .1
                    .as_deref()
                    .is_some_and(|conditions| conditions.contains("Reviewers")),
                "the rule still names the role"
            );
            let audits: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM audit_event WHERE action = 'identity.role.update'",
            )
            .fetch_one(&app.pool)
            .await
            .expect("count the role-update audit rows");
            assert_eq!(audits, 0, "nothing was written, so nothing is audited");
        }

        /// `SEC-83` follow-up: the refusal names only the
        /// rules whose tables the caller's reach covers. Meridian Group's
        /// `identity:write` holder renames a role that both tenants' rules
        /// name — Group's on its own upload table, Retail's on its own — and
        /// the 409 still counts both rules, but names only Group's: the
        /// other tenant's rule's name, and its table, stay out of the
        /// answer, and nothing is written.
        #[tokio::test]
        async fn a_rename_refusal_names_only_the_rules_of_tables_the_caller_can_reach() {
            let app = spin_up_with_the_upload_tables_present().await;
            claim_the_uploads(&app.pool).await;
            let group_writer = cookie_in_tenant(&app.pool, "policy:write", MERIDIAN_GROUP).await;
            let retail_writer = cookie_in_tenant(&app.pool, "policy:write", MERIDIAN_RETAIL).await;
            let admin = cookie_in_tenant(&app.pool, "identity:write", MERIDIAN_GROUP).await;
            let id = create_role(&app, &admin, "Reviewers").await;
            create_rule_naming_table(
                &app,
                &group_writer,
                "Group reviewers mask",
                "Reviewers",
                &format!("bronze.{GROUP_TABLE}"),
            )
            .await;
            create_rule_naming_table(
                &app,
                &retail_writer,
                "Retail reviewers mask",
                "Reviewers",
                &format!("bronze.{RETAIL_TABLE}"),
            )
            .await;

            let (status, body) =
                update_role(&app, &admin, &id, "Senior Reviewers", "query:read").await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            let body_text = body.to_string();
            assert!(
                !body_text.contains("Retail reviewers mask"),
                "the other tenant's rule is not named: {body}"
            );
            assert!(
                !body_text.contains(RETAIL_TABLE),
                "the answer carries no trace of the other tenant's table: {body}"
            );
            let sentence = body["error"]
                .as_str()
                .expect("the refusal is a fixed sentence");
            assert_eq!(
                sentence,
                "This role is named by 2 access rules (Group reviewers mask…). \
                 Change those rules first, or keep the role's name.",
                "{sentence}"
            );

            assert_eq!(
                stored_role(&app.pool, &id).await,
                Some((
                    "Reviewers".to_owned(),
                    "query:read".to_owned(),
                    "first".to_owned()
                )),
                "the refused rename leaves the role alone"
            );
        }

        /// A rule the caller cannot reach still blocks the rename — the
        /// count is read from every rule that names the role, so the block
        /// survives (`SEC-83` follow-up) — but the answer names nothing: the one
        /// rule that names the role is Retail's, on a table outside Group's
        /// reach, so the names part is empty.
        #[tokio::test]
        async fn a_rule_outside_the_callers_reach_still_blocks_the_rename_without_being_named() {
            let app = spin_up_with_the_upload_tables_present().await;
            claim_the_uploads(&app.pool).await;
            let retail_writer = cookie_in_tenant(&app.pool, "policy:write", MERIDIAN_RETAIL).await;
            let admin = cookie_in_tenant(&app.pool, "identity:write", MERIDIAN_GROUP).await;
            let id = create_role(&app, &admin, "Reviewers").await;
            create_rule_naming_table(
                &app,
                &retail_writer,
                "Retail reviewers mask",
                "Reviewers",
                &format!("bronze.{RETAIL_TABLE}"),
            )
            .await;

            let (status, body) =
                update_role(&app, &admin, &id, "Senior Reviewers", "query:read").await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            let sentence = body["error"]
                .as_str()
                .expect("the refusal is a fixed sentence");
            assert_eq!(
                sentence,
                "This role is named by 1 access rules. Change those rules first, or \
                 keep the role's name.",
                "{sentence}"
            );
            let body_text = body.to_string();
            assert!(
                !body_text.contains("Retail reviewers mask"),
                "the other tenant's rule is not named: {body}"
            );
            assert!(
                !body_text.contains(RETAIL_TABLE),
                "the answer carries no trace of the other tenant's table: {body}"
            );
            assert_eq!(
                stored_role(&app.pool, &id).await,
                Some((
                    "Reviewers".to_owned(),
                    "query:read".to_owned(),
                    "first".to_owned()
                )),
                "the refused rename leaves the role alone"
            );
        }

        /// `WEB-3` review R2, the other side: nothing names the role, so the
        /// rename goes through — a rule that names someone else does not
        /// stand in its way.
        #[tokio::test]
        async fn a_rename_is_allowed_when_no_access_rule_names_the_role() {
            let app = spin_up_with_the_rule_table_present().await;
            let admin = create_principal_with_permissions(&app.pool, "*:*").await;
            let admin_cookie = session_cookie_for_user(&app.pool, admin).await;
            let id = create_role(&app, &admin_cookie, "Reviewers").await;
            let _elsewhere =
                create_rule_naming(&app, &admin_cookie, "Analyst masking", "Analyst", true).await;

            let (status, body) =
                update_role(&app, &admin_cookie, &id, "Senior Reviewers", "policy:write").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["name"], json!("Senior Reviewers"));
            assert_eq!(
                stored_role(&app.pool, &id).await,
                Some((
                    "Senior Reviewers".to_owned(),
                    "policy:write".to_owned(),
                    "changed".to_owned()
                ))
            );
        }

        /// `WEB-3` review R2: only the name is dangerous. The same name kept,
        /// with a new description and permission list, is still allowed while
        /// a rule names the role — the rule keeps applying to exactly the
        /// people it applied to before.
        #[tokio::test]
        async fn a_description_only_edit_is_allowed_while_an_access_rule_names_the_role() {
            let app = spin_up_with_the_rule_table_present().await;
            let admin = create_principal_with_permissions(&app.pool, "*:*").await;
            let admin_cookie = session_cookie_for_user(&app.pool, admin).await;
            let id = create_role(&app, &admin_cookie, "Reviewers").await;
            let _rule =
                create_rule_naming(&app, &admin_cookie, "Draft masking", "Reviewers", false).await;

            // Same name, same permissions: the description is all that changes.
            let (status, body) =
                update_role(&app, &admin_cookie, &id, "Reviewers", "query:read").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["name"], json!("Reviewers"));
            assert_eq!(body["description"], json!("changed"));
            assert_eq!(
                stored_role(&app.pool, &id).await,
                Some((
                    "Reviewers".to_owned(),
                    "query:read".to_owned(),
                    "changed".to_owned()
                ))
            );
        }

        #[tokio::test]
        async fn a_blank_name_is_a_400() {
            let app = spin_up().await;
            let admin = create_principal_with_permissions(&app.pool, "identity:write").await;
            let admin_cookie = session_cookie_for_user(&app.pool, admin).await;
            let id = create_role(&app, &admin_cookie, "Reviewers").await;

            let (status, body) = update_role(&app, &admin_cookie, &id, "   ", "query:read").await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(
                stored_role(&app.pool, &id).await.map(|(name, _, _)| name),
                Some("Reviewers".to_owned())
            );
        }

        #[tokio::test]
        async fn an_unknown_role_id_is_404_for_both_routes() {
            let app = spin_up().await;
            let admin = create_principal_with_permissions(&app.pool, "identity:write").await;
            let admin_cookie = session_cookie_for_user(&app.pool, admin).await;
            let unknown = uuid::Uuid::new_v4().to_string();

            let (status, body) = update_role(&app, &admin_cookie, &unknown, "Ghost", "").await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
            let (status, body) = delete_role(&app, &admin_cookie, &unknown).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        }

        #[tokio::test]
        async fn a_role_nobody_holds_is_deleted_and_audited() {
            let app = spin_up().await;
            let admin = create_principal_with_permissions(&app.pool, "identity:write").await;
            let admin_cookie = session_cookie_for_user(&app.pool, admin).await;
            let id = create_role(&app, &admin_cookie, "Reviewers").await;

            let (status, body) = delete_role(&app, &admin_cookie, &id).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
            assert_eq!(stored_role(&app.pool, &id).await, None);

            let (action, resource_id, principal_id, _): AuditRow = sqlx::query_as(
                "SELECT action, resource_id, principal_id, args FROM audit_event \
             WHERE action = 'identity.role.delete'",
            )
            .fetch_one(&app.pool)
            .await
            .expect("the delete is audited");
            assert_eq!(action, "identity.role.delete");
            assert_eq!(resource_id.as_deref(), Some(id.as_str()));
            assert_eq!(principal_id.as_deref(), Some(admin.to_string().as_str()));
        }

        /// The plan's fixed sentence, with the count of people who hold it, and
        /// never the foreign key's own text (principle 4).
        #[tokio::test]
        async fn a_role_people_still_hold_is_refused_with_the_count() {
            let app = spin_up().await;
            let admin = create_principal_with_permissions(&app.pool, "identity:write").await;
            let admin_cookie = session_cookie_for_user(&app.pool, admin).await;
            let id = create_role(&app, &admin_cookie, "Reviewers").await;
            let holder = create_principal_with_permissions(&app.pool, "query:read").await;
            sqlx::query("INSERT INTO app_user_role (user_id, role_id) VALUES ($1, $2)")
                .bind(holder)
                .bind(uuid::Uuid::parse_str(&id).expect("a uuid"))
                .execute(&app.pool)
                .await
                .expect("one person holds the new role");

            let (status, body) = delete_role(&app, &admin_cookie, &id).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(
                body["error"],
                json!("This role is still given to 1 people. Take it away from them first.")
            );
            assert!(stored_role(&app.pool, &id).await.is_some(), "not deleted");
        }

        /// The built-in refusal comes first: a seeded role has members too, and
        /// the answer says the stronger, permanent fact.
        #[tokio::test]
        async fn a_built_in_role_cannot_be_deleted() {
            let app = spin_up().await;
            let admin = create_principal_with_permissions(&app.pool, "identity:write").await;
            let admin_cookie = session_cookie_for_user(&app.pool, admin).await;

            let (status, body) = delete_role(&app, &admin_cookie, SEEDED_ANALYST).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["error"], json!("A built-in role cannot be deleted."));
            assert!(stored_role(&app.pool, SEEDED_ANALYST).await.is_some());
        }

        #[tokio::test]
        async fn an_unknown_token_gives_400_naming_it() {
            let app = spin_up().await;
            let admin = create_principal_with_permissions(&app.pool, "identity:write").await;
            let admin_cookie = session_cookie_for_user(&app.pool, admin).await;

            // 1. Role create refuses unknown permission token.
            let (status, body) = request(
                &app,
                "POST",
                "/api/identity/roles",
                Some(&admin_cookie),
                Some(json!({
                    "name": "Custom",
                    "permissions": "query:read, unknown:perm, other:bad",
                    "description": "test",
                })),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"], json!("unknown permissions"));
            assert_eq!(body["unknown"], json!(["unknown:perm", "other:bad"]));

            // 2. Service identity create refuses unknown scopes.
            let (status, body) = request(
                &app,
                "POST",
                "/api/identity/service-identities",
                Some(&admin_cookie),
                Some(json!({
                    "name": "test-svc",
                    "scopes": ["query:read", "invalid:scope"],
                    "environment": "production",
                })),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"], json!("unknown permissions"));
            assert_eq!(body["unknown"], json!(["invalid:scope"]));
        }

        #[tokio::test]
        async fn wildcards_area_star_and_star_star_are_accepted() {
            let app = spin_up().await;
            let admin = create_principal_with_permissions(&app.pool, "identity:write").await;
            let admin_cookie = session_cookie_for_user(&app.pool, admin).await;

            // 1. Role create accepts area:* and *:*
            let (status, body) = request(
                &app,
                "POST",
                "/api/identity/roles",
                Some(&admin_cookie),
                Some(json!({
                    "name": "WildcardRole",
                    "permissions": "catalog:*, *:*",
                    "description": "wildcards",
                })),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");

            // 2. Service identity create accepts area:* and *:*
            let (status, body) = request(
                &app,
                "POST",
                "/api/identity/service-identities",
                Some(&admin_cookie),
                Some(json!({
                    "name": "wildcard-svc",
                    "scopes": ["catalog:*", "*:*"],
                    "environment": "production",
                })),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
        }

        #[tokio::test]
        async fn an_existing_unknown_token_survives_an_update() {
            let app = spin_up().await;
            let admin = create_principal_with_permissions(&app.pool, "identity:write").await;
            let admin_cookie = session_cookie_for_user(&app.pool, admin).await;

            let id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO role (id, name, permissions, description) VALUES ($1, $2, $3, $4)",
            )
            .bind(id)
            .bind("OldRole")
            .bind("query:read, notebook:run")
            .bind("legacy role")
            .execute(&app.pool)
            .await
            .expect("insert legacy role");

            // Update preserving the unknown token succeeds.
            let (status, body) = update_role(
                &app,
                &admin_cookie,
                &id.to_string(),
                "OldRoleRenamed",
                "query:read, notebook:run, catalog:read",
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");

            // But adding a NEW unknown token on update is refused.
            let (status, body) = update_role(
                &app,
                &admin_cookie,
                &id.to_string(),
                "OldRoleRenamed",
                "query:read, notebook:run, brand_new:unknown",
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"], json!("unknown permissions"));
            assert_eq!(body["unknown"], json!(["brand_new:unknown"]));
        }

        #[tokio::test]
        async fn the_permissions_route_is_refused_without_identity_read() {
            let app = spin_up().await;
            // 1. Anonymous -> 401
            let (status, _) = request(&app, "GET", "/api/identity/permissions", None, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);

            // 2. Caller without identity:read -> 403
            let plain = create_principal_with_permissions(&app.pool, "query:read").await;
            let plain_cookie = session_cookie_for_user(&app.pool, plain).await;
            let (status, _) = request(
                &app,
                "GET",
                "/api/identity/permissions",
                Some(&plain_cookie),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);

            // 3. Caller with identity:read -> 200, returns catalog list
            let reader = create_principal_with_permissions(&app.pool, "identity:read").await;
            let reader_cookie = session_cookie_for_user(&app.pool, reader).await;
            let (status, body) = request(
                &app,
                "GET",
                "/api/identity/permissions",
                Some(&reader_cookie),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let arr = body.as_array().expect("array of permissions");
            // `ADM-13` D2 added five catalogue entries in this branch
            // (`assistant:use`, `assistant:ask`, `ops:read`, `governance:read`,
            // `alert:read`), `OPS-8` added `usage:read`, and `SEC-66` added
            // `gold:read` and `agent:read`, so the catalogue is 37 and the
            // fixture `tests/fixtures/permissions.json` holds the same 37
            // (`permission_catalog::the_committed_fixture_equals_the_catalog`).
            // The count is still literal on purpose: a route that listed a
            // different catalogue would fail here.
            assert_eq!(arr.len(), 37);
            assert_eq!(arr[0]["name"], json!("catalog:read"));
            assert_eq!(arr[0]["area"], json!("Data"));
            assert!(arr[0]["description"].is_string());
        }
    }
}
