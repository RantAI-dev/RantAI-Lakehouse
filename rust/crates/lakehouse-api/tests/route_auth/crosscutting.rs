use super::{
    POLICY_TABLE, Policy, StatusCode, TestApp, concretize, create_principal_with_permissions,
    create_zero_permission_principal, platform_admin_user_id, request_with_cookie,
    session_cookie_for_user, spin_up, to_bytes,
};

/// # Authz: authenticated-but-missing-permission -> 403
///
/// Every `Policy::RequiresPermission` entry, hit by a principal
/// authenticated as a real session but holding a role that grants no
/// permissions at all, must come back 403 — never 401 (the principal IS
/// valid) and never anything in the 2xx/4xx-other range (the auth gate
/// runs before the handler, so a permission failure can never be
/// shadowed by, say, a downstream 503).
///
/// Every `Policy::RequiresAuth` entry, hit by that same principal, must
/// NOT be 401: `RequiresAuth` checks only that SOME principal is present,
/// never a specific permission, so a permission-less-but-authenticated
/// caller must be let through the gate (whatever the handler itself then
/// does with an unreachable ClickHouse/Dagster is out of scope here — see
/// the module doc comment).
#[tokio::test]
async fn zero_permission_principal_is_denied_every_gated_route_and_let_past_auth_only_routes() {
    let TestApp { router, pool } = spin_up().await;
    let user_id = create_zero_permission_principal(&pool).await;

    let mut failures = Vec::new();
    for (method, pattern, policy) in POLICY_TABLE {
        // A FRESH session per request: `POST /api/auth/logout` is itself a
        // `POLICY_TABLE` entry, and revokes whatever cookie it is sent
        // with — reusing one cookie across every entry would make that one
        // request poison every entry walked after it. See
        // `common::create_zero_permission_principal`'s doc comment.
        let cookie = session_cookie_for_user(&pool, user_id).await;
        let path = concretize(pattern);
        let resp = request_with_cookie(&router, method, &path, &cookie).await;
        let status = resp.status();
        match policy {
            Policy::RequiresPermission(perm) => {
                if status != StatusCode::FORBIDDEN {
                    failures.push(format!(
                        "{method} {pattern}: a zero-permission principal must get 403 \
                         (missing {perm}), got {status}"
                    ));
                }
            }
            Policy::RequiresAnyPermission(perms) => {
                if status != StatusCode::FORBIDDEN {
                    failures.push(format!(
                        "{method} {pattern}: a zero-permission principal must get 403 \
                         (missing any of {perms:?}), got {status}"
                    ));
                }
            }
            Policy::RequiresAuth => {
                if status == StatusCode::UNAUTHORIZED {
                    failures.push(format!(
                        "{method} {pattern}: RequiresAuth must accept ANY authenticated \
                         principal (no permission check), got 401"
                    ));
                }
            }
            Policy::Public => {}
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

/// # Authz: correctly-permissioned -> not 401/403
///
/// `fajar@meridian.example` (seeded by `0002_seed_identity.sql` with the
/// `Platform Admin` role, whose `permissions = "*:*"`) satisfies every
/// `Policy::RequiresPermission` string in the table by the resource/action
/// wildcard rule (`lakehouse_auth::permissions`) and is obviously a valid
/// `Policy::RequiresAuth` principal — so a session for it must never be
/// refused by the auth gate on ANY of the 122 entries.
#[tokio::test]
async fn platform_admin_principal_is_never_refused_by_the_auth_gate() {
    let TestApp { router, pool } = spin_up().await;
    let user_id = platform_admin_user_id(&pool).await;

    let mut failures = Vec::new();
    for (method, pattern, policy) in POLICY_TABLE {
        // Fresh session per request — see the identical comment in
        // `zero_permission_principal_is_denied_every_gated_route_and_let_past_auth_only_routes`.
        let cookie = session_cookie_for_user(&pool, user_id).await;
        let path = concretize(pattern);
        let resp = request_with_cookie(&router, method, &path, &cookie).await;
        let status = resp.status();
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            failures.push(format!(
                "{method} {pattern} ({policy:?}): a Platform Admin (*:*) must never be \
                 refused by the auth gate, got {status}"
            ));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

/// ADM-13 D4: every `Policy::RequiresAnyPermission` row allows a principal
/// holding ANY ONE of the listed permissions alone (and neither 401 nor 403),
/// and refuses a principal holding only an unrelated permission with 403.
#[tokio::test]
async fn requires_any_permission_rows_accept_each_permission_alone_and_refuse_unrelated() {
    let TestApp { router, pool } = spin_up().await;

    // A principal with only an unrelated permission: "settings:write" is
    // unrelated to assistant (*:use/ask) and alerts (*:read/write).
    let unrelated_user = create_principal_with_permissions(&pool, "settings:write").await;

    let mut failures = Vec::new();
    for (method, pattern, policy) in POLICY_TABLE {
        let Policy::RequiresAnyPermission(perms) = policy else {
            continue;
        };

        let path = concretize(pattern);

        // 1. Unrelated permission -> 403
        let unrelated_cookie = session_cookie_for_user(&pool, unrelated_user).await;
        let resp = request_with_cookie(&router, method, &path, &unrelated_cookie).await;
        if resp.status() != StatusCode::FORBIDDEN {
            failures.push(format!(
                "{method} {pattern}: principal with unrelated permission must get 403, got {}",
                resp.status()
            ));
        }

        // 2. Each listed permission alone -> not 401/403
        for perm in *perms {
            let user = create_principal_with_permissions(&pool, perm).await;
            let cookie = session_cookie_for_user(&pool, user).await;
            let resp = request_with_cookie(&router, method, &path, &cookie).await;
            let status = resp.status();
            if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                failures.push(format!(
                    "{method} {pattern}: principal with {perm} alone must pass auth gate, got {status}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

/// The two authz loops above iterate `POLICY_TABLE` directly, so their
/// coverage IS the table's coverage by construction — there is no
/// separate list to keep in sync, and no route can be added to
/// `routes::router` with a matching table entry without automatically
/// gaining both a 403-when-underpermissioned and a
/// not-401/403-when-correctly-permissioned assertion the next time this
/// file runs. This test only pins that the table is non-trivially sized
/// (catches, e.g., an accidental `POLICY_TABLE = &[]`), not an exact
/// count, which would just be a second copy of the number to keep updated
/// by hand for no safety benefit over the loops themselves.
#[test]
fn policy_table_is_non_trivial_and_every_entry_is_walked_by_construction() {
    let public = POLICY_TABLE
        .iter()
        .filter(|(_, _, p)| *p == Policy::Public)
        .count();
    let auth_only = POLICY_TABLE
        .iter()
        .filter(|(_, _, p)| *p == Policy::RequiresAuth)
        .count();
    let permissioned = POLICY_TABLE
        .iter()
        .filter(|(_, _, p)| matches!(p, Policy::RequiresPermission(_)))
        .count();
    let any_permissioned = POLICY_TABLE
        .iter()
        .filter(|(_, _, p)| matches!(p, Policy::RequiresAnyPermission(_)))
        .count();
    assert_eq!(
        public + auth_only + permissioned + any_permissioned,
        POLICY_TABLE.len()
    );
    assert!(
        POLICY_TABLE.len() > 50,
        "POLICY_TABLE looks suspiciously small ({}) for a ~30-route-module service",
        POLICY_TABLE.len()
    );
}

/// SEC-9: the natural-language box in Query Studio has no endpoint of its
/// own. The old `/api/agent*` ask and text-to-SQL routes ran model-written SQL
/// straight against the engine; #78 removed them, and the assistant now runs
/// SQL only through the tool gate (`/api/ai/chat`, `/api/ai/tool`). A route
/// of that shape coming back would be a path around the gate, so it fails
/// here by name.
#[test]
fn no_route_runs_model_written_sql_outside_the_assistant_tool_gate() {
    for (method, path, _) in POLICY_TABLE {
        let lower = path.to_ascii_lowercase();
        assert!(
            lower != "/api/agent" && !lower.starts_with("/api/agent/"),
            "{method} {path}: a standalone agent endpoint (SEC-9)"
        );
        assert!(
            !lower.contains("text-to-sql")
                && !lower.contains("text_to_sql")
                && !lower.contains("nl2sql"),
            "{method} {path}: a text-to-SQL endpoint (SEC-9)"
        );
        assert!(
            !(lower.starts_with("/api/ai/") && lower.contains("sql")),
            "{method} {path}: an AI route that names SQL outside the tool gate (SEC-9)"
        );
    }
}

/// QA `LH-BI-13-02`, `LH-BLD-2-03`, `LH-DATA-14-04`, `LH-RPT-1-11`;
/// `SEC-72` decision `DEC-19`: a signed-in caller gets the same 405 and 404
/// answers an anonymous one does. Both used to be 500 — the gate answered
/// `route_policy_unclassified` for a method no route had, and the router
/// answered "No matched path found" for an address no route matched — so
/// neither status depended on who was asking. A fresh session per request,
/// because one of the paths is a logout in other tests' sweeps.
#[tokio::test]
async fn a_signed_in_person_gets_405_for_a_method_no_route_has_and_404_for_an_unknown_address() {
    let TestApp { router, pool } = spin_up().await;
    let admin = platform_admin_user_id(&pool).await;

    let method_not_allowed =
        serde_json::json!({ "error": "This method is not allowed on this address." });
    for (method, path) in [
        ("DELETE", "/health"),
        ("POST", "/api/dashboard"),
        ("GET", "/api/pipelines/x/target-lag"),
        ("DELETE", "/api/pipelines/x/target-lag"),
        ("POST", "/api/governance/quality/incidents"),
        ("PATCH", "/api/reports/subscriptions/x"),
    ] {
        let cookie = session_cookie_for_user(&pool, admin).await;
        let resp = request_with_cookie(&router, method, path, &cookie).await;
        assert_eq!(
            resp.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "{method} {path} has no handler"
        );
        let bytes = to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("read body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("parse json");
        assert_eq!(body, method_not_allowed, "{method} {path}");
    }

    let no_such_address = serde_json::json!({ "error": "No such address." });
    for (method, path) in [
        ("GET", "/api/never-existed"),
        ("PATCH", "/api/governance/quality/incidents/x"),
        ("PUT", "/api/governance/quality/incidents/x"),
    ] {
        let cookie = session_cookie_for_user(&pool, admin).await;
        let resp = request_with_cookie(&router, method, path, &cookie).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{method} {path}");
        let bytes = to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("read body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("parse json");
        assert_eq!(body, no_such_address, "{method} {path}");
    }
}
