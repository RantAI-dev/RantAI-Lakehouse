//! HTTP-level authorization tests, driven entirely by
//! `lakehouse_api::policy::POLICY_TABLE` — Phase 3a.
//!
//! # Why driven from the table, not hand-written per route
//!
//! `lakehouse_api::routes::route_policy_tests` (in-crate, `src/routes/mod.rs`)
//! already proves, against the real router, that every table entry is
//! mounted and that presenting NO credentials at all yields exactly the
//! policy-appropriate refusal (`Policy::Public` never 401/403,
//! `Policy::RequiresAuth`/`Policy::RequiresPermission` always 401). What is
//! missing — and what this file adds — is the other two-thirds of the
//! authz contract the task brief calls out as "the most valuable set":
//! a real, authenticated-but-under-permissioned principal must be refused
//! (403) on every `Policy::RequiresPermission` route, and a real,
//! correctly-permissioned principal must never be refused (401/403) on
//! ANY route.
//!
//! Looping `POLICY_TABLE` itself (rather than writing ~120 individual test
//! functions) is deliberate: a route added to `routes::router` with a
//! matching `POLICY_TABLE` entry is automatically covered by both loops
//! below the moment it exists — nothing here needs updating. A route added
//! WITHOUT a table entry is caught by the deny-by-default regression in
//! `src/routes/mod.rs` instead (a 500, not a 401/403, so it would not
//! silently blend into either loop's counts here).
//!
//! # What "not 401/403" does and doesn't prove
//!
//! For a correctly-permissioned request, this file only ever asserts the
//! response is NOT 401/403 — never a specific 2xx body. Almost every
//! handler beyond the auth gate itself calls `ClickHouse`, `Dagster`, or
//! the LLM, which `tests/common::spin_up` deliberately points at
//! `127.0.0.1:1` (an instantly-refused connection, never a real or even a
//! reachable host — see that module's doc comment). Such a handler
//! legitimately answers 500/502/503, and that is fine: what this file
//! exists to catch is authorization being wrong, not an unrelated
//! downstream outage. `tests/parity.rs` (out of scope for this phase) is
//! what proves response bodies against real backends.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use lakehouse_api::policy::{POLICY_TABLE, Policy};
use tower::ServiceExt;

use common::{
    TestApp, create_principal_with_permissions, create_zero_permission_principal,
    session_cookie_for_seeded_user, session_cookie_for_user, spin_up, spin_up_with_env,
};
use sqlx::PgPool;
use uuid::Uuid;

/// Look up the seeded `fajar@meridian.example` (Platform Admin) user id
/// once, so each loop iteration below can mint a FRESH session for it.
async fn platform_admin_user_id(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT id FROM app_user WHERE email = 'fajar@meridian.example'")
        .fetch_one(pool)
        .await
        .expect("seeded fajar@meridian.example (0002_seed_identity.sql)")
}

/// `{id}`/`{token}`/`{kind}`/`{runId}` — any `{...}` capture segment —
/// substituted with a fixed placeholder so the concrete request resolves
/// to the exact route pattern the table names. Mirrors
/// `routes::route_policy_tests::concretize` exactly (kept as a separate
/// copy: that one is `crate`-private to the binary's own test module and
/// cannot be reused from here).
fn concretize(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut in_capture = false;
    for ch in pattern.chars() {
        match ch {
            '{' => in_capture = true,
            '}' => {
                in_capture = false;
                out.push('x');
            }
            _ if in_capture => {}
            _ => out.push(ch),
        }
    }
    out
}

async fn request_with_cookie(
    app: &axum::Router,
    method: &str,
    path: &str,
    cookie: &str,
) -> axum::http::Response<Body> {
    app.clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("cookie", cookie)
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright")
}

/// [`request_with_cookie`] with a JSON body, for routes whose handler needs
/// one to get past the auth gate. The auth gate runs first, so the body is
/// only ever read by a handler that has already been let in.
async fn request_with_cookie_and_body(
    app: &axum::Router,
    method: &str,
    path: &str,
    cookie: &str,
    body: Vec<u8>,
) -> axum::http::Response<Body> {
    app.clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("cookie", cookie)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright")
}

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

/// A seeded Analyst (`sari@meridian.example` — `query:read, catalog:read,
/// lineage:read`, no other grants) is a second, independently-seeded
/// "real, under-permissioned" principal, spot-checked against one route
/// from each of the privilege-escalation-hardened permission families the
/// module doc comment on `policy.rs` calls out by name (`identity:write`,
/// `storage:restore`): every one of them must refuse an
/// Analyst exactly the same way the zero-permission principal is refused
/// above, proving the 403 is about the SPECIFIC permission, not merely
/// "this principal happens to hold nothing". WEB-4 retired the two
/// `agent:manage`-gated examples this test used (employee creation and
/// suspension), so that family has no policy-level route left to name;
/// the permission itself is still checked by the headless-run handler.
#[tokio::test]
async fn a_seeded_analyst_is_denied_the_hardened_permission_families() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;

    for (method, path) in [
        ("POST", "/api/identity/roles"),
        ("POST", "/api/storage/restore"),
    ] {
        let resp = request_with_cookie(&router, method, path, &cookie).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "{method} {path}: a seeded Analyst must be denied"
        );
    }
}

/// `GOV-7` D7: a role's table access is read with `identity:read` and changed
/// with `identity:write` — both directions, with real principals. A holder of
/// the read alone may look, never change; a holder of the write alone may
/// change, never look; a seeded Analyst (neither) is refused both.
#[tokio::test]
async fn the_role_table_access_routes_split_read_from_write() {
    let TestApp { router, pool } = spin_up().await;
    let role = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO role (id, name, permissions) VALUES ($1, 'Gov7 Route Role', 'query:read')",
    )
    .bind(role)
    .execute(&pool)
    .await
    .expect("insert the role the route addresses");
    let path = format!("/api/identity/roles/{role}/table-access");

    let reader = create_principal_with_permissions(&pool, "identity:read").await;
    let writer = create_principal_with_permissions(&pool, "identity:write").await;
    let reader_cookie = session_cookie_for_user(&pool, reader).await;
    let writer_cookie = session_cookie_for_user(&pool, writer).await;
    let analyst = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;

    for (method, cookie, expect_forbidden) in [
        ("GET", &reader_cookie, false),
        ("PUT", &reader_cookie, true),
        ("PUT", &writer_cookie, false),
        ("GET", &writer_cookie, true),
        ("GET", &analyst, true),
        ("PUT", &analyst, true),
    ] {
        let resp = request_with_cookie(&router, method, &path, cookie).await;
        let status = resp.status();
        if expect_forbidden {
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{method} {path}: this principal must be denied"
            );
        } else {
            assert!(
                !matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
                "{method} {path}: this principal must pass the auth gate, got {status}"
            );
        }
    }
}

/// `BI-19` part C (C3): `/api/alerts` is "signed in" at the router, because a
/// person who can view a chart may alert on it for themselves; the handler asks
/// for `alert:write` for everything else. Both directions, with real principals:
/// the seeded Analyst (no `alert:write`) is refused a plain threshold rule and a
/// chart alert to somebody else's address; the Data Engineer (has it) is not
/// refused by the auth gate; with no session the router answers 401.
#[tokio::test]
async fn the_alert_routes_are_signed_in_at_the_router_and_the_handler_asks_for_the_right() {
    // `SEC-50` slice 2 review round 2 BLOCKER 1, the same fixture rule as
    // `tests/dashboard_export.rs`: the mart rule below reads the shared
    // catalog, and the tenant gate runs before the `alert:write` check this
    // test is about. Without a catalog tenant the gate answers `SEC-20`'s
    // 404 for `serving.m` and the Analyst never reaches the 403. The
    // deployment names the catalog's tenant and both seeded readers are in
    // it, so the only refusal left is the permission.
    let mut overrides = std::collections::HashMap::new();
    overrides.insert(
        "CATALOG_TENANT_ID".to_owned(),
        common::CATALOG_TENANT.to_owned(),
    );
    let TestApp { router, pool } = spin_up_with_env(&overrides).await;
    for method in ["POST", "PUT", "DELETE"] {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == "/api/alerts")
                .map(|(_, _, policy)| *policy),
            Some(Policy::RequiresAuth)
        );
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri("/api/alerts")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{method} with no session"
        );
    }
    for email in ["sari@meridian.example", "bayu@meridian.example"] {
        let (id,): (Uuid,) = sqlx::query_as("SELECT id FROM app_user WHERE email = $1")
            .bind(email)
            .fetch_one(&pool)
            .await
            .expect("a seeded reader (0002_seed_identity.sql)");
        common::in_the_catalog_tenant(&pool, id).await;
    }
    let analyst = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;
    let engineer = session_cookie_for_seeded_user(&pool, "bayu@meridian.example").await;
    let plain = br#"{"name":"n","type":"alert","mart":"m","measure":"x","target":"https://hooks.example.com/x"}"#.to_vec();
    let to_someone_else = br#"{"name":"n","type":"alert","chart":"c1","condition":"any_rows","channel":"email","target":"other@example.com"}"#.to_vec();
    for body in [plain.clone(), to_someone_else] {
        let resp =
            request_with_cookie_and_body(&router, "POST", "/api/alerts", &analyst, body).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "an Analyst without alert:write"
        );
    }
    let resp = request_with_cookie_and_body(&router, "POST", "/api/alerts", &engineer, plain).await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "a holder of alert:write got {}",
        resp.status()
    );
}

/// A seeded Analyst (no `identity:write`) is denied
/// `PUT /api/identity/users/{id}/tenants/{tenant_id}`, the route that gives
/// an existing user a tenant. The two loops above walk this entry through
/// `POLICY_TABLE`; this one names it, with a real principal.
#[tokio::test]
async fn a_seeded_analyst_is_denied_adding_a_user_to_a_tenant() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;

    let resp =
        request_with_cookie(&router, "PUT", "/api/identity/users/x/tenants/x", &cookie).await;
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "a seeded Analyst must be denied identity:write"
    );
}

/// ADM-3 D2: `POST /api/identity/users/{id}/reset-password` hands out a
/// new credential, so it is `identity:write` — the same permission every
/// other write-side identity route uses, and no new token minted for it.
///
/// Both directions are named here with a real principal: a seeded Analyst
/// (no `identity:write`) is refused with 403, a Platform Admin is not
/// refused by the auth gate at all (the handler then answers 404 for the
/// unknown id the request names, which is the handler's business, not the
/// gate's). The two loops over [`POLICY_TABLE`] above walk this entry
/// too; this one names it.
#[tokio::test]
async fn a_seeded_analyst_is_denied_resetting_a_password_and_a_platform_admin_is_not() {
    let TestApp { router, pool } = spin_up().await;
    let analyst = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;
    let admin = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let path = format!(
        "/api/identity/users/{}/reset-password",
        Uuid::new_v4().simple()
    );

    let denied = request_with_cookie(&router, "POST", &path, &analyst).await;
    assert_eq!(
        denied.status(),
        StatusCode::FORBIDDEN,
        "a seeded Analyst must be denied identity:write"
    );

    let allowed = request_with_cookie(&router, "POST", &path, &admin).await;
    assert!(
        !matches!(
            allowed.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ),
        "a Platform Admin must never be refused by the auth gate, got {}",
        allowed.status()
    );
}

/// BLD-1 / D2: `PUT /api/pipelines/{id}/run-as` decides whose permissions
/// every future run of that pipeline is governed by, so it is
/// `identity:write` — a governance decision, exactly like
/// `PUT /api/pipelines/{id}/tenant` above it in [`POLICY_TABLE`].
///
/// Both directions are named here with a real principal: a seeded Data
/// Engineer, who holds `pipeline:*` (so they can edit and run the
/// pipeline) but not `identity:write`, is refused; a Platform Admin is
/// not. Naming the Data Engineer rather than the Analyst is the stronger
/// half — `pipeline:write` alone must never be enough to reassign who a
/// pipeline reads as.
#[tokio::test]
async fn assigning_a_pipelines_author_is_denied_without_identity_write() {
    let TestApp { router, pool } = spin_up().await;
    let data_engineer = session_cookie_for_seeded_user(&pool, "bayu@meridian.example").await;
    let admin = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let body = br#"{"userId":"00000000-0000-0000-0000-000000000001"}"#.to_vec();

    let denied = request_with_cookie_and_body(
        &router,
        "PUT",
        "/api/pipelines/pl-x/run-as",
        &data_engineer,
        body.clone(),
    )
    .await;
    assert_eq!(
        denied.status(),
        StatusCode::FORBIDDEN,
        "a seeded Data Engineer's pipeline:write must not be enough to \
         reassign who the pipeline reads as"
    );

    // The other half: the correctly-permissioned caller must never be
    // refused by the auth gate. This asserts only "not 401/403" — the id
    // does not exist, so a 404 from the handler is the right answer and
    // the body is deliberately not checked here (see this file's header).
    let allowed =
        request_with_cookie_and_body(&router, "PUT", "/api/pipelines/pl-x/run-as", &admin, body)
            .await;
    assert!(
        !matches!(
            allowed.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ),
        "a Platform Admin must pass the auth gate on this route, got {}",
        allowed.status()
    );
}

/// A seeded Analyst (no `governance:write`) is denied
/// `POST /api/lakehouse/tables/{ns}/{table}/maintenance` (WS2 §4),
/// a fifth `Policy::RequiresPermission` route added after the four-family
/// spot-check above — kept as its own test rather than folded into that
/// one so its doc comment's "four" stays accurate.
#[tokio::test]
async fn a_seeded_analyst_is_denied_the_maintenance_policy_write() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;

    let resp = request_with_cookie(
        &router,
        "POST",
        "/api/lakehouse/tables/x/x/maintenance",
        &cookie,
    )
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "a seeded Analyst must be denied governance:write"
    );
}

/// A seeded Analyst (`sari@meridian.example` — `query:read, catalog:read,
/// lineage:read`, no `identity:write`) is denied
/// `POST /api/identity/service-identities/{id}/rotate` —
/// the service-identity rotation endpoint, gated by
/// `Policy::RequiresPermission("identity:write")`. The two table-driven
/// loops above cover the zero-permission and Platform-Admin directions
/// for this route by construction; this test pins the under-permissioned
/// direction against a real, independently-seeded role (a regression
/// that widened the gate to `Policy::RequiresAuth` would flip this 403 to
/// a non-403, and the message names the missing permission so that
/// failure cannot pass silently).
#[tokio::test]
async fn a_seeded_analyst_is_denied_service_identity_rotate() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;

    let resp = request_with_cookie(
        &router,
        "POST",
        "/api/identity/service-identities/00000000-0000-0000-0000-000000000000/rotate",
        &cookie,
    )
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "POST /api/identity/service-identities/{{id}}/rotate must refuse an Analyst \
         (missing identity:write) with 403"
    );
}

/// A seeded Analyst (`catalog:read`) is not denied
/// `GET /api/lakehouse/capacity` (WS2 §4). This route is
/// `Policy::RequiresPermission("catalog:read")`, the same seeded permission
/// as the rest of `/api/lakehouse/*` — not `RequiresAuth`, which an earlier
/// plan draft assumed by analogy to the now-cut `/api/storage*` routes.
/// The zero-permission-principal loop above already proves the OTHER
/// direction generically (any `RequiresPermission` entry, including this
/// one, gets 403 with no permissions at all); this is the matching
/// allowed-with-the-permission half.
#[tokio::test]
async fn a_seeded_analyst_is_not_denied_lakehouse_capacity() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;

    let resp = request_with_cookie(&router, "GET", "/api/lakehouse/capacity", &cookie).await;
    assert_ne!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "a seeded Analyst holding catalog:read must not be denied"
    );
    assert_ne!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "a valid session must never be treated as unauthenticated"
    );
}

/// A seeded Analyst (`catalog:read`, no `catalog:write`) is not denied
/// `GET /api/catalog/{id}/annotation` (WS2 §13) — that route is gated by
/// the same seeded `catalog:read` permission as the rest of the catalog
/// surface.
#[tokio::test]
async fn a_seeded_analyst_is_not_denied_catalog_annotation_read() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;

    let resp = request_with_cookie(
        &router,
        "GET",
        "/api/catalog/commerce_orders/annotation",
        &cookie,
    )
    .await;
    assert_ne!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "a valid session must never be treated as unauthenticated"
    );
    // SEC-16: the read now runs the catalog tenant gate too, and the seeded
    // app has several tenants and no `CATALOG_TENANT_ID`, so it answers 403
    // with the gate's fixed reason. Only that 403 is allowed here: the
    // permission middleware's body names the missing permission instead, so
    // the assertion still fails if the middleware denies the Analyst.
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    if status == StatusCode::FORBIDDEN {
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        let error = body
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        assert!(
            error.starts_with("permission_denied: per-dataset tenant ownership is not tracked"),
            "a seeded Analyst holding catalog:read must not be denied by the permission \
             middleware; the only 403 allowed here is the tenant gate's, got {error:?}"
        );
    }
}

/// A seeded Analyst (`catalog:read`, no `catalog:write`) IS denied
/// `PUT /api/catalog/{id}/annotation` (WS2 §13, WS2 plan review W8):
/// annotation writes reuse the already-seeded `catalog:write` permission,
/// which the seeded Analyst role does not hold.
#[tokio::test]
async fn a_seeded_analyst_is_denied_catalog_annotation_write() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;

    let resp = request_with_cookie(
        &router,
        "PUT",
        "/api/catalog/commerce_orders/annotation",
        &cookie,
    )
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "a seeded Analyst must be denied catalog:write"
    );
}

/// A seeded Data Engineer (`catalog:write`, among others) is not denied
/// `PUT /api/catalog/{id}/annotation` by the permission middleware (WS2 §13,
/// WS2 plan review W8) — the matching allowed-with-the-permission half of
/// the test above.
///
/// PR #79 review, SEC-16: the handler now also runs the catalog tenant gate,
/// and the seeded app has several tenants and no `CATALOG_TENANT_ID`, so the
/// write still answers 403. That is a different 403 from the middleware's:
/// the middleware's body names the missing permission
/// (`permission_denied: catalog:write`), the tenant gate's body carries its
/// fixed `CATALOG_TENANT_REFUSAL_UNCONFIGURED` reason. The assertion
/// therefore accepts a 403 only with that reason, so it still fails if the
/// middleware denies the Data Engineer.
#[tokio::test]
async fn a_seeded_data_engineer_is_not_denied_catalog_annotation_write() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "bayu@meridian.example").await;

    let resp = request_with_cookie(
        &router,
        "PUT",
        "/api/catalog/commerce_orders/annotation",
        &cookie,
    )
    .await;
    assert_ne!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "a valid session must never be treated as unauthenticated"
    );
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    if status == StatusCode::FORBIDDEN {
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        let error = body
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        assert!(
            error.starts_with("permission_denied: per-dataset tenant ownership is not tracked"),
            "a seeded Data Engineer holding catalog:write must not be denied by the permission \
             middleware; the only 403 allowed here is the tenant gate's, got {error:?}"
        );
    }
}

/// `ADM-7` plan D4: all three email-settings routes need `settings:write`,
/// the `GET` included — a mail server's name and the account's user name
/// are the deployment's own, not every signed-in person's. The table-driven
/// loops above walk the new `POLICY_TABLE` rows both ways; this names the
/// case the decision exists for.
#[tokio::test]
async fn the_email_settings_routes_are_refused_without_settings_write() {
    let TestApp { router, pool } = spin_up().await;
    // A seeded Analyst holds no `settings:write`.
    let analyst = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;
    for (method, path) in [
        ("GET", "/api/settings/email"),
        ("PUT", "/api/settings/email"),
        ("POST", "/api/settings/email/test"),
    ] {
        let resp = request_with_cookie(&router, method, path, &analyst).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "{method} {path} must need settings:write, reading included"
        );
    }
}

/// The other half of the same decision: a holder of `settings:write` is
/// never refused by the gate.
#[tokio::test]
async fn a_platform_admin_is_not_refused_the_email_settings_routes() {
    let TestApp { router, pool } = spin_up().await;
    let admin = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    for (method, path) in [
        ("GET", "/api/settings/email"),
        ("PUT", "/api/settings/email"),
        ("POST", "/api/settings/email/test"),
    ] {
        let resp = request_with_cookie(&router, method, path, &admin).await;
        assert_ne!(resp.status(), StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_ne!(resp.status(), StatusCode::FORBIDDEN, "{method} {path}");
    }
}

/// `ADM-8`/`ADM-9` plan D4: the sign-in limits and the assistant's provider
/// need `settings:write`, the `GET`s included — they are the deployment's
/// own settings, not every signed-in person's.
#[tokio::test]
async fn the_sign_in_and_assistant_settings_routes_are_refused_without_settings_write() {
    let TestApp { router, pool } = spin_up().await;
    // A seeded Analyst holds no `settings:write`.
    let analyst = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;
    for (method, path) in [
        ("GET", "/api/settings/sign-in"),
        ("PUT", "/api/settings/sign-in"),
        ("GET", "/api/settings/assistant"),
        ("PUT", "/api/settings/assistant"),
        ("POST", "/api/settings/assistant/test"),
        ("GET", "/api/settings/sso"),
        ("PUT", "/api/settings/sso"),
        ("POST", "/api/settings/sso/test"),
        (
            "GET",
            "/api/settings/sso/test/00000000-0000-0000-0000-000000000001",
        ),
        // `ADM-2`: the workspace's name and pictures, reading included.
        ("GET", "/api/settings/general"),
        ("PUT", "/api/settings/general"),
        ("DELETE", "/api/settings/general"),
        ("PUT", "/api/settings/general/images/logo"),
        ("DELETE", "/api/settings/general/images/logo"),
    ] {
        let resp = request_with_cookie(&router, method, path, &analyst).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "{method} {path} must need settings:write, reading included"
        );
    }
}

/// The other half of the same decision: a holder of `settings:write` is
/// never refused by the gate.
#[tokio::test]
async fn a_platform_admin_is_not_refused_the_sign_in_and_assistant_settings_routes() {
    let TestApp { router, pool } = spin_up().await;
    let admin = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    for (method, path) in [
        ("GET", "/api/settings/sign-in"),
        ("PUT", "/api/settings/sign-in"),
        ("GET", "/api/settings/assistant"),
        ("PUT", "/api/settings/assistant"),
        ("POST", "/api/settings/assistant/test"),
        ("GET", "/api/settings/sso"),
        ("PUT", "/api/settings/sso"),
        ("POST", "/api/settings/sso/test"),
        (
            "GET",
            "/api/settings/sso/test/00000000-0000-0000-0000-000000000001",
        ),
        // `ADM-2`: the workspace's name and pictures, reading included.
        ("GET", "/api/settings/general"),
        ("PUT", "/api/settings/general"),
        ("DELETE", "/api/settings/general"),
        ("PUT", "/api/settings/general/images/logo"),
        ("DELETE", "/api/settings/general/images/logo"),
    ] {
        let resp = request_with_cookie(&router, method, path, &admin).await;
        assert_ne!(resp.status(), StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_ne!(resp.status(), StatusCode::FORBIDDEN, "{method} {path}");
    }
}

/// `ADM-12` plan D5: a caller with `settings:write` alone (not `*:*`) may
/// read `GET /api/settings/sso` (which reports `canEdit = false`), but is
/// refused with 403 on `PUT /api/settings/sso`, `POST /api/settings/sso/test`,
/// and `GET /api/settings/sso/test/{id}` — role mapping can grant Platform Admin.
#[tokio::test]
async fn sso_settings_write_alone_is_denied_put_and_test() {
    let TestApp { router, pool } = spin_up().await;
    let user_id = create_principal_with_permissions(&pool, "settings:write").await;
    let cookie = session_cookie_for_user(&pool, user_id).await;

    // GET /api/settings/sso succeeds and reports canEdit: false.
    let get_resp = request_with_cookie(&router, "GET", "/api/settings/sso", &cookie).await;
    assert_eq!(get_resp.status(), StatusCode::OK);
    let bytes = to_bytes(get_resp.into_body(), 64 * 1024).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["canEdit"], false);

    // PUT /api/settings/sso is forbidden (403).
    let put_resp = request_with_cookie(&router, "PUT", "/api/settings/sso", &cookie).await;
    assert_eq!(put_resp.status(), StatusCode::FORBIDDEN);

    // POST /api/settings/sso/test is forbidden (403).
    let test_resp = request_with_cookie(&router, "POST", "/api/settings/sso/test", &cookie).await;
    assert_eq!(test_resp.status(), StatusCode::FORBIDDEN);

    // GET /api/settings/sso/test/{id} is forbidden (403).
    let test_get_resp = request_with_cookie(
        &router,
        "GET",
        "/api/settings/sso/test/00000000-0000-0000-0000-000000000001",
        &cookie,
    )
    .await;
    assert_eq!(test_get_resp.status(), StatusCode::FORBIDDEN);
}

/// `DATA-12` D1: `PUT /api/catalog/{id}/certification` needs
/// `governance:write`. A seeded Data Engineer holds `catalog:write` (which
/// edits the details) but not `governance:write`, so the permission
/// middleware refuses it with a 403 naming `governance:write`, and nothing
/// is stored. The table-driven loops above cover the new `POLICY_TABLE` row
/// both ways; this names the case the decision exists for.
#[tokio::test]
async fn a_seeded_data_engineer_is_denied_catalog_certification_write() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "bayu@meridian.example").await;

    let resp = request_with_cookie(
        &router,
        "PUT",
        "/api/catalog/commerce_orders/certification",
        &cookie,
    )
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "catalog:write alone must not set a certification mark"
    );
    let bytes = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
    assert_eq!(
        body.get("error").and_then(serde_json::Value::as_str),
        Some("permission_denied: governance:write"),
        "the 403 must come from the permission middleware, not the tenant gate"
    );
    let stored: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM asset_annotation WHERE asset_id = 'commerce_orders'",
    )
    .fetch_one(&pool)
    .await
    .expect("count rows");
    assert_eq!(stored, 0, "a refused write must store nothing");
}

/// `DATA-13`: `GET /api/governance/lineage/columns` needs `lineage:read`.
/// A seeded Data Engineer holds `pipeline:*`, `catalog:write` and
/// `connector:manage` but not `lineage:read`, so the permission middleware
/// refuses it with a 403 naming the permission. The table-driven loops above
/// walk the new `POLICY_TABLE` row both ways; this names the case.
#[tokio::test]
async fn a_seeded_data_engineer_is_denied_column_lineage() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "bayu@meridian.example").await;

    let resp = request_with_cookie(
        &router,
        "GET",
        "/api/governance/lineage/columns?table=serving.x&column=y",
        &cookie,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
    assert_eq!(
        body.get("error").and_then(serde_json::Value::as_str),
        Some("permission_denied: lineage:read")
    );
}

/// `DATA-13`: the other half. A seeded Analyst holds `lineage:read`, so the
/// permission middleware lets it through to the handler (whatever the
/// handler then answers for an unreachable `ClickHouse` is not an auth
/// failure).
#[tokio::test]
async fn a_seeded_analyst_is_not_denied_column_lineage() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;

    let resp = request_with_cookie(
        &router,
        "GET",
        "/api/governance/lineage/columns?table=serving.x&column=y",
        &cookie,
    )
    .await;
    assert!(
        !matches!(
            resp.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ),
        "lineage:read must reach the handler, got {}",
        resp.status()
    );
}

/// `DATA-15` F3: listing, making and ending a grant from an asset's page
/// need `access:approve`, which only Governance Admin holds. A seeded Data
/// Engineer is refused by the permission middleware on all three, with the
/// permission named, and nothing is stored. The table-driven loops cover the
/// new `POLICY_TABLE` rows both ways; this names the case the rows exist for.
#[tokio::test]
async fn a_seeded_data_engineer_is_denied_all_three_catalog_grant_routes() {
    let TestApp { router, pool } = spin_up().await;
    for (method, path) in [
        ("GET", "/api/catalog/commerce_orders/grants"),
        ("POST", "/api/catalog/commerce_orders/grants"),
        ("DELETE", "/api/catalog/commerce_orders/grants/grant-x"),
    ] {
        let cookie = session_cookie_for_seeded_user(&pool, "bayu@meridian.example").await;
        let resp = request_with_cookie(&router, method, path, &cookie).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {path}");
        let bytes = to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("read body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        assert_eq!(
            body.get("error").and_then(serde_json::Value::as_str),
            Some("permission_denied: access:approve"),
            "{method} {path}: the 403 must come from the permission middleware"
        );
    }
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM access_grant")
        .fetch_one(&pool)
        .await
        .expect("count rows");
    assert_eq!(stored, 0, "a refused grant must store nothing");
}

/// `DATA-15` F4: undropping a table needs `governance:write`. A seeded Data
/// Engineer holds `catalog:write` but not `governance:write`, so the
/// permission middleware refuses `POST /api/catalog/{id}/restore` with the
/// permission named.
#[tokio::test]
async fn a_seeded_data_engineer_is_denied_the_undrop() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "bayu@meridian.example").await;
    let resp = request_with_cookie(
        &router,
        "POST",
        "/api/catalog/commerce_orders/restore",
        &cookie,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
    assert_eq!(
        body.get("error").and_then(serde_json::Value::as_str),
        Some("permission_denied: governance:write"),
    );
}

/// `DATA-55` (QA `LH-DATA-15-06`, `TC-1731`): dropping a table needs
/// `governance:write`, for the status read and for the drop alike *(proposed,
/// not yet signed, D6)*. A seeded Data Engineer holds `catalog:write` but not
/// `governance:write`, so the permission middleware refuses both with the
/// permission named.
#[tokio::test]
async fn a_seeded_data_engineer_is_denied_the_drop_and_its_status() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "bayu@meridian.example").await;
    for method in ["GET", "POST"] {
        let resp = request_with_cookie(
            &router,
            method,
            "/api/catalog/commerce_orders/drop",
            &cookie,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method}");
        let bytes = to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("read body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        assert_eq!(
            body.get("error").and_then(serde_json::Value::as_str),
            Some("permission_denied: governance:write"),
            "{method}: the 403 must come from the permission middleware"
        );
    }
}

/// `DATA-15` F4: the restore status read is `catalog:read`, which a seeded
/// Analyst holds (and `governance:write` it does not), so the permission
/// middleware must not refuse it. The first version of this check used the
/// Data Engineer, who holds `catalog:write` only; CI failed with
/// `permission_denied: catalog:read` (`DATA-15` CI run).
#[tokio::test]
async fn a_seeded_analyst_is_not_denied_the_restore_status_read() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;
    let resp = request_with_cookie(
        &router,
        "GET",
        "/api/catalog/commerce_orders/restore",
        &cookie,
    )
    .await;
    assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);
    if resp.status() == StatusCode::FORBIDDEN {
        let bytes = to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("read body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        assert_ne!(
            body.get("error").and_then(serde_json::Value::as_str),
            Some("permission_denied: catalog:read"),
            "catalog:read must pass the permission middleware"
        );
    }
}

/// A seeded Analyst (`catalog:read`) is not denied the two semantic-layer
/// reads (`GET /api/semantic`, `GET /api/semantic/{asset}`, AI-16): they
/// reuse the catalog's read permission.
#[tokio::test]
async fn a_seeded_analyst_is_not_denied_the_semantic_reads() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;

    for path in ["/api/semantic", "/api/semantic/serving.orders"] {
        let resp = request_with_cookie(&router, "GET", path, &cookie).await;
        assert_ne!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "a seeded Analyst holding catalog:read must not be denied {path}"
        );
        assert_ne!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "a valid session must never be treated as unauthenticated"
        );
    }
}

/// A seeded Analyst (`catalog:read`, no `catalog:write`) IS denied
/// `PUT /api/semantic/{asset}` (AI-16): confirming a description reuses the
/// catalog's write permission, which the Analyst role does not hold.
#[tokio::test]
async fn a_seeded_analyst_is_denied_the_semantic_write() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;

    let resp = request_with_cookie(&router, "PUT", "/api/semantic/serving.orders", &cookie).await;
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "a seeded Analyst must be denied catalog:write"
    );
}

/// A seeded Data Engineer (`catalog:write`) is not denied
/// `PUT /api/semantic/{asset}`: the allowed half of the test above.
#[tokio::test]
async fn a_seeded_data_engineer_is_not_denied_the_semantic_write() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "bayu@meridian.example").await;

    let resp = request_with_cookie(&router, "PUT", "/api/semantic/serving.orders", &cookie).await;
    assert_ne!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "a seeded Data Engineer holding catalog:write must not be denied"
    );
    assert_ne!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "a valid session must never be treated as unauthenticated"
    );
}

/// A principal holding ONLY `ingest:read` (not `connector:manage`) may
/// `GET /api/connectors/ingestible` but is refused the base
/// `GET /api/connectors` — the whole reason `/ingestible` exists as a
/// separate route rather than a query param on the `connector:manage`-gated
/// one: the Dagster ingest service identity (`dagster/dispar_orchestrate/ingest_factory.py`)
/// only ever holds `ingest:read`, never `connector:manage`.
#[tokio::test]
async fn ingest_read_scope_can_call_ingestible_but_not_the_base_connectors_route() {
    let TestApp { router, pool } = spin_up().await;
    let user_id = create_principal_with_permissions(&pool, "ingest:read").await;

    let ingestible_cookie = session_cookie_for_user(&pool, user_id).await;
    let ingestible_resp = request_with_cookie(
        &router,
        "GET",
        "/api/connectors/ingestible",
        &ingestible_cookie,
    )
    .await;
    assert_ne!(
        ingestible_resp.status(),
        StatusCode::FORBIDDEN,
        "ingest:read alone must be enough to GET /api/connectors/ingestible"
    );
    assert_ne!(
        ingestible_resp.status(),
        StatusCode::UNAUTHORIZED,
        "a valid session must never be treated as unauthenticated"
    );

    let base_cookie = session_cookie_for_user(&pool, user_id).await;
    let base_resp = request_with_cookie(&router, "GET", "/api/connectors", &base_cookie).await;
    assert_eq!(
        base_resp.status(),
        StatusCode::FORBIDDEN,
        "ingest:read alone must NOT be enough to GET the base /api/connectors route -- that \
         is a distinct, broader connector:manage-gated route"
    );
}

/// A principal holding ONLY `ingest:read` (not `connector:manage`) may
/// `GET /api/connectors/{id}/ingest-spec` and is refused `PUT` on the same
/// route.
///
/// This, together with the next two tests, replaces a wrong assertion this
/// plan originally specified ("a principal with only `connector:manage`
/// can do both") — `PermissionSet::has`
/// (`lakehouse-auth/src/permissions.rs`) matches resource+action exactly,
/// so `connector:manage` never satisfies `ingest:read`; a Data Engineer
/// can do both only because `0033_connector_ingest_spec.sql` grants it
/// BOTH permissions, not because one implies the other.
#[tokio::test]
async fn ingest_read_only_principal_may_get_but_not_put_ingest_spec() {
    let TestApp { router, pool } = spin_up().await;
    let user_id = create_principal_with_permissions(&pool, "ingest:read").await;

    let get_cookie = session_cookie_for_user(&pool, user_id).await;
    let get_resp = request_with_cookie(
        &router,
        "GET",
        "/api/connectors/conn-pg-lakehouse/ingest-spec",
        &get_cookie,
    )
    .await;
    assert_ne!(
        get_resp.status(),
        StatusCode::FORBIDDEN,
        "ingest:read alone must be enough to GET the ingest-spec"
    );
    assert_ne!(
        get_resp.status(),
        StatusCode::UNAUTHORIZED,
        "a valid session must never be treated as unauthenticated"
    );

    let put_cookie = session_cookie_for_user(&pool, user_id).await;
    let put_resp = request_with_cookie(
        &router,
        "PUT",
        "/api/connectors/conn-pg-lakehouse/ingest-spec",
        &put_cookie,
    )
    .await;
    assert_eq!(
        put_resp.status(),
        StatusCode::FORBIDDEN,
        "ingest:read alone must NOT be enough to PUT the ingest-spec -- that would hand a \
         read-only caller PUT-level authority"
    );
}

/// A principal holding ONLY `connector:manage` (not `ingest:read`) may
/// `PUT /api/connectors/{id}/ingest-spec` and is refused `GET` on the same
/// route -- the mirror image of the test above.
#[tokio::test]
async fn connector_manage_only_principal_may_put_but_not_get_ingest_spec() {
    let TestApp { router, pool } = spin_up().await;
    let user_id = create_principal_with_permissions(&pool, "connector:manage").await;

    let get_cookie = session_cookie_for_user(&pool, user_id).await;
    let get_resp = request_with_cookie(
        &router,
        "GET",
        "/api/connectors/conn-pg-lakehouse/ingest-spec",
        &get_cookie,
    )
    .await;
    assert_eq!(
        get_resp.status(),
        StatusCode::FORBIDDEN,
        "connector:manage alone must NOT be enough to GET the ingest-spec -- ingest:read is a \
         distinct resource:action pair"
    );

    let put_cookie = session_cookie_for_user(&pool, user_id).await;
    let put_resp = request_with_cookie(
        &router,
        "PUT",
        "/api/connectors/conn-pg-lakehouse/ingest-spec",
        &put_cookie,
    )
    .await;
    assert_ne!(
        put_resp.status(),
        StatusCode::FORBIDDEN,
        "connector:manage alone must be enough to PUT the ingest-spec"
    );
    assert_ne!(
        put_resp.status(),
        StatusCode::UNAUTHORIZED,
        "a valid session must never be treated as unauthenticated"
    );
}

/// A seeded Data Engineer holds BOTH `ingest:read` and `connector:manage`
/// (`0033_connector_ingest_spec.sql`'s grant, on top of the seeded
/// `pipeline:*, catalog:write, connector:manage`), so it may do EACH verb
/// on `ingest-spec` -- unlike either single-permission principal above.
#[tokio::test]
async fn seeded_data_engineer_may_get_and_put_ingest_spec() {
    let TestApp { router, pool } = spin_up().await;

    let get_cookie = session_cookie_for_seeded_user(&pool, "bayu@meridian.example").await;
    let get_resp = request_with_cookie(
        &router,
        "GET",
        "/api/connectors/conn-pg-lakehouse/ingest-spec",
        &get_cookie,
    )
    .await;
    assert_ne!(
        get_resp.status(),
        StatusCode::FORBIDDEN,
        "a seeded Data Engineer holding ingest:read must not be denied GET"
    );
    assert_ne!(get_resp.status(), StatusCode::UNAUTHORIZED);

    let put_cookie = session_cookie_for_seeded_user(&pool, "bayu@meridian.example").await;
    let put_resp = request_with_cookie(
        &router,
        "PUT",
        "/api/connectors/conn-pg-lakehouse/ingest-spec",
        &put_cookie,
    )
    .await;
    assert_ne!(
        put_resp.status(),
        StatusCode::FORBIDDEN,
        "a seeded Data Engineer holding connector:manage must not be denied PUT"
    );
    assert_ne!(put_resp.status(), StatusCode::UNAUTHORIZED);
}

/// `SRC-11` decisions D9 and D11 at the route: leaving columns out is refused
/// with a 422 for the key column of a deduplicating table (on `PostgreSQL`, and
/// on Oracle since `SRC-4` T1.2 made column choice available for it; the
/// refusal for a source that cannot list its columns is the unit test
/// `excluded_columns_are_accepted_only_for_sources_that_list_their_columns`),
/// and a malformed list is a 400. All three are refused before the address check or any write, so no connection
/// is made and nothing is stored.
#[tokio::test]
async fn ingest_spec_put_refuses_excluded_columns_the_source_cannot_honour() {
    let TestApp { router, pool } = spin_up().await;
    let user_id = create_principal_with_permissions(&pool, "connector:manage").await;
    sqlx::query(
        "INSERT INTO app_user_tenant (user_id, tenant_id) \
         VALUES ($1, '11111111-1111-4111-8111-000000000001')",
    )
    .bind(user_id)
    .execute(&pool)
    .await
    .expect("join the connector's tenant");

    let body = |driver: &str, objects: serde_json::Value| {
        serde_json::json!({
            "adapter": "sql",
            "ingestMode": "batch",
            "dial": {
                "driver": driver, "host": "db.example", "port": 5432,
                "database": "orders", "user": "app_reader"
            },
            "sourceObjects": objects,
        })
    };
    let cases = [
        (
            "oracle",
            serde_json::json!([{
                "name": "APP.ORDERS", "target": "orders", "loadMode": "replace_dedup",
                "primaryKey": ["ID"], "excludedColumns": ["ID"]
            }]),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "postgres",
            serde_json::json!([{
                "name": "public.orders", "target": "orders", "loadMode": "replace_dedup",
                "primaryKey": ["id"], "excludedColumns": ["id"]
            }]),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "postgres",
            serde_json::json!([{
                "name": "public.orders", "target": "orders", "excludedColumns": "note"
            }]),
            StatusCode::BAD_REQUEST,
        ),
    ];
    for (driver, objects, expected) in cases {
        let cookie = session_cookie_for_user(&pool, user_id).await;
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/connectors/conn-pg-lakehouse/ingest-spec")
                    .header("cookie", cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&body(driver, objects.clone())).expect("serialize body"),
                    ))
                    .expect("build request"),
            )
            .await
            .expect("router never fails a request outright");
        assert_eq!(response.status(), expected, "{driver} {objects}");
    }
}

/// `SRC-11`: the run history, a run's log and Resume are a person's routes
/// (`connector:manage`); the four run reports are the orchestrator's
/// (`ingest:read`, then the handler's service-identity check). Each direction
/// is asserted: a `connector:manage`-only principal passes the gate of the
/// person's routes and is refused by the gate on the reports; an
/// `ingest:read`-only principal is refused by the gate on the person's routes
/// and, on the reports, passes the gate and is refused by the handler (it is a
/// user, not the service identity). The table-driven loops above cover the
/// zero-permission and Platform-Admin directions for all seven entries.
#[tokio::test]
async fn run_history_log_and_resume_need_connector_manage_and_run_reports_need_ingest_read() {
    let TestApp { router, pool } = spin_up().await;
    let manage = create_principal_with_permissions(&pool, "connector:manage").await;
    let ingest = create_principal_with_permissions(&pool, "ingest:read").await;
    let base = "/api/connectors/conn-pg-lakehouse";
    let person_routes = [
        ("GET", format!("{base}/runs")),
        ("GET", format!("{base}/runs/run-1/log")),
        ("POST", format!("{base}/resume")),
    ];
    let report_routes = [
        ("POST", format!("{base}/run-reports")),
        ("POST", format!("{base}/run-reports/run-1/attempts")),
        ("POST", format!("{base}/run-reports/run-1/log")),
        ("POST", format!("{base}/run-reports/run-1/end")),
    ];
    for (method, path) in &person_routes {
        let cookie = session_cookie_for_user(&pool, manage).await;
        let resp = request_with_cookie(&router, method, path, &cookie).await;
        assert_ne!(resp.status(), StatusCode::FORBIDDEN, "{method} {path}");
        assert_ne!(resp.status(), StatusCode::UNAUTHORIZED, "{method} {path}");

        let cookie = session_cookie_for_user(&pool, ingest).await;
        let resp = request_with_cookie(&router, method, path, &cookie).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {path}");
    }
    for (method, path) in &report_routes {
        let cookie = session_cookie_for_user(&pool, manage).await;
        let resp = request_with_cookie(&router, method, path, &cookie).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {path}");
        let text = String::from_utf8_lossy(&to_bytes(resp.into_body(), usize::MAX).await.unwrap())
            .into_owned();
        assert!(
            text.contains("ingest:read"),
            "the gate names the permission: {text}"
        );

        let cookie = session_cookie_for_user(&pool, ingest).await;
        let resp = request_with_cookie(&router, method, path, &cookie).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {path}");
        let text = String::from_utf8_lossy(&to_bytes(resp.into_body(), usize::MAX).await.unwrap())
            .into_owned();
        assert!(
            text.contains("service identity"),
            "passed the gate, refused by the handler: {text}"
        );
    }
}

/// `SRC-4` slice 4: the lag limit is a person's (`connector:manage`); the capture
/// observations are the orchestrator's (`ingest:read`, then the handler's
/// service-identity check). Both ways: a `connector:manage`-only principal passes
/// the gate of the limit route and is refused by the gate on the observations; an
/// `ingest:read`-only principal is refused by the gate on the limit route and, on
/// the observations, passes the gate and is refused by the handler (a user, not
/// the service identity). The table-driven loops above cover the zero-permission
/// and Platform-Admin directions for both entries.
#[tokio::test]
async fn the_lag_limit_needs_connector_manage_and_capture_observations_need_ingest_read() {
    let TestApp { router, pool } = spin_up().await;
    let manage = create_principal_with_permissions(&pool, "connector:manage").await;
    let ingest = create_principal_with_permissions(&pool, "ingest:read").await;
    let base = "/api/connectors/conn-pg-lakehouse";
    let limit = ("PUT", format!("{base}/lag-limit"));
    let observations = ("POST", format!("{base}/capture/observations"));

    let cookie = session_cookie_for_user(&pool, manage).await;
    let resp = request_with_cookie(&router, limit.0, &limit.1, &cookie).await;
    assert_ne!(resp.status(), StatusCode::FORBIDDEN, "{}", limit.1);
    assert_ne!(resp.status(), StatusCode::UNAUTHORIZED, "{}", limit.1);
    let cookie = session_cookie_for_user(&pool, ingest).await;
    let resp = request_with_cookie(&router, limit.0, &limit.1, &cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{}", limit.1);

    let cookie = session_cookie_for_user(&pool, manage).await;
    let resp = request_with_cookie(&router, observations.0, &observations.1, &cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let text = String::from_utf8_lossy(&to_bytes(resp.into_body(), usize::MAX).await.unwrap())
        .into_owned();
    assert!(
        text.contains("ingest:read"),
        "the gate names the permission: {text}"
    );
    let cookie = session_cookie_for_user(&pool, ingest).await;
    let resp = request_with_cookie(&router, observations.0, &observations.1, &cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let text = String::from_utf8_lossy(&to_bytes(resp.into_body(), usize::MAX).await.unwrap())
        .into_owned();
    assert!(
        text.contains("service identity"),
        "passed the gate, refused by the handler: {text}"
    );
}

/// `SRC-13` (decision D11): the discovery routes are a person's
/// (`connector:manage`), both ways, and the orchestrator's answer route is the
/// service identity's (`ingest:read`, then the handler's check). A
/// `connector:manage`-only principal passes the gate of the person's routes (the
/// handler answers 400 for the body it was sent, or 404 for an answer nobody
/// asked for) and is refused by the gate on the result route; an
/// `ingest:read`-only principal is refused by the gate on the person's routes
/// and, on the result route, passes the gate and is refused by the handler (it
/// is a user, not the service identity). The table-driven loops above cover the
/// zero-permission and Platform-Admin directions for all three entries.
#[tokio::test]
async fn discovery_routes_need_connector_manage_and_the_result_route_needs_ingest_read() {
    let TestApp { router, pool } = spin_up().await;
    let manage = create_principal_with_permissions(&pool, "connector:manage").await;
    let ingest = create_principal_with_permissions(&pool, "ingest:read").await;
    // SRC-13 review 3 BLOCKER 2: both principals join Meridian Group, the tenant of
    // `conn-pg-lakehouse`. The per-connector routes answer 404 for a connector outside
    // the caller's tenants (the route layer, before the handler), so without this the
    // person's routes answered 404 instead of reaching the handler's 400, and the
    // test's point (403 from the permission gate, not from the tenant gate) was lost.
    for user_id in [manage, ingest] {
        sqlx::query(
            "INSERT INTO app_user_tenant (user_id, tenant_id) \
             VALUES ($1, '11111111-1111-4111-8111-000000000001')",
        )
        .bind(user_id)
        .execute(&pool)
        .await
        .expect("join the connector's tenant");
    }
    let base = "/api/connectors/conn-pg-lakehouse";
    // A preview with no object is a 400 before any dial; a poll with nothing
    // requested is a 404. Neither touches a source.
    let person_routes = [
        (
            "POST",
            format!("{base}/discovery/preview"),
            StatusCode::BAD_REQUEST,
        ),
        (
            "GET",
            format!("{base}/discovery/list"),
            StatusCode::NOT_FOUND,
        ),
    ];
    for (method, path, reached) in &person_routes {
        let cookie = session_cookie_for_user(&pool, manage).await;
        let resp = request_with_cookie(&router, method, path, &cookie).await;
        assert_eq!(resp.status(), *reached, "{method} {path}");

        let cookie = session_cookie_for_user(&pool, ingest).await;
        let resp = request_with_cookie(&router, method, path, &cookie).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {path}");
    }

    let result_route = format!("{base}/discovery-results");
    let cookie = session_cookie_for_user(&pool, manage).await;
    let resp = request_with_cookie(&router, "POST", &result_route, &cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let text = String::from_utf8_lossy(&to_bytes(resp.into_body(), usize::MAX).await.unwrap())
        .into_owned();
    assert!(
        text.contains("ingest:read"),
        "the gate names the permission: {text}"
    );

    let cookie = session_cookie_for_user(&pool, ingest).await;
    let resp = request_with_cookie(&router, "POST", &result_route, &cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let text = String::from_utf8_lossy(&to_bytes(resp.into_body(), usize::MAX).await.unwrap())
        .into_owned();
    assert!(
        text.contains("service identity"),
        "passed the gate, refused by the handler: {text}"
    );
}

/// `SRC-12` part C: the OAuth sign-in routes of a connector are a person's
/// (`connector:manage`), the rotated-token report is the orchestrator's
/// (`ingest:read`, then the handler's service-identity check), and the
/// provider's callback needs a signed-in user and nothing more at the gate.
/// Each direction: a `connector:manage`-only principal passes the gate of the
/// person's routes (the handler answers 409, the seeded Postgres connector is
/// not an OAuth one) and is refused by the gate on the report; an
/// `ingest:read`-only principal is refused by the gate on the person's routes
/// and passes the gate on the report to be refused by the handler (a user, not
/// the service identity). The callback refuses nobody at the gate who is signed
/// in (a principal with no permission at all gets the fixed "not valid" page)
/// and answers 401 to nobody signed in.
#[tokio::test]
async fn oauth_routes_need_connector_manage_the_report_needs_ingest_read_and_the_callback_a_user() {
    let TestApp { router, pool } = spin_up().await;
    let manage = create_principal_with_permissions(&pool, "connector:manage").await;
    let ingest = create_principal_with_permissions(&pool, "ingest:read").await;
    let nobody = create_zero_permission_principal(&pool).await;
    // Both join the connector's tenant, as in the discovery test above, so the
    // person's routes reach the handler and the 403 is the permission gate's.
    for user_id in [manage, ingest] {
        sqlx::query(
            "INSERT INTO app_user_tenant (user_id, tenant_id) \
             VALUES ($1, '11111111-1111-4111-8111-000000000001')",
        )
        .bind(user_id)
        .execute(&pool)
        .await
        .expect("join the connector's tenant");
    }
    let base = "/api/connectors/conn-pg-lakehouse";
    let person_routes = [
        ("GET", format!("{base}/oauth")),
        ("POST", format!("{base}/oauth/start")),
        ("POST", format!("{base}/oauth/sign-out")),
    ];
    for (method, path) in &person_routes {
        let cookie = session_cookie_for_user(&pool, manage).await;
        let resp = request_with_cookie(&router, method, path, &cookie).await;
        assert_eq!(resp.status(), StatusCode::CONFLICT, "{method} {path}");

        let cookie = session_cookie_for_user(&pool, ingest).await;
        let resp = request_with_cookie(&router, method, path, &cookie).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {path}");
    }

    let report = format!("{base}/oauth/refresh-token");
    let cookie = session_cookie_for_user(&pool, manage).await;
    let resp = request_with_cookie(&router, "POST", &report, &cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let text = String::from_utf8_lossy(&to_bytes(resp.into_body(), usize::MAX).await.unwrap())
        .into_owned();
    assert!(
        text.contains("ingest:read"),
        "the gate names the permission: {text}"
    );
    let cookie = session_cookie_for_user(&pool, ingest).await;
    let resp = request_with_cookie(&router, "POST", &report, &cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let text = String::from_utf8_lossy(&to_bytes(resp.into_body(), usize::MAX).await.unwrap())
        .into_owned();
    assert!(
        text.contains("service identity"),
        "passed the gate, refused by the handler: {text}"
    );

    // The callback: signed in, with no permission at all, passes the gate and
    // gets the fixed page (no `state`); not signed in, 401.
    let callback = "/api/connectors/oauth/callback";
    let cookie = session_cookie_for_user(&pool, nobody).await;
    let resp = request_with_cookie(&router, "GET", callback, &cookie).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let text = String::from_utf8_lossy(&to_bytes(resp.into_body(), usize::MAX).await.unwrap())
        .into_owned();
    assert!(text.contains("Sign-in not completed"), "{text}");
    let anonymous = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(callback)
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
}

/// The upload routes (ADR 0014, decision 6; `DATA-17` added the four of a
/// chunked upload and slice 5 the comparison of several files) are gated by the existing
/// `connector:manage`, with no new permission: a seeded Data Engineer
/// (`bayu@meridian.example`) is never refused at the gate, a seeded Analyst
/// (`sari@meridian.example`, no `connector:manage`) always is. The two
/// table-driven loops above prove the zero-permission and Platform-Admin
/// directions for these entries by construction; this pins the real roles,
/// and `POST /api/uploads` by name.
///
/// What a Data Engineer's request then does is not asserted here: with no
/// storage credentials in `spin_up`, `POST /api/uploads` answers 503, and the
/// per-id routes answer 404 for an upload that does not exist.
/// `tests/upload_routes.rs` covers those.
#[tokio::test]
async fn a_data_engineer_is_not_refused_and_an_analyst_is_on_every_upload_route() {
    let TestApp { router, pool } = spin_up().await;

    for (method, path) in [
        ("POST", "/api/uploads"),
        ("GET", "/api/uploads"),
        ("GET", "/api/uploads/x"),
        ("DELETE", "/api/uploads/x"),
        ("GET", "/api/uploads/x/preview"),
        ("POST", "/api/uploads/x/ingest"),
        // DATA-17: the chunked upload. `sessions` belongs to no upload; the
        // other three answer 404 for an upload that does not exist.
        ("POST", "/api/uploads/sessions"),
        ("PUT", "/api/uploads/x/parts/1"),
        ("GET", "/api/uploads/x/parts"),
        ("POST", "/api/uploads/x/complete"),
        // DATA-18: the check of a column list.
        ("POST", "/api/uploads/x/check"),
        // DATA-17 slice 5: which other files can load into one table with this one.
        ("POST", "/api/uploads/x/compare"),
        // DATA-35: folders for uploaded files; unknown ids answer 404, not 401/403.
        ("GET", "/api/uploads/folders"),
        ("POST", "/api/uploads/folders"),
        ("PATCH", "/api/uploads/folders/x"),
        ("DELETE", "/api/uploads/folders/x"),
        ("POST", "/api/uploads/move"),
    ] {
        let engineer = session_cookie_for_seeded_user(&pool, "bayu@meridian.example").await;
        let resp = request_with_cookie(&router, method, path, &engineer).await;
        assert!(
            !matches!(
                resp.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ),
            "{method} {path}: a seeded Data Engineer holds connector:manage and must pass the \
             gate, got {}",
            resp.status()
        );

        let analyst = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;
        let resp = request_with_cookie(&router, method, path, &analyst).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "{method} {path}: a seeded Analyst lacks connector:manage and must be refused"
        );
    }
}

/// # SSRF: `PUT .../ingest-spec` refuses an obviously-internal dial host at
/// save time
///
/// This is a SECOND, non-authoritative check, on top of the dial-time
/// guard `connector_probe::resolve_checked`/Dagster's own `ssrf_guard`
/// already run — see `routes::connectors::ingest_spec_put`'s doc comment
/// for why a save-time check can never be the guarantee (DNS can change
/// between this `PUT` and a later `POST .../ingest/run`) and exists only
/// to fail fast on the common case (WS3 plan judge review Z1).
#[tokio::test]
async fn ingest_spec_put_rejects_a_dial_whose_host_resolves_internal() {
    let TestApp { router, pool } = spin_up().await;
    let user_id = create_principal_with_permissions(&pool, "connector:manage").await;
    // Meridian Group, `conn-pg-lakehouse`'s tenant: the per-connector
    // routes answer only for a connector in the caller's tenant.
    sqlx::query(
        "INSERT INTO app_user_tenant (user_id, tenant_id) \
         VALUES ($1, '11111111-1111-4111-8111-000000000001')",
    )
    .bind(user_id)
    .execute(&pool)
    .await
    .expect("join the connector's tenant");
    let cookie = session_cookie_for_user(&pool, user_id).await;

    let body = serde_json::json!({
        "adapter": "rest",
        "ingestMode": "batch",
        "dial": {
            "baseUrl": "http://127.0.0.1:9999",
            "auth": {"type": "bearer"},
            "pagination": {"type": "none"},
            "endpoints": [],
        },
        "sourceObjects": [],
        // SEC-14: this body moves `conn-pg-lakehouse` from `sql` to `rest`,
        // which is a re-point and so needs its credential in the same
        // request; without it the answer would be the 409 of that rule
        // (tests/connector_repoint.rs), not the address check's 400 this
        // test is about. The credential is a throwaway bearer token.
        "credential": { "primary": { "kind": "token", "value": "throwaway-token" } },
    });

    let response = router
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/connectors/conn-pg-lakehouse/ingest-spec")
                .header("cookie", cookie)
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&body).expect("serialize body"),
                ))
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");

    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "a rest dial whose baseUrl resolves to a loopback address must be refused at save \
         time, not just discovered on the next scheduled ingest run"
    );
}

// ── Dataset SLA (WS5 item E1, Y6) ────────────────────────────────────────

/// A principal holding ONLY `policy:read` (not `governance:write`) may
/// `GET /api/governance/sla` and is refused `PUT` on the same route —
/// mirrors `ingest_read_only_principal_may_get_but_not_put_ingest_spec`'s
/// shape: `GET`/`PUT` on one path are gated by two DIFFERENT seeded
/// permissions, not by one permission implying the other.
#[tokio::test]
async fn policy_read_only_principal_may_get_but_not_put_sla() {
    let TestApp { router, pool } = spin_up().await;
    let user_id = create_principal_with_permissions(&pool, "policy:read").await;

    let get_cookie = session_cookie_for_user(&pool, user_id).await;
    let get_resp = request_with_cookie(&router, "GET", "/api/governance/sla", &get_cookie).await;
    assert_ne!(
        get_resp.status(),
        StatusCode::FORBIDDEN,
        "policy:read alone must be enough to GET /api/governance/sla"
    );
    assert_ne!(
        get_resp.status(),
        StatusCode::UNAUTHORIZED,
        "a valid session must never be treated as unauthenticated"
    );

    let put_cookie = session_cookie_for_user(&pool, user_id).await;
    let put_resp = request_with_cookie(&router, "PUT", "/api/governance/sla", &put_cookie).await;
    assert_eq!(
        put_resp.status(),
        StatusCode::FORBIDDEN,
        "policy:read alone must NOT be enough to PUT /api/governance/sla -- that would hand \
         a read-only caller write authority"
    );
}

/// A principal holding ONLY `governance:write` (not `policy:read`) may
/// `PUT /api/governance/sla` and is refused `GET` on the same route — the
/// mirror image of the test above.
#[tokio::test]
async fn governance_write_only_principal_may_put_but_not_get_sla() {
    let TestApp { router, pool } = spin_up().await;
    let user_id = create_principal_with_permissions(&pool, "governance:write").await;

    let get_cookie = session_cookie_for_user(&pool, user_id).await;
    let get_resp = request_with_cookie(&router, "GET", "/api/governance/sla", &get_cookie).await;
    assert_eq!(
        get_resp.status(),
        StatusCode::FORBIDDEN,
        "governance:write alone must NOT be enough to GET /api/governance/sla -- that is a \
         distinct, policy:read-gated route"
    );

    let put_cookie = session_cookie_for_user(&pool, user_id).await;
    let put_resp = request_with_cookie(&router, "PUT", "/api/governance/sla", &put_cookie).await;
    assert_ne!(
        put_resp.status(),
        StatusCode::FORBIDDEN,
        "governance:write alone must be enough to PUT /api/governance/sla"
    );
    assert_ne!(
        put_resp.status(),
        StatusCode::UNAUTHORIZED,
        "a valid session must never be treated as unauthenticated"
    );
}

// ── Who reads the audit trail (`GOV-1`, feature page Decision 9) ─────────

/// Every role holds `governance:read`, so that permission alone must not open
/// the audit trail list: `Kind::Audit` also needs `audit:read`, with a fixed
/// sentence that names it.
#[tokio::test]
async fn the_audit_list_needs_audit_read_and_a_governance_reader_without_it_is_refused() {
    let TestApp { router, pool } = spin_up().await;
    let analyst = create_principal_with_permissions(&pool, "query:read,governance:read").await;
    let cookie = session_cookie_for_user(&pool, analyst).await;
    let resp = request_with_cookie(&router, "GET", "/api/governance/audit", &cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let body = String::from_utf8_lossy(&bytes).into_owned();
    assert!(
        body.contains("audit:read"),
        "the refusal names the permission: {body}"
    );

    let auditor = create_principal_with_permissions(&pool, "governance:read,audit:read").await;
    let cookie = session_cookie_for_user(&pool, auditor).await;
    let resp = request_with_cookie(&router, "GET", "/api/governance/audit", &cookie).await;
    assert_eq!(resp.status(), StatusCode::OK);

    // The other kinds keep `governance:read` alone.
    let cookie = session_cookie_for_user(&pool, analyst).await;
    let resp = request_with_cookie(&router, "GET", "/api/governance/residency", &cookie).await;
    assert_eq!(resp.status(), StatusCode::OK);
}

/// The audit trail's actor list — the person filter's source (`GOV-1`
/// acceptance follow-up, D2) — is its own route with `audit:read` and nothing
/// else, asserted both ways: no session is 401, a `governance:read` holder
/// without `audit:read` is 403 with the permission named, and a holder gets
/// in.
#[tokio::test]
async fn the_audit_actors_route_needs_audit_read_and_a_governance_reader_without_it_is_refused() {
    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/governance/audit/actors";

    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == uri)
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresPermission("audit:read")),
    );

    let none = request_with_cookie(&router, "GET", uri, "").await;
    assert_eq!(none.status(), StatusCode::UNAUTHORIZED);

    let analyst = create_principal_with_permissions(&pool, "query:read,governance:read").await;
    let analyst_cookie = session_cookie_for_user(&pool, analyst).await;
    let refused = request_with_cookie(&router, "GET", uri, &analyst_cookie).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(refused.into_body(), usize::MAX).await.unwrap();
    let body = String::from_utf8_lossy(&bytes).into_owned();
    assert!(
        body.contains("audit:read"),
        "the refusal names the permission: {body}"
    );

    let auditor = create_principal_with_permissions(&pool, "governance:read,audit:read").await;
    let cookie = session_cookie_for_user(&pool, auditor).await;
    let allowed = request_with_cookie(&router, "GET", uri, &cookie).await;
    assert_eq!(allowed.status(), StatusCode::OK);
}

/// `SEC-66`: the Gold-export and agent-run GETs are no longer open to any
/// signed-in user. A Dashboard Viewer is refused with 403 at the gate on
/// every one of them; a holder of the new read permission (and, for Gold,
/// the pre-existing `gold:export` holder) clears it. The bodies name the
/// permission so the console can say what is missing. Downstream handlers
/// are allowed to answer 5xx here — only 401/403 is an authz failure.
/// WEB-4 retired the runs-LIST route, so only the retained `{id}` detail
/// is probed for the agent-run read permission; the retired path's 404 is
/// pinned by `web4_retired_paths_are_not_registered_and_kept_paths_are`.
#[tokio::test]
async fn sec66_read_routes_refuse_a_dashboard_viewer_and_accept_the_new_read_grants() {
    let TestApp { router, pool } = spin_up().await;

    let gold_gets = [
        "/api/gold/export/mart_x",
        "/api/gold/exports?mart=mart_x",
        "/api/gold/export/mart_x/consumers",
        "/api/gold/publications",
        "/api/gold/export/mart_x/publication",
        // DATA-66 D8/D10: the watcher's due list.
        "/api/gold/sync-due",
    ];
    // WEB-4 retired `GET /api/agents/runs` (list); only the detail route is
    // mounted, so the SEC-66 read gate is checked on that one path.
    let agent_gets = ["/api/agents/runs/run-x"];

    let viewer = create_principal_with_permissions(&pool, "dashboard:read").await;
    let viewer_cookie = session_cookie_for_user(&pool, viewer).await;
    for path in gold_gets.iter().chain(agent_gets.iter()) {
        let refused = request_with_cookie(&router, "GET", path, &viewer_cookie).await;
        assert_eq!(
            refused.status(),
            StatusCode::FORBIDDEN,
            "a Dashboard Viewer must be refused on GET {path}"
        );
        let bytes = to_bytes(refused.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8_lossy(&bytes).into_owned();
        let expected = if path.starts_with("/api/gold/") {
            "gold:read"
        } else {
            "agent:read"
        };
        assert!(
            body.contains(expected),
            "the 403 for GET {path} must name {expected}: {body}"
        );
    }

    for (path, permissions, label) in [
        (gold_gets[0], "gold:read", "a gold:read holder"),
        (gold_gets[1], "gold:export", "a gold:export holder"),
        (gold_gets[2], "gold:read", "a gold:read holder"),
        (gold_gets[3], "gold:read", "a gold:read holder"),
        (gold_gets[4], "gold:export", "a gold:export holder"),
        // DATA-66 D10: the watcher's handler guard is `check_export_token`,
        // so `gold:export` is the permission that clears it (the
        // scheduler's own path is the service identity / run token).
        (gold_gets[5], "gold:export", "a gold:export holder"),
        (agent_gets[0], "agent:read", "an agent:read holder"),
    ] {
        let user_id = create_principal_with_permissions(&pool, permissions).await;
        let cookie = session_cookie_for_user(&pool, user_id).await;
        let response = request_with_cookie(&router, "GET", path, &cookie).await;
        assert!(
            !matches!(
                response.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ),
            "{label} must clear the gate on GET {path}, got {}",
            response.status()
        );
    }
}

/// `WEB-8` S2 T8 (D8): `GET /api/governance/row-filter-grammar` needs
/// `policy:read` and nothing less, asserted both ways: no session is 401, a
/// principal with another permission is 403, and a `policy:read` holder gets
/// past the gate with the grammar's two lists.
#[tokio::test]
async fn row_filter_grammar_route_needs_policy_read_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/governance/row-filter-grammar";

    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == uri)
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresPermission("policy:read")),
    );

    let none = request_with_cookie(&router, "GET", uri, "").await;
    assert_eq!(none.status(), StatusCode::UNAUTHORIZED);

    let analyst = create_principal_with_permissions(&pool, "query:read").await;
    let analyst_cookie = session_cookie_for_user(&pool, analyst).await;
    let refused = request_with_cookie(&router, "GET", uri, &analyst_cookie).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);

    let reader = create_principal_with_permissions(&pool, "policy:read").await;
    let reader_cookie = session_cookie_for_user(&pool, reader).await;
    let allowed = request_with_cookie(&router, "GET", uri, &reader_cookie).await;
    assert_eq!(allowed.status(), StatusCode::OK);
    let body = to_bytes(allowed.into_body(), usize::MAX)
        .await
        .expect("the grammar body reads");
    let body: serde_json::Value = serde_json::from_slice(&body).expect("the body is JSON");
    assert!(
        body["functions"]
            .as_array()
            .is_some_and(|functions| !functions.is_empty()),
        "the route answers its functions: {body}"
    );
    assert!(
        body["operators"]
            .as_array()
            .is_some_and(|operators| !operators.is_empty()),
        "the route answers its operators: {body}"
    );
    assert!(
        body["forms"]
            .as_array()
            .is_some_and(|forms| !forms.is_empty()),
        "the route answers its forms: {body}"
    );
}

/// SEC-23 (F1/F2): a principal holding other write permissions but NOT
/// `governance:write` is refused (403) when it adds a quality,
/// classification or residency rule, and nothing is stored. The bodies are
/// valid, so a 403 can only come from the permission gate, and the row
/// counts prove the handler never ran.
#[tokio::test]
async fn adding_a_governance_rule_without_governance_write_is_refused_and_stores_nothing() {
    let TestApp { router, pool } = spin_up().await;
    let user_id = create_principal_with_permissions(
        &pool,
        "catalog:read,catalog:write,policy:read,policy:write,query:read,pipeline:write",
    )
    .await;

    let cases = [
        (
            "quality",
            "quality_rule",
            serde_json::json!({
                "name": "sec23-no-write", "asset": "gold.orders", "dimension": "completeness",
                "threshold": "99%", "severity": "high",
            }),
        ),
        (
            "classification",
            "classification_rule",
            serde_json::json!({
                "asset": "gold.orders", "column": "email", "classification": "PII",
                "maskingRule": "hash",
            }),
        ),
        (
            "residency",
            "residency_rule",
            serde_json::json!({
                "tenant": "sec23", "classification": "PII", "approvedSites": ["site-a"],
                "crossSiteAllowed": false, "allowedOutput": "none",
            }),
        ),
    ];
    for (kind, table, body) in cases {
        // safe: only the constant `table` from the array above is formatted
        // in; never user input.
        let count_sql = format!("SELECT count(*) FROM {table}");
        let before: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql.as_str()))
            .fetch_one(&pool)
            .await
            .expect("count rules before");
        let cookie = session_cookie_for_user(&pool, user_id).await;
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/governance/{kind}"))
                    .header("cookie", cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&body).expect("serialize body"),
                    ))
                    .expect("build request"),
            )
            .await
            .expect("router never fails a request outright");
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "adding a {kind} rule without governance:write must be refused"
        );
        // safe: `table` is a constant from the array above, never user input.
        let after: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql.as_str()))
            .fetch_one(&pool)
            .await
            .expect("count rules after");
        assert_eq!(before, after, "a refused {kind} rule must store nothing");
    }
}

/// # Input validation: `expectedIntervalMinutes: 0` is refused at the
/// route, never reaching the database (WS5 plan review U12 — both layers
/// tested, not just the store-level `CHECK` in
/// `lakehouse-store/tests/governance.rs`).
///
/// `put_sla` validates the body (`validate_namespaced_table`, then the
/// `expectedIntervalMinutes <= 0` check) BEFORE it ever calls `pool(&state)`
/// to reach Postgres, so this is a real 400, not a database error
/// reinterpreted as one — see `routes::governance::put_sla`'s doc comment.
#[tokio::test]
async fn put_sla_rejects_a_non_positive_interval_before_touching_the_database() {
    let TestApp { router, pool } = spin_up().await;
    let user_id = create_principal_with_permissions(&pool, "governance:write").await;
    let cookie = session_cookie_for_user(&pool, user_id).await;

    let body = serde_json::json!({
        "tableName": "gold.orders",
        "expectedIntervalMinutes": 0,
    });

    let response = router
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/governance/sla")
                .header("cookie", cookie)
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&body).expect("serialize body"),
                ))
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");

    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "a zero expectedIntervalMinutes must be refused at the route, not surfaced as a \
         500 from the database CHECK constraint"
    );
}

/// A malformed `tableName` (no `.`, so it cannot split into
/// `<namespace>.<table>`) is refused the same way, for the same reason.
#[tokio::test]
async fn put_sla_rejects_a_table_name_with_no_namespace() {
    let TestApp { router, pool } = spin_up().await;
    let user_id = create_principal_with_permissions(&pool, "governance:write").await;
    let cookie = session_cookie_for_user(&pool, user_id).await;

    let body = serde_json::json!({
        "tableName": "orders",
        "expectedIntervalMinutes": 60,
    });

    let response = router
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/governance/sla")
                .header("cookie", cookie)
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&body).expect("serialize body"),
                ))
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");

    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "a tableName with no <namespace>.<table> split must be refused at the route"
    );
}

/// # Input validation: malformed body -> 400 with the `{"error": "..."}`
/// envelope
///
/// `POST /api/auth/login` is `Policy::Public`, so this is the one route in
/// the table where a malformed-body 400 is reachable with zero setup
/// (every other `POST`/`PUT` route is behind the auth gate, and its body
/// is never even read on an unauthenticated/under-permissioned request —
/// see the module doc comment on why the authz loops above never send a
/// body at all).
#[tokio::test]
async fn malformed_login_body_is_a_400_with_the_error_envelope() {
    let TestApp { router, .. } = spin_up().await;

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .body(Body::from("not json at all"))
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .expect("content-type header"),
        "application/json;charset=utf-8"
    );
    let bytes = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("valid JSON body");
    assert!(
        body.get("error")
            .and_then(serde_json::Value::as_str)
            .is_some(),
        "expected an {{\"error\": \"...\"}} envelope, got {body}"
    );
}

/// A well-formed-JSON-but-wrong-shape login body (missing `password`) is
/// still a 400 with the same envelope — `serde`'s `#[derive(Deserialize)]`
/// rejection path, not just the raw-JSON-parse-failure path above.
#[tokio::test]
async fn wrong_shaped_login_body_is_also_a_400_with_the_error_envelope() {
    let TestApp { router, .. } = spin_up().await;

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .body(Body::from(r#"{"email": "someone@example.com"}"#))
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("valid JSON body");
    assert!(body.get("error").is_some());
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

/// Every `(method, pattern)` the route sources register, deduped and sorted.
///
/// This walks every `.rs` file under `src/routes/` rather than reading one
/// file: registrations move into per-feature modules in a later step, and a
/// single-file `include_str!` would silently stop seeing them after that move.
fn registered_routes() -> Vec<(String, String)> {
    // The extractor is applied to one source file at a time; its mechanics are
    // unchanged from the single-file version this replaced.
    fn parse_source(src: &str, registered: &mut Vec<(String, String)>) {
        // Strip comment lines first. The route sources' own doc comments (in
        // particular `routes/mod.rs`) contain a worked example of a
        // deliberately-unclassified route (`/api/__throwaway`), which a naive
        // scan reports as a real registration.
        let code: String = src
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");

        let mut rest = code.as_str();
        while let Some(at) = rest.find(".route(") {
            rest = &rest[at + ".route(".len()..];
            // The pattern is the first string literal in the call.
            let Some(open) = rest.find('"') else { break };
            let Some(close) = rest[open + 1..].find('"') else {
                break;
            };
            let pattern = &rest[open + 1..open + 1 + close];
            // Only the routes this file cares about: the `/api/*` surface and
            // the two health routes (`/health` and, since REL-2 decision D7,
            // `/health/ready` — the readiness probe is public too, so it must
            // be classified like every other route).
            if !pattern.starts_with("/api/") && pattern != "/health" && pattern != "/health/ready" {
                continue;
            }
            // Method handlers appear between the pattern and the closing paren
            // of this `.route(` call; a following `.route(` bounds the search.
            let tail = &rest[open + 1 + close..];
            let bound = tail.find(".route(").unwrap_or(tail.len());
            let handlers = &tail[..bound];
            for (needle, method) in [
                ("get(", "GET"),
                ("post(", "POST"),
                ("put(", "PUT"),
                ("patch(", "PATCH"),
                ("delete(", "DELETE"),
            ] {
                if handlers.contains(needle) {
                    registered.push((method.to_owned(), pattern.to_owned()));
                }
            }
        }
    }

    fn visit(dir: &std::path::Path, registered: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).expect("read src/routes directory") {
            let path = entry.expect("read src/routes entry").path();
            if path.is_dir() {
                visit(&path, registered);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                let src = std::fs::read_to_string(&path).expect("read route source");
                parse_source(&src, registered);
            }
        }
    }

    let routes_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/routes");
    let mut registered = Vec::new();
    visit(&routes_dir, &mut registered);
    // One static `.route(` call can be reached through more than one source
    // file, so dedupe before the list is pinned as a fixture.
    registered.sort();
    registered.dedup();
    registered
}

/// Every route the router actually registers must have a `POLICY_TABLE`
/// entry — the direction the two loops above do NOT cover.
///
/// They iterate `POLICY_TABLE` and prove each entry behaves correctly, which
/// says nothing about a route that was registered and then never classified.
/// `auth_gate` denies an unclassified route with a hard 500 rather than a
/// silent allow, so the failure mode is loud at runtime but invisible to the
/// test suite — `DELETE /api/connectors/{id}` shipped exactly that way, 500ing
/// on every call.
///
/// `axum::Router` exposes no way to enumerate its routes, so this parses the
/// `.route("<pattern>", get(..).post(..).delete(..))` registrations out of the
/// route sources via [`registered_routes`]. Parsing source is unlovely, but the
/// alternative is a hand-maintained list that drifts in exactly the same way
/// the bug it is catching did.
#[test]
fn every_registered_route_has_a_policy_entry() {
    let registered = registered_routes();

    assert!(
        registered.len() > 50,
        "parsed only {} routes from src/routes/ — the extractor is probably \
         broken rather than the router being tiny",
        registered.len()
    );

    let missing: Vec<_> = registered
        .iter()
        .filter(|(m, p)| !POLICY_TABLE.iter().any(|(pm, pp, _)| pm == m && pp == p))
        .collect();

    assert!(
        missing.is_empty(),
        "these routes are registered but absent from POLICY_TABLE, so auth_gate \
         will 500 on every call to them: {missing:?}"
    );
}

/// Pin the whole route/policy surface byte-for-byte so the by-feature split
/// that follows cannot change a route or a policy unnoticed: code may move
/// between files, but this fixture must not change by even one byte.
#[test]
fn route_policy_snapshot_matches_fixture() {
    let mut policy_lines: Vec<String> = POLICY_TABLE
        .iter()
        .map(|(m, p, pol)| format!("{m} {p} {pol:?}"))
        .collect();
    policy_lines.sort();

    let mut route_lines: Vec<String> = registered_routes()
        .into_iter()
        .map(|(m, p)| format!("{m} {p}"))
        .collect();
    route_lines.sort();
    route_lines.dedup();

    let actual = format!(
        "# policy\n{}\n# routes\n{}\n",
        policy_lines.join("\n"),
        route_lines.join("\n")
    );

    let fixture_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/route_policy_snapshot.txt"
    );
    // Regeneration is opt-in so an accidental diff fails loudly instead of
    // quietly rewriting the pin.
    if std::env::var_os("UPDATE_ROUTE_POLICY_SNAPSHOT").is_some() {
        std::fs::write(fixture_path, &actual).expect("write snapshot fixture");
        return;
    }
    let expected = std::fs::read_to_string(fixture_path).expect("read snapshot fixture");
    assert_eq!(
        actual, expected,
        "the route/policy surface changed; if that is intentional, set \
         UPDATE_ROUTE_POLICY_SNAPSHOT=1 on purpose, commit the fixture diff, \
         and say why"
    );
}

/// `GET /api/auth/me` returns each membership as `{id, name, slug}` — not
/// the bare `Vec<String>` of UUID strings the previous shape used, so a
/// tenant-switcher has something to render. `sari@meridian.example` is
/// seeded into exactly one tenant (`meridian-retail`,
/// `0002_seed_identity.sql`), so the assertion is exact: one structured
/// entry, every field a string.
#[tokio::test]
async fn me_response_returns_structured_tenants_not_bare_uuid_strings() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;

    let resp = request_with_cookie(&router, "GET", "/api/auth/me", &cookie).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let bytes = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("valid JSON body");
    let tenants = body["tenants"]
        .as_array()
        .expect("`tenants` is an array (not the legacy bare-uuid array)");
    assert_eq!(
        tenants.len(),
        1,
        "sari@meridian.example is seeded into exactly one tenant (0002_seed_identity.sql)"
    );
    let entry = &tenants[0];
    assert!(
        entry["id"].is_string(),
        "tenant[0].id must be a string (not a bare-UUID string), got {:?}",
        entry["id"]
    );
    assert!(
        entry["name"].is_string(),
        "tenant[0].name must be a string, got {:?}",
        entry["name"]
    );
    assert!(
        entry["slug"].is_string(),
        "tenant[0].slug must be a string, got {:?}",
        entry["slug"]
    );
    assert_eq!(
        entry["slug"].as_str(),
        Some("meridian-retail"),
        "sari's only seeded tenant is meridian-retail (0002_seed_identity.sql)"
    );
}

// ── The two non-OIDC admin actions under audit
// (`create_tenant`, `revoke_session`) each write a real `audit_event`
// row on success. The OIDC-callback audit test lives in
// `routes/auth.rs::tests` because its wiremock round-trip harness is
// local to that module. These two live here because they only need the
// shared `spin_up`/`session_cookie_for_user`/`request_with_cookie` triple
// and a `#[tokio::test]` over the real router, exactly the shape the
// rest of this file already follows. ──────────────────────────────────────

/// `POST /api/identity/tenants` writes a `audit_event` row on success
/// with `action = 'identity.tenant.create'`,
/// `resource_kind = 'tenant'`, `resource_id = <new tenant's id>`, and
/// `outcome = 'executed'`.
///
/// `spin_up()` does not override `LAKEKEEPER_ADMIN_TOKEN_FILE`, so
/// `AppState::lakekeeper_admin` is `None` and the route's
/// no-admin early return fires AFTER the audit write — exactly the
/// "audit fires whether or not provisioning is reachable" property the
/// audit-write comment in `routes::identity::create_tenant` calls out.
#[tokio::test]
async fn create_tenant_writes_an_audit_event_on_success() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;

    let body_bytes = serde_json::to_vec(&serde_json::json!({
        "name": "Acme Co",
        "slug": "acme-co",
        "plan": "Standard",
        "residency": "US",
    }))
    .expect("serialize body");

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/identity/tenants")
                .header("cookie", cookie)
                .header("content-type", "application/json")
                .body(Body::from(body_bytes))
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");

    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "create_tenant must succeed (the tenant row is created and the \
         audit row is written even when no Lakekeeper admin is configured \
         on this deployment)"
    );

    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read response body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("valid JSON body");
    let tenant_id = body["id"]
        .as_str()
        .expect("the response body carries the new tenant's id");

    let row: (String, Option<String>, Option<String>, String) = sqlx::query_as(
        "SELECT action, resource_kind, resource_id, outcome FROM audit_event \
         WHERE action = 'identity.tenant.create' ORDER BY at DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .expect("an audit_event row for identity.tenant.create must exist");

    assert_eq!(row.0, "identity.tenant.create");
    assert_eq!(row.1.as_deref(), Some("tenant"));
    assert_eq!(
        row.2.as_deref(),
        Some(tenant_id),
        "resource_id must point at the new tenant's id"
    );
    assert_eq!(row.3, "executed");
}

/// `DELETE /api/auth/sessions/{id}` writes a `audit_event` row on
/// success with `action = 'auth.session.revoke'`, `resource_id` =
/// the session's UUID, and `outcome = 'executed'`.
///
/// Two live sessions are minted for the same `app_user.id`: one
/// carries the cookie that drives the DELETE (so the auth gate
/// resolves the caller as that user), and the other is the target of
/// the DELETE. `revoke_session_as_caller`'s SQL predicate
/// (`WHERE id = $1 AND revoked_at IS NULL AND ($3 OR app_user_id = $2)`)
/// accepts the second because both sessions belong to the same user.
#[tokio::test]
async fn delete_session_writes_an_audit_event() {
    let TestApp { router, pool } = spin_up().await;
    let user_id: Uuid = sqlx::query_scalar(
        "INSERT INTO app_user (name, username, email) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind("caller")
    .bind("caller-audit-revoke")
    .bind("caller-audit-revoke@x.invalid")
    .fetch_one(&pool)
    .await
    .expect("insert a caller");

    // Two sessions: one carries the cookie doing the DELETE, one is
    // the target. `revoke_session` checks ownership via the SQL
    // predicate, so both have to belong to the same `app_user.id`.
    let caller_cookie = session_cookie_for_user(&pool, user_id).await;
    let _target_cookie = session_cookie_for_user(&pool, user_id).await;
    let target_session_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM session \
         WHERE app_user_id = $1 AND revoked_at IS NULL \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(user_id)
    .fetch_one(&pool)
    .await
    .expect("look up the target session id");

    let response = request_with_cookie(
        &router,
        "DELETE",
        &format!("/api/auth/sessions/{target_session_id}"),
        &caller_cookie,
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let row: (String, Option<String>, String) = sqlx::query_as(
        "SELECT action, resource_id, outcome FROM audit_event \
         WHERE action = 'auth.session.revoke' ORDER BY at DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .expect("an audit_event row for auth.session.revoke must exist");

    assert_eq!(row.0, "auth.session.revoke");
    assert_eq!(row.2, "executed");
    assert_eq!(
        row.1.as_deref(),
        Some(target_session_id.to_string().as_str()),
        "resource_id must be the UUID string of the session that was \
         revoked (the request path's {{id}}, never the caller's bearer \
         token)"
    );
}

// ── Governed tag keys (DATA-12 part 2) ───────────────────────────────────

/// The four `/api/governance/tag-keys` routes, asserted in both directions:
/// a principal holding ONLY `catalog:read` may list the keys (an editor needs
/// them to render pickers) and is refused every write; a principal holding
/// ONLY `governance:write` may define, change and remove keys and is refused
/// the list, which is a distinct, `catalog:read`-gated route. Each write is
/// sent with an empty body, so a pass is anything but 401/403 (the handler
/// then answers 400/404 for the body or key) and a refusal stores nothing.
#[tokio::test]
async fn tag_key_routes_are_gated_in_both_directions() {
    // PR #106 review R2 SHOULD-FIX 1: catalog-tenant caller
    let mut env = std::collections::HashMap::new();
    let catalog_tenant = "11111111-1111-4111-8111-000000000001";
    env.insert("CATALOG_TENANT_ID".to_owned(), catalog_tenant.to_owned());
    let TestApp { router, pool } = common::spin_up_with_env(&env).await;

    let reader = create_principal_with_permissions(&pool, "catalog:read").await;
    let admin = create_principal_with_permissions(&pool, "governance:write").await;
    let tenant_uuid: Uuid = catalog_tenant.parse().unwrap();
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2), ($3, $2)")
        .bind(reader)
        .bind(tenant_uuid)
        .bind(admin)
        .execute(&pool)
        .await
        .expect("associate test users with catalog tenant");

    let writes = [
        ("POST", "/api/governance/tag-keys", StatusCode::BAD_REQUEST),
        (
            "PUT",
            "/api/governance/tag-keys/data_domain",
            StatusCode::BAD_REQUEST,
        ),
        (
            "DELETE",
            "/api/governance/tag-keys/data_domain",
            StatusCode::NOT_FOUND,
        ),
    ];

    let reader_cookie = session_cookie_for_user(&pool, reader).await;
    let listed =
        request_with_cookie(&router, "GET", "/api/governance/tag-keys", &reader_cookie).await;
    // PR #106 review R3 SHOULD-FIX 15: strict positive assertions
    assert_eq!(
        listed.status(),
        StatusCode::OK,
        "catalog:read alone must be enough to list the tag keys"
    );
    for (method, path, _) in writes {
        let resp = request_with_cookie(&router, method, path, &reader_cookie).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "catalog:read alone must NOT be enough to {method} {path}"
        );
    }

    let admin_cookie = session_cookie_for_user(&pool, admin).await;
    let refused =
        request_with_cookie(&router, "GET", "/api/governance/tag-keys", &admin_cookie).await;
    assert_eq!(
        refused.status(),
        StatusCode::FORBIDDEN,
        "governance:write alone must NOT be enough to list the tag keys"
    );
    // PR #106 review R3 SHOULD-FIX 15: strict positive assertions with exact handler status
    for (method, path, expected) in writes {
        let resp = request_with_cookie(&router, method, path, &admin_cookie).await;
        assert_eq!(
            resp.status(),
            expected,
            "governance:write must reach handler for {method} {path} (answering {expected})"
        );
    }

    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM governed_tag_key")
        .fetch_one(&pool)
        .await
        .expect("count keys");
    assert_eq!(stored, 0, "no empty-bodied request may store a key");
}

// ── Quality incidents (DATA-14) ─────────────────────────────────────────

/// The two `/api/governance/quality/incidents` routes, asserted in both
/// directions: any login may list incidents (like the quality rule list), a
/// principal without `governance:write` is refused the resolve (403) and
/// nothing changes, and one holding `governance:write` alone is past the gate
/// (the unknown incident then answers 404, not 401/403).
#[tokio::test]
async fn quality_incident_routes_are_gated_in_both_directions() {
    // PR #106 review R2 SHOULD-FIX 1: catalog-tenant caller
    let mut env = std::collections::HashMap::new();
    let catalog_tenant = "11111111-1111-4111-8111-000000000001";
    env.insert("CATALOG_TENANT_ID".to_owned(), catalog_tenant.to_owned());
    let TestApp { router, pool } = common::spin_up_with_env(&env).await;

    let reader = create_principal_with_permissions(&pool, "catalog:read").await;
    let admin = create_principal_with_permissions(&pool, "governance:write").await;
    let tenant_uuid: Uuid = catalog_tenant.parse().unwrap();
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2), ($3, $2)")
        .bind(reader)
        .bind(tenant_uuid)
        .bind(admin)
        .execute(&pool)
        .await
        .expect("associate test users with catalog tenant");
    let resolve = "/api/governance/quality/incidents/00000000-0000-4000-8000-000000000000/resolve";

    let reader_cookie = session_cookie_for_user(&pool, reader).await;
    let listed = request_with_cookie(
        &router,
        "GET",
        "/api/governance/quality/incidents",
        &reader_cookie,
    )
    .await;
    // PR #106 review R3 SHOULD-FIX 15: strict positive assertion
    assert_eq!(
        listed.status(),
        StatusCode::OK,
        "any login may list incidents"
    );
    let refused = request_with_cookie(&router, "POST", resolve, &reader_cookie).await;
    assert_eq!(
        refused.status(),
        StatusCode::FORBIDDEN,
        "catalog:read alone must NOT be enough to resolve an incident"
    );

    let admin_cookie = session_cookie_for_user(&pool, admin).await;
    let allowed = request_with_cookie(&router, "POST", resolve, &admin_cookie).await;
    // PR #106 review R3 SHOULD-FIX 15: empty body answers 400
    assert_eq!(
        allowed.status(),
        StatusCode::BAD_REQUEST,
        "governance:write must be enough to reach resolve handler which answers 400 on empty body"
    );

    let anonymous = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/governance/quality/incidents")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
}

/// `GOV-11` (`DEC-20`; QA `LH-DATA-12-07` F2): after
/// `0138_data_engineer_catalog_read.sql` the seeded Data Engineer — the role
/// that edits catalog entries — can open the Catalog and a table's page. It
/// still cannot create roles.
#[tokio::test]
async fn a_seeded_data_engineer_may_read_the_catalog() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "bayu@meridian.example").await;

    for path in ["/api/catalog", "/api/lakehouse/tables"] {
        let resp = request_with_cookie(&router, "GET", path, &cookie).await;
        assert_ne!(resp.status(), StatusCode::UNAUTHORIZED, "{path}");
        assert_ne!(resp.status(), StatusCode::FORBIDDEN, "{path}");
    }

    let denied = request_with_cookie(&router, "POST", "/api/identity/roles", &cookie).await;
    assert_eq!(
        denied.status(),
        StatusCode::FORBIDDEN,
        "catalog:read does not make the role an identity administrator"
    );
}

/// `OPS-21` (owner decision 2026-11-24): the System-status compaction route
/// carries the same `catalog:read` floor as the table listing. Assert the exact
/// `POLICY_TABLE` entry and both sides of the gate: no session is 401, a
/// principal without the permission is 403 naming it, and a holder of
/// `catalog:read` is past the gate. Downstream handlers may answer 5xx here —
/// see this file's module doc comment on what "not 401/403" proves.
#[tokio::test]
async fn the_compaction_status_route_needs_catalog_read_and_a_reader_without_it_is_refused() {
    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/lakehouse/compaction-status";

    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == uri)
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresPermission("catalog:read")),
    );

    let none = request_with_cookie(&router, "GET", uri, "").await;
    assert_eq!(none.status(), StatusCode::UNAUTHORIZED);

    let query_reader = create_principal_with_permissions(&pool, "query:read").await;
    let query_reader_cookie = session_cookie_for_user(&pool, query_reader).await;
    let refused = request_with_cookie(&router, "GET", uri, &query_reader_cookie).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(refused.into_body(), usize::MAX).await.unwrap();
    let body = String::from_utf8_lossy(&bytes).into_owned();
    assert!(
        body.contains("catalog:read"),
        "the refusal names the permission: {body}"
    );

    let reader = create_principal_with_permissions(&pool, "catalog:read").await;
    let cookie = session_cookie_for_user(&pool, reader).await;
    let allowed = request_with_cookie(&router, "GET", uri, &cookie).await;
    let status = allowed.status();
    assert_ne!(status, StatusCode::UNAUTHORIZED, "actual status: {status}");
    assert_ne!(status, StatusCode::FORBIDDEN, "actual status: {status}");
}

/// `GOV-10` (`DEC-17`; QA `LH-DATA-14-04`, `TC-1728`): running an authored
/// rule by hand needs `governance:write`. A principal holding `query:read`
/// and `governance:read` is refused (403); one holding `governance:write`
/// alone is past the gate and the unknown rule answers 404; no cookie at all
/// answers 401.
#[tokio::test]
async fn running_a_quality_rule_by_hand_is_gated_in_both_directions() {
    let TestApp { router, pool } = spin_up().await;
    let run = "/api/governance/quality/00000000-0000-4000-8000-000000000000/run";

    let viewer = create_principal_with_permissions(&pool, "query:read,governance:read").await;
    let cookie = session_cookie_for_user(&pool, viewer).await;
    let refused = request_with_cookie(&router, "POST", run, &cookie).await;
    assert_eq!(
        refused.status(),
        StatusCode::FORBIDDEN,
        "a viewer may not run a rule by hand"
    );

    let admin = create_principal_with_permissions(&pool, "governance:write").await;
    let cookie = session_cookie_for_user(&pool, admin).await;
    let allowed = request_with_cookie(&router, "POST", run, &cookie).await;
    assert_eq!(
        allowed.status(),
        StatusCode::NOT_FOUND,
        "past the gate, the rule does not exist"
    );

    let anonymous = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(run)
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
}

/// `DATA-14` (F3): any login may read the schedules, and setting one needs
/// `governance:write`. A principal without it is refused (403) and nothing is
/// stored; one with it is past the gate (an empty body then answers 400).
#[tokio::test]
async fn quality_schedule_routes_are_gated_in_both_directions() {
    // PR #106 review R2 SHOULD-FIX 1: catalog-tenant caller
    let mut env = std::collections::HashMap::new();
    let catalog_tenant = "11111111-1111-4111-8111-000000000001";
    env.insert("CATALOG_TENANT_ID".to_owned(), catalog_tenant.to_owned());
    // A schedule's table must be there (`SEC-80`): ClickHouse has `silver.orders`
    // and no other table, so the reset of it reaches the handler's answer.
    let ch = wiremock::MockServer::start().await;
    // Every other lookup answers no columns; the table-specific answer below is
    // mounted at a higher priority and wins for `silver.orders`.
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::body_string_contains("system.columns"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [{"name": "name", "type": "String"}, {"name": "type", "type": "String"}],
                "data": [],
                "rows": 0,
            })),
        )
        .mount(&ch)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::body_string_contains(
            "database = 'silver'",
        ))
        .and(wiremock::matchers::body_string_contains("table = 'orders'"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [{"name": "name", "type": "String"}, {"name": "type", "type": "String"}],
                "data": [{"name": "id", "type": "String"}],
                "rows": 1,
            })),
        )
        .with_priority(1)
        .mount(&ch)
        .await;
    env.insert("CH_URL".to_owned(), ch.uri());
    let TestApp { router, pool } = common::spin_up_with_env(&env).await;

    let reader = create_principal_with_permissions(&pool, "catalog:read").await;
    let admin = create_principal_with_permissions(&pool, "governance:write").await;
    let tenant_uuid: Uuid = catalog_tenant.parse().unwrap();
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2), ($3, $2)")
        .bind(reader)
        .bind(tenant_uuid)
        .bind(admin)
        .execute(&pool)
        .await
        .expect("associate test users with catalog tenant");
    let set = "/api/governance/quality/schedules/silver.orders";

    let reader_cookie = session_cookie_for_user(&pool, reader).await;
    let listed = request_with_cookie(
        &router,
        "GET",
        "/api/governance/quality/schedules",
        &reader_cookie,
    )
    .await;
    // PR #106 review R3 SHOULD-FIX 15: strict positive assertion
    assert_eq!(
        listed.status(),
        StatusCode::OK,
        "any login may read schedules"
    );
    let refused = request_with_cookie(&router, "PUT", set, &reader_cookie).await;
    assert_eq!(
        refused.status(),
        StatusCode::FORBIDDEN,
        "catalog:read alone must NOT be enough to set a schedule"
    );
    // WEB-3 S3a-D3: resetting a schedule is the same write, both ways.
    let refused_reset = request_with_cookie(&router, "DELETE", set, &reader_cookie).await;
    assert_eq!(
        refused_reset.status(),
        StatusCode::FORBIDDEN,
        "catalog:read alone must NOT be enough to reset a schedule"
    );

    let admin_cookie = session_cookie_for_user(&pool, admin).await;
    let allowed = request_with_cookie(&router, "PUT", set, &admin_cookie).await;
    // PR #106 review R3 SHOULD-FIX 15: empty body answers 400
    assert_eq!(
        allowed.status(),
        StatusCode::BAD_REQUEST,
        "governance:write must be enough to reach set handler which answers 400 on empty body"
    );

    let allowed_reset = request_with_cookie(&router, "DELETE", set, &admin_cookie).await;
    assert_eq!(
        allowed_reset.status(),
        StatusCode::NO_CONTENT,
        "governance:write must be enough to reset a schedule"
    );

    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM quality_schedule")
        .fetch_one(&pool)
        .await
        .expect("count schedules");
    assert_eq!(stored, 0, "no empty-bodied request may store a schedule");
}

/// `DATA-14` (F5): any login may read a table's learning state; an anonymous
/// caller is refused.
#[tokio::test]
async fn the_learning_state_is_readable_by_any_login_and_not_anonymously() {
    // PR #106 review R2 SHOULD-FIX 1: catalog-tenant caller
    let mut env = std::collections::HashMap::new();
    let catalog_tenant = "11111111-1111-4111-8111-000000000001";
    env.insert("CATALOG_TENANT_ID".to_owned(), catalog_tenant.to_owned());
    let TestApp { router, pool } = common::spin_up_with_env(&env).await;

    let reader = create_principal_with_permissions(&pool, "catalog:read").await;
    let tenant_uuid: Uuid = catalog_tenant.parse().unwrap();
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
        .bind(reader)
        .bind(tenant_uuid)
        .execute(&pool)
        .await
        .expect("associate test user with catalog tenant");
    let cookie = session_cookie_for_user(&pool, reader).await;
    let path = "/api/governance/quality/learning/silver.orders";
    let read = request_with_cookie(&router, "GET", path, &cookie).await;
    // PR #106 review R2 SHOULD-FIX 1: restore strict positive assertion
    assert_eq!(read.status(), StatusCode::OK);
    let anonymous = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(path)
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
}

/// SEC-12: the two routes the embed work added are in `POLICY_TABLE` with the
/// policies the plan names, so the table-driven loops above walk them both
/// ways (a `dashboard:read`-only principal is refused on the withdrawal; the
/// frame answer is reachable with no credentials at all).
#[test]
fn the_sec12_embed_routes_are_registered_with_the_policies_the_plan_names() {
    let policy_of = |method: &str, path: &str| {
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == method && *p == path)
            .map(|(_, _, policy)| *policy)
    };
    assert_eq!(
        policy_of("POST", "/api/embed/frame"),
        Some(Policy::Public),
        "the frame answer is read by the console's proxy with only the embed token"
    );
    assert_eq!(
        policy_of("POST", "/api/dashboard/embed-revoke"),
        // BI-19 B2: "signed in" at the router, `manage` on the dashboard in the handler.
        Some(Policy::RequiresAuth),
        "withdrawing a token is a write"
    );
}

/// BI-16 part A (T8): the whole-result table export needs `dashboard:read` and
/// nothing more, and not the Query Studio permission. Asserted both ways: a
/// principal holding only `dashboard:read` gets past the gate, one holding only
/// `query:read` is refused.
#[tokio::test]
async fn the_table_export_needs_dashboard_read_and_not_query_read() {
    let TestApp { router, pool } = spin_up().await;
    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == "/api/dashboard/table-export")
            .map(|(_, _, policy)| *policy),
        // BI-19 part B1 (plan D8): "signed in" at the router, `dashboard:read`
        // or a rule in the handler (see `the_moved_dashboard_reads_are_refused_without_a_rule_and_pass_with_one`).
        Some(Policy::RequiresAuth)
    );
    let viewer = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let cookie = common::session_cookie_for_user(&pool, viewer).await;
    let resp = request_with_cookie(
        &router,
        "GET",
        "/api/dashboard/table-export?chart=x",
        &cookie,
    )
    .await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "a dashboard viewer must get past the gate, got {}",
        resp.status()
    );
    let analyst = common::create_principal_with_permissions(&pool, "query:read").await;
    let cookie = common::session_cookie_for_user(&pool, analyst).await;
    let resp = request_with_cookie(
        &router,
        "GET",
        "/api/dashboard/table-export?chart=x",
        &cookie,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// BI-1 (D6): the chart download needs `dashboard:read` and nothing more,
/// and not the Query Studio permission. Both ways, as for the table export.
#[tokio::test]
async fn the_chart_export_needs_dashboard_read_and_not_query_read() {
    let TestApp { router, pool } = spin_up().await;
    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == "/api/dashboard/chart-export")
            .map(|(_, _, policy)| *policy),
        // BI-19 part B1 (plan D8): "signed in" at the router, `dashboard:read`
        // or a rule in the handler (see `the_moved_dashboard_reads_are_refused_without_a_rule_and_pass_with_one`).
        Some(Policy::RequiresAuth)
    );
    let uri = "/api/dashboard/chart-export?chart=x&format=xlsx";
    let viewer = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let cookie = common::session_cookie_for_user(&pool, viewer).await;
    let resp = request_with_cookie(&router, "GET", uri, &cookie).await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "a dashboard viewer must get past the gate, got {}",
        resp.status()
    );
    let analyst = common::create_principal_with_permissions(&pool, "query:read").await;
    let cookie = common::session_cookie_for_user(&pool, analyst).await;
    let resp = request_with_cookie(&router, "GET", uri, &cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let resp = request_with_cookie(&router, "GET", uri, "").await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

/// BLD-2 (T4): the target-lag route needs `pipeline:write` and nothing less.
/// Asserted both ways: a principal holding `pipeline:write` gets past the gate,
/// one holding only `pipeline:read` is refused with 403.
#[tokio::test]
async fn the_target_lag_route_needs_pipeline_write_and_not_pipeline_read() {
    let TestApp { router, pool } = spin_up().await;
    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "PUT" && *p == "/api/pipelines/{id}/target-lag")
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresPermission("pipeline:write"))
    );
    let writer = common::create_principal_with_permissions(&pool, "pipeline:write").await;
    let cookie = common::session_cookie_for_user(&pool, writer).await;
    let resp = request_with_cookie(
        &router,
        "PUT",
        "/api/pipelines/00000000-0000-0000-0000-000000000001/target-lag",
        &cookie,
    )
    .await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "a pipeline writer must get past the gate, got {}",
        resp.status()
    );
    let reader = common::create_principal_with_permissions(&pool, "pipeline:read").await;
    let cookie = common::session_cookie_for_user(&pool, reader).await;
    let resp = request_with_cookie(
        &router,
        "PUT",
        "/api/pipelines/00000000-0000-0000-0000-000000000001/target-lag",
        &cookie,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// BI-7: the join suggestions need `dashboard:read` and nothing more. Asserted
/// both ways: a principal holding only `dashboard:read` gets past the gate, one
/// holding only `query:read` is refused.
#[tokio::test]
async fn the_join_suggestions_need_dashboard_read_and_not_query_read() {
    let TestApp { router, pool } = spin_up().await;
    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == "/api/dashboard/join-suggestions")
            .map(|(_, _, policy)| *policy),
        // BI-19 B2: "signed in" at the router, the entry check in the handler.
        Some(Policy::RequiresAuth)
    );
    let uri = "/api/dashboard/join-suggestions?left=a&right=b";
    let viewer = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let cookie = common::session_cookie_for_user(&pool, viewer).await;
    let resp = request_with_cookie(&router, "GET", uri, &cookie).await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "a dashboard viewer must get past the gate, got {}",
        resp.status()
    );
    let analyst = common::create_principal_with_permissions(&pool, "query:read").await;
    let cookie = common::session_cookie_for_user(&pool, analyst).await;
    let resp = request_with_cookie(&router, "GET", uri, &cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// BI-10: hierarchies are read with `dashboard:read` and defined, changed and
/// deleted with `dashboard:write`. Asserted both ways for every method: a
/// reader gets past the gate on `GET` and is refused on the writes, a writer
/// gets past on all four, and a principal with neither is refused on all four.
#[tokio::test]
async fn hierarchies_are_read_with_dashboard_read_and_defined_with_dashboard_write() {
    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/dashboard/hierarchies?mart=m&id=x";
    let reader = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let reader = common::session_cookie_for_user(&pool, reader).await;
    let writer = common::create_principal_with_permissions(&pool, "dashboard:write").await;
    let writer = common::session_cookie_for_user(&pool, writer).await;
    let neither = common::create_principal_with_permissions(&pool, "query:read").await;
    let neither = common::session_cookie_for_user(&pool, neither).await;
    for (method, needs) in [
        ("GET", "dashboard:read"),
        ("POST", "dashboard:write"),
        ("PUT", "dashboard:write"),
        ("DELETE", "dashboard:write"),
    ] {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == "/api/dashboard/hierarchies")
                .map(|(_, _, policy)| *policy),
            // BI-19 part B1: the read is "signed in" plus the handler's entry check.
            Some(if needs == "dashboard:read" {
                Policy::RequiresAuth
            } else {
                Policy::RequiresPermission(needs)
            }),
            "{method}"
        );
        let allowed = if needs == "dashboard:read" {
            &reader
        } else {
            &writer
        };
        let refused = if needs == "dashboard:read" {
            &neither
        } else {
            &reader
        };
        let resp = request_with_cookie(&router, method, uri, allowed).await;
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
            "{method}: the right principal must get past the gate, got {}",
            resp.status()
        );
        let resp = request_with_cookie(&router, method, uri, refused).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method}");
        let resp = request_with_cookie(&router, method, uri, &neither).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} (neither)");
    }
}

/// BI-18 part C, part 2: history, the trash, the personal space, favourites,
/// recent items and search. Going back, restoring and creating the personal
/// space edit dashboards and need `dashboard:write` (restoring needs the
/// permission that deletes); everything else is read with `dashboard:read`.
/// Asserted both ways for every route: the right principal gets past the gate,
/// a principal holding only the other permission is refused, and so is one
/// holding neither.
#[tokio::test]
async fn history_trash_personal_space_favourites_and_search_have_the_right_permissions() {
    let TestApp { router, pool } = spin_up().await;
    let reader = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let reader = common::session_cookie_for_user(&pool, reader).await;
    let writer = common::create_principal_with_permissions(&pool, "dashboard:write").await;
    let writer = common::session_cookie_for_user(&pool, writer).await;
    let neither = common::create_principal_with_permissions(&pool, "query:read").await;
    let neither = common::session_cookie_for_user(&pool, neither).await;
    for (method, path, needs) in [
        ("GET", "/api/dashboard/versions", "dashboard:read"),
        ("POST", "/api/dashboard/versions/revert", "dashboard:write"),
        ("GET", "/api/dashboard/trash", "dashboard:read"),
        ("POST", "/api/dashboard/trash/restore", "dashboard:write"),
        ("GET", "/api/dashboard/shortcuts", "dashboard:read"),
        ("PUT", "/api/dashboard/favourites", "dashboard:read"),
        ("POST", "/api/dashboard/recent", "dashboard:read"),
        ("GET", "/api/dashboard/search", "dashboard:read"),
        ("POST", "/api/dashboard/personal", "dashboard:write"),
    ] {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == path)
                .map(|(_, _, policy)| *policy),
            // BI-19 B1/B2: the reads and the writes on a dashboard are "signed in" plus
            // the handler's check; only the personal space keeps a permission.
            Some(
                if needs == "dashboard:read" || path != "/api/dashboard/personal" {
                    Policy::RequiresAuth
                } else {
                    Policy::RequiresPermission(needs)
                }
            ),
            "{method} {path}"
        );
        let (allowed, other) = if needs == "dashboard:read" {
            (&reader, &writer)
        } else {
            (&writer, &reader)
        };
        let resp = request_with_cookie(&router, method, path, allowed).await;
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
            "{method} {path}: the right principal must get past the gate, got {}",
            resp.status()
        );
        // `dashboard:write` and `dashboard:read` are separate grants: neither
        // implies the other, so the other one is refused too.
        let resp = request_with_cookie(&router, method, path, other).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "{method} {path} (other)"
        );
        let resp = request_with_cookie(&router, method, path, &neither).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "{method} {path} (neither)"
        );
    }
}

/// `BI-18` part D (T1 and T2, feature R2 and `BI-18D-AC8`): reading reports (and their PDF) is
/// "signed in" at the router and `dashboard:read` (or a rule) in the handler;
/// writing them needs `dashboard:write` at the router. Asserted both ways for
/// every route: the right principal gets past the gate, the one holding only
/// the other permission is refused, and so is one holding neither.
#[tokio::test]
async fn report_routes_need_dashboard_read_to_read_and_dashboard_write_to_write() {
    let TestApp { router, pool } = spin_up().await;
    let reader = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let reader = common::session_cookie_for_user(&pool, reader).await;
    let writer = common::create_principal_with_permissions(&pool, "dashboard:write").await;
    let writer = common::session_cookie_for_user(&pool, writer).await;
    let neither = common::create_principal_with_permissions(&pool, "query:read").await;
    let neither = common::session_cookie_for_user(&pool, neither).await;
    let id = Uuid::new_v4();
    for (method, pattern, uri, needs) in [
        (
            "GET",
            "/api/dashboard/reports",
            "/api/dashboard/reports".to_owned(),
            "dashboard:read",
        ),
        (
            "POST",
            "/api/dashboard/reports",
            "/api/dashboard/reports".to_owned(),
            "dashboard:write",
        ),
        (
            "GET",
            "/api/dashboard/reports/{id}",
            format!("/api/dashboard/reports/{id}"),
            "dashboard:read",
        ),
        (
            "PUT",
            "/api/dashboard/reports/{id}",
            format!("/api/dashboard/reports/{id}"),
            "dashboard:write",
        ),
        (
            "DELETE",
            "/api/dashboard/reports/{id}",
            format!("/api/dashboard/reports/{id}"),
            "dashboard:write",
        ),
        (
            "GET",
            "/api/dashboard/reports/{id}/pdf",
            format!("/api/dashboard/reports/{id}/pdf"),
            "dashboard:read",
        ),
    ] {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == pattern)
                .map(|(_, _, policy)| *policy),
            Some(if needs == "dashboard:read" {
                Policy::RequiresAuth
            } else {
                Policy::RequiresPermission(needs)
            }),
            "{method} {pattern}"
        );
        let (allowed, other) = if needs == "dashboard:read" {
            (&reader, &writer)
        } else {
            (&writer, &reader)
        };
        let resp = request_with_cookie(&router, method, &uri, allowed).await;
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
            "{method} {uri}: the right principal must get past the gate, got {}",
            resp.status()
        );
        let resp = request_with_cookie(&router, method, &uri, other).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "{method} {uri} (other)"
        );
        let resp = request_with_cookie(&router, method, &uri, &neither).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "{method} {uri} (neither)"
        );
    }
}

/// `BI-72` (D3): `GET /api/dashboard/frame-check` needs `dashboard:read`, both
/// ways. A reader gets past the gate (the handler's own 400 for an address
/// off the content sites is not a refusal by the gate); a writer without
/// `dashboard:read` and a principal with neither are refused with 403.
#[tokio::test]
async fn frame_check_needs_dashboard_read_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    let reader = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let reader = common::session_cookie_for_user(&pool, reader).await;
    let writer = common::create_principal_with_permissions(&pool, "dashboard:write").await;
    let writer = common::session_cookie_for_user(&pool, writer).await;
    let neither = common::create_principal_with_permissions(&pool, "query:read").await;
    let neither = common::session_cookie_for_user(&pool, neither).await;
    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == "/api/dashboard/frame-check")
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresPermission("dashboard:read"))
    );
    let uri = "/api/dashboard/frame-check?url=https://status.example/";
    let resp = request_with_cookie(&router, "GET", uri, &reader).await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "a reader must get past the gate, got {}",
        resp.status()
    );
    for (who, cookie) in [("writer", &writer), ("neither", &neither)] {
        let resp = request_with_cookie(&router, "GET", uri, cookie).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{who}");
    }
    let anonymous = router
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
}

/// `BI-18` part D (T3, feature T4 and `BI-18D-AC8`): every template route
/// needs `dashboard:write`. Both ways: a writer gets past the gate, a reader
/// with `dashboard:read` alone is refused with 403, and so is one with neither.
#[tokio::test]
async fn template_routes_need_dashboard_write_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    let reader = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let reader = common::session_cookie_for_user(&pool, reader).await;
    let writer = common::create_principal_with_permissions(&pool, "dashboard:write").await;
    let writer = common::session_cookie_for_user(&pool, writer).await;
    let neither = common::create_principal_with_permissions(&pool, "query:read").await;
    let neither = common::session_cookie_for_user(&pool, neither).await;
    let id = Uuid::new_v4();
    for (method, pattern, uri) in [
        (
            "GET",
            "/api/dashboard/templates",
            "/api/dashboard/templates".to_owned(),
        ),
        (
            "POST",
            "/api/dashboard/templates",
            "/api/dashboard/templates".to_owned(),
        ),
        (
            "DELETE",
            "/api/dashboard/templates/{id}",
            format!("/api/dashboard/templates/{id}"),
        ),
        (
            "POST",
            "/api/dashboard/templates/{id}/use",
            format!("/api/dashboard/templates/{id}/use"),
        ),
    ] {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == pattern)
                .map(|(_, _, policy)| *policy),
            Some(Policy::RequiresPermission("dashboard:write")),
            "{method} {pattern}"
        );
        let resp = request_with_cookie(&router, method, &uri, &writer).await;
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
            "{method} {uri}: a writer must get past the gate, got {}",
            resp.status()
        );
        for (who, cookie) in [("reader", &reader), ("neither", &neither)] {
            let resp = request_with_cookie(&router, method, &uri, cookie).await;
            assert_eq!(
                resp.status(),
                StatusCode::FORBIDDEN,
                "{method} {uri} ({who})"
            );
        }
    }
}

/// BI-19 part B1 (plan D8): the reads a person needs to see a dashboard are
/// `RequiresAuth` at the router and refuse in the handler. Asserted both ways
/// for every moved row: a principal with no `dashboard:read` and no rule is
/// refused with 403 (as before the floor moved), one holding only
/// `dashboard:write` is refused too (it was never a way to read), and one with
/// no permission at all but a rule on one dashboard gets past the guard (what
/// follows is the unreachable `ClickHouse` of this harness, never 401/403).
#[tokio::test]
async fn the_moved_dashboard_reads_are_refused_without_a_rule_and_pass_with_one() {
    let TestApp { router, pool } = spin_up().await;
    let moved: [(&str, &str); 21] = [
        ("GET", "/api/dashboard"),
        ("GET", "/api/dashboard/boards"),
        ("GET", "/api/dashboard/folders"),
        ("GET", "/api/dashboard/versions?board=b1"),
        ("GET", "/api/dashboard/shortcuts"),
        ("PUT", "/api/dashboard/favourites"),
        ("POST", "/api/dashboard/recent"),
        ("GET", "/api/dashboard/search?q=a"),
        // BI-19 B1 review R4: a rule alone must name a tile / a dashboard.
        ("GET", "/api/dashboard/records?mart=m&chart=x"),
        ("GET", "/api/dashboard/values?mart=m&column=c&board=b1"),
        ("GET", "/api/dashboard/export"),
        ("GET", "/api/dashboard/table-export?chart=x"),
        ("GET", "/api/dashboard/chart-export?chart=x&format=xlsx"),
        ("GET", "/api/dashboard/export/pdf?board=b1"),
        ("GET", "/api/dashboard/fields"),
        ("GET", "/api/dashboard/metrics"),
        ("GET", "/api/dashboard/segments"),
        ("GET", "/api/dashboard/params"),
        ("GET", "/api/dashboard/calc-fields?mart=m"),
        ("GET", "/api/dashboard/hierarchies?mart=m"),
        // BI-19 B1 review R9: the Trash dialog works for a rule-only person.
        ("GET", "/api/dashboard/trash"),
    ];
    let nothing = common::create_principal_with_permissions(&pool, "query:read").await;
    let writer = common::create_principal_with_permissions(&pool, "dashboard:write").await;
    let ruled = common::create_principal_with_permissions(&pool, "query:read").await;
    lakehouse_store::dashboard_access::replace_item(
        &pool,
        "board",
        "b1",
        &[lakehouse_store::dashboard_access::NewRule {
            user_id: Some(ruled),
            role_id: None,
            level: "view".to_owned(),
        }],
        false,
        None,
    )
    .await
    .expect("give the principal view on one dashboard");
    for (method, uri) in moved {
        let path = uri.split('?').next().unwrap_or(uri);
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == path)
                .map(|(_, _, policy)| *policy),
            Some(Policy::RequiresAuth),
            "{method} {path}"
        );
        let anonymous = request_with_cookie(&router, method, uri, "").await;
        assert_eq!(
            anonymous.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {uri}"
        );
        for who in [nothing, writer] {
            let cookie = common::session_cookie_for_user(&pool, who).await;
            let resp = request_with_cookie(&router, method, uri, &cookie).await;
            assert_eq!(
                resp.status(),
                StatusCode::FORBIDDEN,
                "{method} {uri}: no dashboard:read and no rule"
            );
        }
        let cookie = common::session_cookie_for_user(&pool, ruled).await;
        let resp = request_with_cookie(&router, method, uri, &cookie).await;
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
            "{method} {uri}: a rule must get past the guard, got {}",
            resp.status()
        );
    }
}

/// BI-19 part B2 (plan D8): the write routes of a dashboard are `RequiresAuth`
/// at the router and judge the caller's level in the handler. Both ways for
/// every moved row: no session is 401; no permission and no rule is 403;
/// `dashboard:read` alone (view) is 403 on every write; a rule giving `edit`
/// is past the guard on the edit rows and still 403 on the manage rows; a rule
/// giving `manage` is past on all (what follows is the harness's unreachable
/// `ClickHouse`, never 401 or 403).
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "the table of moved rows is the test; splitting it would hide a row from one of the four checks"
)]
async fn the_moved_dashboard_writes_need_edit_or_manage_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    // (method, uri, body, needs manage)
    let moved: [(&str, &str, &str, bool); 16] = [
        ("POST", "/api/dashboard/specs", r#"{"board":"b1"}"#, false),
        // BI-19 part D (plan D14): importing a dashboard file is creating one.
        (
            "POST",
            "/api/dashboard/import/preview",
            r#"{"file":{}}"#,
            false,
        ),
        ("POST", "/api/dashboard/import", r#"{"file":{}}"#, false),
        (
            "PUT",
            "/api/dashboard/specs",
            r#"{"id":"c1","board":"b1"}"#,
            false,
        ),
        ("DELETE", "/api/dashboard/specs?id=c1", "", false),
        ("POST", "/api/dashboard/boards", r#"{"name":"x"}"#, false),
        (
            "PUT",
            "/api/dashboard/boards",
            r#"{"id":"b1","name":"x"}"#,
            false,
        ),
        ("DELETE", "/api/dashboard/boards?id=b1", "", true),
        (
            "POST",
            "/api/dashboard/versions/revert",
            r#"{"board":"b1","version":1}"#,
            false,
        ),
        (
            "POST",
            "/api/dashboard/trash/restore",
            r#"{"kind":"chart","id":"c1"}"#,
            false,
        ),
        ("GET", "/api/dashboard/public-link?board=b1", "", true),
        (
            "PUT",
            "/api/dashboard/public-link",
            r#"{"board":"b1"}"#,
            true,
        ),
        ("DELETE", "/api/dashboard/public-link?board=b1", "", true),
        ("GET", "/api/dashboard/embed-info?board=b1", "", true),
        (
            "PUT",
            "/api/dashboard/embed-settings",
            r#"{"board":"b1","filterModes":{}}"#,
            true,
        ),
        (
            "POST",
            "/api/dashboard/embed-revoke",
            r#"{"board":"b1","token":"t"}"#,
            true,
        ),
    ];
    let nothing = common::create_principal_with_permissions(&pool, "query:read").await;
    let viewer = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let editor = common::create_principal_with_permissions(&pool, "query:read").await;
    let manager = common::create_principal_with_permissions(&pool, "query:read").await;
    for (who, level, board) in [(editor, "edit", "b1"), (manager, "manage", "b2")] {
        lakehouse_store::dashboard_access::replace_item(
            &pool,
            "board",
            board,
            &[lakehouse_store::dashboard_access::NewRule {
                user_id: Some(who),
                role_id: None,
                level: level.to_owned(),
            }],
            false,
            None,
        )
        .await
        .expect("give the principal a level on one dashboard");
    }
    for (method, uri, body, manage) in moved {
        let path = uri.split('?').next().unwrap_or(uri);
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == path)
                .map(|(_, _, policy)| *policy),
            Some(Policy::RequiresAuth),
            "{method} {path}"
        );
        let send = |cookie: String| {
            let router = router.clone();
            async move {
                request_with_cookie_and_body(
                    &router,
                    method,
                    uri,
                    &cookie,
                    body.as_bytes().to_vec(),
                )
                .await
                .status()
            }
        };
        assert_eq!(
            send(String::new()).await,
            StatusCode::UNAUTHORIZED,
            "{method} {uri}"
        );
        for who in [nothing, viewer] {
            let cookie = common::session_cookie_for_user(&pool, who).await;
            assert_eq!(
                send(cookie).await,
                StatusCode::FORBIDDEN,
                "{method} {uri}: no write level"
            );
        }
        let cookie = common::session_cookie_for_user(&pool, editor).await;
        let status = send(cookie).await;
        if manage {
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{method} {uri}: edit is not manage"
            );
        } else {
            assert!(
                status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN,
                "{method} {uri}: edit must get past the guard, got {status}"
            );
        }
        let cookie = common::session_cookie_for_user(&pool, manager).await;
        let status = send(cookie).await;
        assert!(
            status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN,
            "{method} {uri}: manage must get past the guard, got {status}"
        );
    }
}

/// BI-19 part B1 (plan D10): the permissions routes are `RequiresAuth` at the
/// router and "manage on the item" in the handler. Both ways: no session is
/// 401, no `dashboard:read` and no rule is 403, and a principal holding
/// `dashboard:read` + `dashboard:write` (manage on every unrestricted item) is
/// past the guard (what follows is the harness's unreachable `ClickHouse`).
#[tokio::test]
async fn the_access_routes_need_manage_on_the_item_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/dashboard/access?kind=board&id=b1";
    let manager =
        common::create_principal_with_permissions(&pool, "dashboard:read, dashboard:write").await;
    let nobody = common::create_principal_with_permissions(&pool, "query:read").await;
    for method in ["GET", "PUT"] {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == "/api/dashboard/access")
                .map(|(_, _, policy)| *policy),
            Some(Policy::RequiresAuth),
            "{method}"
        );
        let anonymous = request_with_cookie(&router, method, uri, "").await;
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED, "{method}");
        let cookie = common::session_cookie_for_user(&pool, nobody).await;
        let body = br#"{"kind":"board","id":"b1","rules":[],"restricted":false}"#.to_vec();
        let resp = request_with_cookie_and_body(&router, method, uri, &cookie, body.clone()).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} (nobody)");
        let cookie = common::session_cookie_for_user(&pool, manager).await;
        let resp = request_with_cookie_and_body(&router, method, uri, &cookie, body).await;
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
            "{method}: a manager must get past the guard, got {}",
            resp.status()
        );
    }
}

/// BI-11: parameters are read with `dashboard:read` and defined, changed and
/// deleted with `dashboard:write`. Asserted both ways for every method: a
/// reader gets past the gate on `GET` and is refused on the writes, a writer
/// gets past on all four, and a principal with neither is refused on all four.
#[tokio::test]
async fn parameters_are_read_with_dashboard_read_and_defined_with_dashboard_write() {
    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/dashboard/params?id=x";
    let reader = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let reader = common::session_cookie_for_user(&pool, reader).await;
    let writer = common::create_principal_with_permissions(&pool, "dashboard:write").await;
    let writer = common::session_cookie_for_user(&pool, writer).await;
    let neither = common::create_principal_with_permissions(&pool, "query:read").await;
    let neither = common::session_cookie_for_user(&pool, neither).await;
    for (method, needs) in [
        ("GET", "dashboard:read"),
        ("POST", "dashboard:write"),
        ("PUT", "dashboard:write"),
        ("DELETE", "dashboard:write"),
    ] {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == "/api/dashboard/params")
                .map(|(_, _, policy)| *policy),
            // BI-19 part B1: the read is "signed in" plus the handler's entry check.
            Some(if needs == "dashboard:read" {
                Policy::RequiresAuth
            } else {
                Policy::RequiresPermission(needs)
            }),
            "{method}"
        );
        let allowed = if needs == "dashboard:read" {
            &reader
        } else {
            &writer
        };
        let refused = if needs == "dashboard:read" {
            &neither
        } else {
            &reader
        };
        let resp = request_with_cookie(&router, method, uri, allowed).await;
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
            "{method}: the right principal must get past the gate, got {}",
            resp.status()
        );
        let resp = request_with_cookie(&router, method, uri, refused).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method}");
        let resp = request_with_cookie(&router, method, uri, &neither).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} (neither)");
    }
}

/// BI-1 (D3): the print view's data route is `Policy::Public` (the renderer has
/// no session) and the one such route that reads as a person, so it is pinned
/// by name; the table-driven loops above walk it with no credentials, and the
/// route's own tests (`render_data.rs`) show a session cookie changes nothing.
#[test]
fn the_render_data_route_is_public_and_token_authenticated() {
    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "POST" && *p == "/api/render/data")
            .map(|(_, _, policy)| *policy),
        Some(Policy::Public)
    );
}

/// BI-1 review fix (SHOULD-FIX) R8: the PDF route needs `dashboard:read` and
/// nothing more, and not the Query Studio permission; both ways, as for the
/// chart download.
#[tokio::test]
async fn the_pdf_export_needs_dashboard_read_and_not_query_read() {
    let TestApp { router, pool } = spin_up().await;
    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == "/api/dashboard/export/pdf")
            .map(|(_, _, policy)| *policy),
        // BI-19 part B1 (plan D8): "signed in" at the router, `dashboard:read`
        // or a rule in the handler (see `the_moved_dashboard_reads_are_refused_without_a_rule_and_pass_with_one`).
        Some(Policy::RequiresAuth)
    );
    let uri = "/api/dashboard/export/pdf?board=x";
    let viewer = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let cookie = common::session_cookie_for_user(&pool, viewer).await;
    let resp = request_with_cookie(&router, "GET", uri, &cookie).await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "a dashboard viewer must get past the gate, got {}",
        resp.status()
    );
    let analyst = common::create_principal_with_permissions(&pool, "query:read").await;
    let cookie = common::session_cookie_for_user(&pool, analyst).await;
    let resp = request_with_cookie(&router, "GET", uri, &cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let resp = request_with_cookie(&router, "GET", uri, "").await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

/// `RPT-1` (D7): every scheduled-report route needs `dashboard:read` and nothing
/// less or other, asserted both ways: no session is 401, a principal without it
/// is 403, a dashboard viewer gets past the gate (the handler's own owner and
/// download rules are in `report_routes.rs`).
#[tokio::test]
async fn the_report_routes_need_dashboard_read_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    let routes: Vec<(&str, &str)> = POLICY_TABLE
        .iter()
        .filter(|(_, p, _)| p.starts_with("/api/reports/"))
        .map(|(m, p, policy)| {
            // BI-19 B2 (D10, PR #250 CI): the picker is `RequiresAuth` at the
            // router because the People panel asks it with `roles=1` for a
            // caller who manages a dashboard by a rule alone; its handler still
            // asks `dashboard:read` and the download right for the report
            // picker, which the loop below proves (analyst 403, viewer past).
            let expected = if *p == "/api/reports/recipients" {
                Policy::RequiresAuth
            } else {
                Policy::RequiresPermission("dashboard:read")
            };
            assert_eq!(*policy, expected, "{m} {p}");
            (*m, *p)
        })
        .collect();
    assert_eq!(
        routes.len(),
        8,
        "the seven subscription routes and the picker"
    );
    let viewer = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let viewer_cookie = common::session_cookie_for_user(&pool, viewer).await;
    let analyst = common::create_principal_with_permissions(&pool, "query:read").await;
    let analyst_cookie = common::session_cookie_for_user(&pool, analyst).await;
    for (method, path) in routes {
        let uri = path.replace("{id}", "00000000-0000-0000-0000-000000000000");
        let none = request_with_cookie(&router, method, &uri, "").await;
        assert_eq!(none.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
        let refused = request_with_cookie(&router, method, &uri, &analyst_cookie).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{method} {uri}");
        let through = request_with_cookie(&router, method, &uri, &viewer_cookie).await;
        assert!(
            through.status() != StatusCode::UNAUTHORIZED
                && through.status() != StatusCode::FORBIDDEN,
            "{method} {uri} got {}",
            through.status()
        );
    }
}

/// BLD-14 D8: the page's chain read is asserted both ways.
#[tokio::test]
async fn reupload_chain_route_authorization_asserted_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/pipelines/pl-test/reupload-chain";

    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == "/api/pipelines/{id}/reupload-chain")
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresPermission("pipeline:read")),
    );

    let allowed = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let refused_user = common::create_principal_with_permissions(&pool, "query:read").await;
    let refused = common::session_cookie_for_user(&pool, refused_user).await;

    let resp = request_with_cookie(&router, "GET", uri, &refused).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let resp = request_with_cookie(&router, "GET", uri, "").await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let resp = request_with_cookie(&router, "GET", uri, &allowed).await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "allowed principal must get past the auth gate, got {}",
        resp.status()
    );
}

/// BLD-14 D8: the chain-step write is asserted both ways, as `lag-check` is.
#[tokio::test]
async fn chain_step_route_authorization_asserted_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/pipelines/runnable/pl-test/chain-step";

    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "POST" && *p == "/api/pipelines/runnable/{id}/chain-step")
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresPermission("pipeline:read")),
    );

    let allowed = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let refused_user = common::create_principal_with_permissions(&pool, "query:read").await;
    let refused = common::session_cookie_for_user(&pool, refused_user).await;

    let resp = request_with_cookie(&router, "POST", uri, &refused).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let resp = request_with_cookie(&router, "POST", uri, "").await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let resp = request_with_cookie(&router, "POST", uri, &allowed).await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "allowed principal must get past the auth gate, got {}",
        resp.status()
    );
}

/// BLD-2 review R1 BLOCKER 7: lag-check route authorization asserted both ways.
#[tokio::test]
async fn lag_check_route_authorization_asserted_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/pipelines/runnable/pl-test/lag-check";

    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "POST" && *p == "/api/pipelines/runnable/{id}/lag-check")
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresPermission("pipeline:read")),
    );

    // Platform admin has pipeline:read and passes the service_or_admin handler check
    let allowed = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let refused_user = common::create_principal_with_permissions(&pool, "query:read").await;
    let refused = common::session_cookie_for_user(&pool, refused_user).await;

    // A user with wrong permission gets 403
    let resp = request_with_cookie(&router, "POST", uri, &refused).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // No credentials gets 401
    let resp = request_with_cookie(&router, "POST", uri, "").await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Allowed principal gets past auth gate (not 401/403)
    let resp = request_with_cookie(&router, "POST", uri, &allowed).await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "allowed principal must get past auth gate, got {}",
        resp.status()
    );
}

/// `BI-19` part A (D4, D5): the three link-management routes are in
/// `POLICY_TABLE` as `dashboard:write` and the unlock route as public, and the
/// gate agrees both ways: no session is 401, `dashboard:read` alone is 403,
/// `dashboard:write` gets past, and a visitor with no session reaches the
/// public routes (the handler then says 404, never 401 or 403).
#[tokio::test]
async fn the_public_link_routes_are_gated_in_both_directions() {
    let TestApp { router, pool } = spin_up().await;
    let policy_of = |method: &str, path: &str| {
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == method && *p == path)
            .map(|(_, _, policy)| *policy)
    };
    let managed = [
        ("GET", "/api/dashboard/public-link?board=b_x"),
        ("PUT", "/api/dashboard/public-link"),
        ("DELETE", "/api/dashboard/public-link?board=b_x"),
    ];
    for (method, uri) in managed {
        let pattern = uri.split('?').next().unwrap();
        assert_eq!(
            policy_of(method, pattern),
            // BI-19 B2: "signed in" at the router, `manage` on the dashboard in the handler.
            Some(Policy::RequiresAuth),
            "{method} {pattern}"
        );
        let reader = create_principal_with_permissions(&pool, "dashboard:read").await;
        let cookie = session_cookie_for_user(&pool, reader).await;
        let resp = request_with_cookie(&router, method, uri, &cookie).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} read-only");
        let writer = create_principal_with_permissions(&pool, "dashboard:write").await;
        let cookie = session_cookie_for_user(&pool, writer).await;
        let resp = request_with_cookie(&router, method, uri, &cookie).await;
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
            "{method} writer got {}",
            resp.status()
        );
        let resp = request_with_cookie(&router, method, uri, "").await;
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{method} anonymous"
        );
    }
    assert_eq!(
        policy_of("POST", "/api/public/dashboard/{token}/unlock"),
        Some(Policy::Public)
    );
    for (method, uri) in [
        ("POST", "/api/public/dashboard/p_nothing/unlock"),
        ("GET", "/api/public/dashboard/p_nothing"),
    ] {
        let resp = request_with_cookie(&router, method, uri, "").await;
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
            "{method} {uri} anonymous got {}",
            resp.status()
        );
    }
}

/// `BI-19` part E (D15): the six comment routes are in `POLICY_TABLE` as
/// "signed in" (the level is the dashboard's, checked in the handler), and the
/// gate agrees both ways: no session is 401, a person with neither
/// `dashboard:read` nor a rule is 403, and `dashboard:read` gets past the gate
/// (the handler then answers for the dashboard, never 401 or 403).
#[tokio::test]
async fn the_comment_routes_are_gated_in_both_directions() {
    let TestApp { router, pool } = spin_up().await;
    let id = "00000000-0000-0000-0000-000000000001";
    let comment_routes = [
        (
            "GET",
            "/api/dashboard/comments",
            "/api/dashboard/comments?board=b_x",
        ),
        ("POST", "/api/dashboard/comments", "/api/dashboard/comments"),
        (
            "GET",
            "/api/dashboard/comments/people",
            "/api/dashboard/comments/people?board=b_x",
        ),
        (
            "POST",
            "/api/dashboard/comments/mentions/read",
            "/api/dashboard/comments/mentions/read",
        ),
        (
            "PUT",
            "/api/dashboard/comments/{id}",
            "/api/dashboard/comments/00000000-0000-0000-0000-000000000001",
        ),
        (
            "DELETE",
            "/api/dashboard/comments/{id}",
            "/api/dashboard/comments/00000000-0000-0000-0000-000000000001",
        ),
    ];
    let nothing = create_principal_with_permissions(&pool, "query:read").await;
    let reader = create_principal_with_permissions(&pool, "dashboard:read").await;
    for (method, pattern, uri) in comment_routes {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == pattern)
                .map(|(_, _, policy)| *policy),
            Some(Policy::RequiresAuth),
            "{method} {pattern}"
        );
        let body = format!("{{\"board\":\"b_x\",\"body\":\"hi\",\"id\":\"{id}\"}}");
        let send = |cookie: String| {
            let router = router.clone();
            let body = body.clone();
            async move {
                request_with_cookie_and_body(&router, method, uri, &cookie, body.into_bytes())
                    .await
                    .status()
            }
        };
        assert_eq!(
            send(String::new()).await,
            StatusCode::UNAUTHORIZED,
            "{method} {uri}"
        );
        let cookie = session_cookie_for_user(&pool, nothing).await;
        let status = send(cookie).await;
        // The mark-read route belongs to the caller alone, so it has no
        // dashboard to refuse on; every other route is refused for them.
        if pattern.ends_with("/mentions/read") {
            assert!(
                status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN,
                "{method} {uri}: {status}"
            );
        } else {
            assert!(
                status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND,
                "{method} {uri}: no access got {status}"
            );
        }
        let cookie = session_cookie_for_user(&pool, reader).await;
        let status = send(cookie).await;
        assert!(
            status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN,
            "{method} {uri}: reader got {status}"
        );
    }
}

/// `BI-26` (D5, D8): the values route is public (the signed token is the
/// credential: with no token it answers 400, never 401 or 403, and nothing is
/// read), and the settings route is `dashboard:write`: no session is 401,
/// `dashboard:read` alone is 403, `dashboard:write` gets past the gate.
#[tokio::test]
async fn the_embed_values_and_settings_routes_are_gated_in_both_directions() {
    let TestApp { router, pool } = spin_up().await;
    let policy_of = |method: &str, path: &str| {
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == method && *p == path)
            .map(|(_, _, policy)| *policy)
    };
    assert_eq!(policy_of("POST", "/api/embed/values"), Some(Policy::Public));
    let resp =
        request_with_cookie_and_body(&router, "POST", "/api/embed/values", "", b"{}".to_vec())
            .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let path = "/api/dashboard/embed-settings";
    assert_eq!(
        policy_of("PUT", path),
        // BI-19 B2: `manage` on the dashboard, in the handler.
        Some(Policy::RequiresAuth)
    );
    let body = br#"{"board":"b_x","filterModes":{}}"#.to_vec();
    let resp = request_with_cookie_and_body(&router, "PUT", path, "", body.clone()).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let reader = create_principal_with_permissions(&pool, "dashboard:read").await;
    let cookie = session_cookie_for_user(&pool, reader).await;
    let resp = request_with_cookie_and_body(&router, "PUT", path, &cookie, body.clone()).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let writer = create_principal_with_permissions(&pool, "dashboard:write").await;
    let cookie = session_cookie_for_user(&pool, writer).await;
    let resp = request_with_cookie_and_body(&router, "PUT", path, &cookie, body).await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "a writer got {}",
        resp.status()
    );
}

/// `ADM-2` (decision 5): the two branding routes are public, because the
/// sign-in page shows the name and the logo before any session exists. With no
/// session they answer, never 401 or 403, and the five routes that change
/// them are not public.
#[tokio::test]
async fn the_two_branding_routes_are_public_and_the_five_that_change_them_are_not() {
    let TestApp { router, .. } = spin_up().await;
    let policy_of = |method: &str, path: &str| {
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == method && *p == path)
            .map(|(_, _, policy)| *policy)
    };
    for (pattern, path) in [
        ("/api/branding", "/api/branding"),
        ("/api/branding/images/{kind}", "/api/branding/images/logo"),
    ] {
        assert_eq!(policy_of("GET", pattern), Some(Policy::Public), "{pattern}");
        let resp = request_with_cookie(&router, "GET", path, "").await;
        assert_ne!(resp.status(), StatusCode::UNAUTHORIZED, "{path}");
        assert_ne!(resp.status(), StatusCode::FORBIDDEN, "{path}");
    }
    for (method, pattern) in [
        ("GET", "/api/settings/general"),
        ("PUT", "/api/settings/general"),
        ("DELETE", "/api/settings/general"),
        ("PUT", "/api/settings/general/images/{kind}"),
        ("DELETE", "/api/settings/general/images/{kind}"),
    ] {
        assert_eq!(
            policy_of(method, pattern),
            Some(Policy::RequiresPermission("settings:write")),
            "{method} {pattern}"
        );
    }
    // With no session the five are refused at the gate.
    for (method, path) in [
        ("GET", "/api/settings/general"),
        ("PUT", "/api/settings/general/images/logo"),
        ("DELETE", "/api/settings/general"),
    ] {
        let resp = request_with_cookie(&router, method, path, "").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{method} {path}");
    }
}

/// BI-19 B1 review R2/R9: `POST /api/dashboard/specs/preview` is "signed in"
/// at the router. A drill goes through the resolved viewer (a rule is enough);
/// any other preview reads any table and needs `dashboard:read` in the handler.
#[tokio::test]
async fn the_spec_preview_lets_a_rule_drill_but_only_dashboard_read_preview_anything() {
    let TestApp { router, pool } = spin_up().await;
    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "POST" && *p == "/api/dashboard/specs/preview")
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresAuth)
    );
    let nothing = common::create_principal_with_permissions(&pool, "query:read").await;
    let ruled = common::create_principal_with_permissions(&pool, "query:read").await;
    lakehouse_store::dashboard_access::replace_item(
        &pool,
        "board",
        "b1",
        &[lakehouse_store::dashboard_access::NewRule {
            user_id: Some(ruled),
            role_id: None,
            level: "view".to_owned(),
        }],
        false,
        None,
    )
    .await
    .expect("give the principal view on one dashboard");
    let post = |cookie: String, body: &'static str| {
        let router = router.clone();
        async move {
            router
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/dashboard/specs/preview")
                        .header("cookie", cookie)
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        }
    };
    let drill = r#"{"drillOf":"c1","level":1}"#;
    let plain = r#"{"title":"t","kind":"bar","mart":"m"}"#;
    let nobody = common::session_cookie_for_user(&pool, nothing).await;
    let guest = common::session_cookie_for_user(&pool, ruled).await;
    // No permission and no rule: refused before anything is read.
    assert_eq!(post(nobody.clone(), drill).await, StatusCode::FORBIDDEN);
    assert_eq!(post(nobody, plain).await, StatusCode::FORBIDDEN);
    // A rule alone: the plain preview is refused, a drill gets past the guard.
    assert_eq!(post(guest.clone(), plain).await, StatusCode::FORBIDDEN);
    let status = post(guest, drill).await;
    assert!(
        status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN,
        "a drill must get past the guard, got {status}"
    );
}

// ── Query limits (BI-5) ─────────────────────────────────────────────────

/// `GET /api/settings/limits` is open to any login and `PUT` needs
/// `settings:write`, asserted both ways: a principal without it is refused
/// the write (403) and nothing is stored, one holding it alone is past the
/// gate (an empty body then answers 400, not 401/403), and a principal with
/// no permission at all may still read.
#[tokio::test]
async fn the_query_limits_routes_are_gated_in_both_directions() {
    let TestApp { router, pool } = common::spin_up().await;
    let plain = create_principal_with_permissions(&pool, "dashboard:read").await;
    let admin = create_principal_with_permissions(&pool, "settings:write").await;
    let plain_cookie = session_cookie_for_user(&pool, plain).await;
    let admin_cookie = session_cookie_for_user(&pool, admin).await;

    let read = request_with_cookie(&router, "GET", "/api/settings/limits", &plain_cookie).await;
    assert_eq!(read.status(), StatusCode::OK, "any login may read");
    let refused = request_with_cookie(&router, "PUT", "/api/settings/limits", &plain_cookie).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let reached = request_with_cookie(&router, "PUT", "/api/settings/limits", &admin_cookie).await;
    assert_eq!(
        reached.status(),
        StatusCode::BAD_REQUEST,
        "settings:write reaches the handler, which refuses the empty body"
    );
    let anonymous = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/settings/limits")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("router answers");
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
}

/// `POST /api/query/cancel` (Stop) is open to any login (it can only end the
/// caller's own run) and refuses an anonymous caller; a body that is not a
/// run id UUID never reaches the engine.
#[tokio::test]
async fn the_query_cancel_route_needs_a_login_and_a_uuid_run_id() {
    let TestApp { router, pool } = common::spin_up().await;
    let plain = create_zero_permission_principal(&pool).await;
    let cookie = session_cookie_for_user(&pool, plain).await;

    let anonymous = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/query/cancel")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"runId":"22222222-2222-4222-8222-222222222222"}"#,
                ))
                .expect("build request"),
        )
        .await
        .expect("router answers");
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

    let bad = request_with_cookie_and_body(
        &router,
        "POST",
        "/api/query/cancel",
        &cookie,
        br#"{"runId":"%"}"#.to_vec(),
    )
    .await;
    assert_eq!(
        bad.status(),
        StatusCode::BAD_REQUEST,
        "a login is enough to reach the handler"
    );
}

/// `PR #246 review BLOCKER 1`: the public link's and the embed's map
/// boundary routes are `Policy::Public`, because the token is the credential
/// there, exactly as it is for the board's data (`GET
/// /api/public/dashboard/{token}` and `POST /api/embed/data`).
///
/// The two table-driven loops above walk both entries by construction (a
/// `Policy::Public` entry is not refused by the gate, and the Platform Admin
/// is never refused on it); this names them, so a change of their
/// classification is caught here and not only in the table.
///
/// With no credentials at all the gate must let the request through to the
/// handler, which answers 404 (no such board) or 400 (no jwt) — never a 401,
/// which the console would turn into a redirect to the login page for a
/// viewer who has no account.
#[tokio::test]
async fn the_public_map_boundary_routes_are_not_refused_by_the_auth_gate() {
    let TestApp { router, .. } = spin_up().await;
    for (method, path) in [
        (
            "GET",
            "/api/public/dashboard/tok/maps/m_0123456789ab/geojson",
        ),
        ("POST", "/api/embed/maps/m_0123456789ab/geojson"),
        // BI-36: the print view's own route, behind the render token.
        ("POST", "/api/render/maps/m_0123456789ab/geojson"),
        // BI-42: the print view's image route, behind the render token.
        ("GET", "/api/render/image"),
    ] {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .expect("build request"),
            )
            .await
            .expect("router never fails a request outright");
        assert_ne!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {path}: a public route must not answer 401 with no credentials"
        );
        assert_ne!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "{method} {path}: a public route must not answer 403 with no credentials"
        );
    }
}

/// # DATA-5 / ADR 0016: the door for outside readers
///
/// The door (`/api/iceberg/*`) is gated by `iceberg:read`, a scope a
/// service identity holds (D1). This asserts both directions the plan
/// names: a caller WITHOUT the scope is refused with 403, and a service
/// identity WITH it is not refused by the auth gate.
///
/// What the door answers afterwards is not asserted here: with no
/// `OUTSIDE_S3_ENDPOINT` in `spin_up`, every door route answers 503
/// ("Outside reading is not set up: `OUTSIDE_S3_ENDPOINT` is not set.") —
/// which is a deployment answer, not an authorization one.
/// `tests/iceberg_door.rs` covers the rest.
#[tokio::test]
async fn the_door_needs_the_iceberg_read_scope_and_a_service_identity() {
    /// A service identity holding `scopes`, and a live bearer token for it.
    async fn service_identity_with_scopes(pool: &PgPool, scopes: &[&str]) -> String {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO service_identity (id, name, scopes, environment, expires_at) \
             VALUES ($1, $2, $3, 'production', now() + interval '1 day')",
        )
        .bind(id)
        .bind(format!("route-auth-tool-{id}"))
        .bind(scopes)
        .execute(pool)
        .await
        .expect("create the service identity");
        let token = lakehouse_auth::service_token::create_service_credential(pool, id)
            .await
            .expect("mint the service identity's credential");
        token.expose().to_owned()
    }

    async fn request_with_bearer(
        app: &axum::Router,
        method: &str,
        path: &str,
        token: &str,
    ) -> axum::http::Response<Body> {
        app.clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .expect("build request"),
            )
            .await
            .expect("router never fails a request outright")
    }

    let TestApp { router, pool } = spin_up().await;
    let with_scope = service_identity_with_scopes(&pool, &["iceberg:read"]).await;
    let without_scope = service_identity_with_scopes(&pool, &["catalog:read"]).await;

    for (method, path) in [
        ("GET", "/api/iceberg/v1/config"),
        ("GET", "/api/iceberg/v1/x/namespaces"),
        ("GET", "/api/iceberg/v1/x/namespaces/gold"),
        ("GET", "/api/iceberg/v1/x/namespaces/gold/tables"),
        ("GET", "/api/iceberg/v1/x/namespaces/gold/tables/orders"),
        (
            "GET",
            "/api/iceberg/v1/x/namespaces/gold/tables/orders/credentials",
        ),
        ("GET", "/api/iceberg/x"),
    ] {
        let resp = request_with_bearer(&router, method, path, &without_scope).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "{method} {path}: a service identity without the iceberg:read scope must be refused"
        );

        let resp = request_with_bearer(&router, method, path, &with_scope).await;
        assert!(
            !matches!(
                resp.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ),
            "{method} {path}: a service identity holding iceberg:read must pass the gate, got {}",
            resp.status()
        );
    }
}

/// `DATA-66` D7/D10: `POST /api/gold/export/{mart}/after-write` is the
/// authored pipeline's ask. `POLICY_TABLE` floors it at `RequiresAuth`
/// and the handler adds `check_export_token`, the export WRITE's pair:
/// no credentials is a 401, and the scheduler's own credential pair (the
/// seeded `gold-export-scheduler` identity plus the shared run token)
/// clears both and reaches the handler, whose honest answer for a mart
/// nobody switched on is `200 publishing_off`.
#[tokio::test]
async fn the_after_write_route_requires_credentials_and_accepts_the_scheduler_pair() {
    const TOKEN: &str = "data66-after-write-token";
    /// The tenant that owns the shared catalog — Meridian Group, the first
    /// tenant `0002_seed_identity.sql` seeds.
    const CATALOG_TENANT: &str = "11111111-1111-4111-8111-000000000001";
    let mut overrides = HashMap::new();
    overrides.insert("GOLD_EXPORT_RUN_TOKEN".to_owned(), TOKEN.to_owned());
    overrides.insert("CATALOG_TENANT_ID".to_owned(), CATALOG_TENANT.to_owned());
    let TestApp { router, pool } = spin_up_with_env(&overrides).await;
    crate::gold_export_auth::seed_gold_export_service_credential(&pool, TOKEN).await;

    let anonymous = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gold/export/mart_x/after-write")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");
    assert_eq!(
        anonymous.status(),
        StatusCode::UNAUTHORIZED,
        "no credential must not reach the handler"
    );

    let scheduler = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gold/export/mart_x/after-write")
                .header("authorization", format!("Bearer {TOKEN}"))
                .header("x-run-token", TOKEN)
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");
    let status = scheduler.status();
    assert!(
        !matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
        "the scheduler's own credential pair must clear both layers, got {status}"
    );
}

// `BI-40` T2 (`D1`, `D2`, `D6`): `POST /api/alerts/test` is a person's door, so
// it is `RequiresAuth` at the router and the handler decides who may run which
// rule. The `ClickHouse` below serves the two rule reads the guard makes: a
// plain threshold rule and a chart rule the Analyst owns.
mod alert_test_fixture {
    use serde_json::{Value, json};
    use uuid::Uuid;
    use wiremock::{Request as MockRequest, Respond, ResponseTemplate};

    /// The two rules this fixture's `ClickHouse` serves.
    pub struct TwoRules {
        pub owner: Uuid,
    }

    impl TwoRules {
        fn plain() -> Value {
            json!({
                "id": "al_plain", "name": "Visitors", "type": "alert", "mart": "mart_x",
                "measure": "visitors", "agg": "sum", "op": ">", "threshold": "100",
                "board": "", "channel": "email", "target": "someone@test.invalid",
                "enabled": "1", "created_at": "2026-11-02 00:00:00", "severity": "",
                "pipeline": "", "metric": "", "connector": "", "asset": "", "chart": "",
                "series": "", "condition": "", "owner_id": "", "filters_json": "[]",
            })
        }

        fn mine(owner: Uuid) -> Value {
            json!({
                "id": "al_chart", "name": "Visitors in Bali", "type": "alert", "mart": "",
                "measure": "", "agg": "sum", "op": ">", "threshold": "100", "board": "",
                "channel": "email", "target": "sari@meridian.example", "enabled": "1",
                "created_at": "2026-11-02 00:00:00", "severity": "", "pipeline": "",
                "metric": "", "connector": "", "asset": "", "chart": "c_kpi", "series": "",
                "condition": "above", "owner_id": owner.to_string(), "filters_json": "[]",
            })
        }
    }

    impl Respond for TwoRules {
        fn respond(&self, request: &MockRequest) -> ResponseTemplate {
            let sql = String::from_utf8_lossy(&request.body).into_owned();
            let data = if sql.contains("FROM console.alert_rule") {
                if sql.contains("id='al_plain'") {
                    vec![Self::plain()]
                } else if sql.contains("id='al_chart'") {
                    vec![Self::mine(self.owner)]
                } else {
                    Vec::new()
                }
            } else if sql.contains("system.columns") {
                vec![json!({ "table": "mart_x", "name": "visitors", "type": "Float64" })]
            } else if sql.contains("FROM serving.mart_x") {
                vec![json!({ "v": 0.0 })]
            } else {
                return ResponseTemplate::new(200).set_body_string("Ok.\n");
            };
            let n = data.len();
            ResponseTemplate::new(200).set_body_json(json!({ "meta": [], "data": data, "rows": n }))
        }
    }
}

/// A test app whose `ClickHouse` serves [`alert_test_fixture::TwoRules`].
///
/// The mock server is returned with the app: wiremock hands a dropped server
/// back to a shared pool and resets it, so a server dropped here could be
/// taken by another test while this app still dials its `CH_URL`. Bind it
/// to a named variable for the whole test.
async fn alert_test_app() -> (TestApp, wiremock::MockServer) {
    use std::collections::HashMap;

    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer};

    let sari = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM app_user WHERE email = 'sari@meridian.example'",
    )
    .fetch_one(&spin_up().await.pool)
    .await
    .expect("seeded sari@meridian.example");
    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(alert_test_fixture::TwoRules { owner: sari })
        .mount(&ch)
        .await;
    let env: HashMap<String, String> = HashMap::from([("CH_URL".to_owned(), ch.uri())]);
    (spin_up_with_env(&env).await, ch)
}

/// `BI-40` D2, both directions with real principals: no session is 401; the
/// seeded Analyst (no `alert:write`) is refused a mart rule with the
/// permission's own name and is let through on their own chart rule; a Data
/// Engineer, who holds `alert:write`, is not refused either.
#[tokio::test]
async fn testing_an_alert_is_signed_in_at_the_router_and_asks_for_alert_write() {
    use serde_json::json;

    let (TestApp { router, pool }, _ch) = alert_test_app().await;

    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "POST" && *p == "/api/alerts/test")
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresAuth)
    );

    let no_session = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/alerts/test?id=al_plain")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_session.status(), StatusCode::UNAUTHORIZED);

    let analyst = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;
    let engineer = session_cookie_for_seeded_user(&pool, "bayu@meridian.example").await;

    // A seeded Analyst has no `alert:write`, and a mart rule is nobody's chart
    // alert: refused with the permission's own name, never a 401.
    let denied =
        request_with_cookie(&router, "POST", "/api/alerts/test?id=al_plain", &analyst).await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(denied.into_body(), usize::MAX).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"], json!("permission_denied: alert:write"));

    // Their own chart alert is theirs to run (C3): not refused by the guard.
    let own = request_with_cookie(&router, "POST", "/api/alerts/test?id=al_chart", &analyst).await;
    assert!(
        !matches!(
            own.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ),
        "an Analyst's own chart rule must pass the guard, got {}",
        own.status()
    );

    // A Data Engineer holds `alert:write` and is not refused by the guard.
    let allowed =
        request_with_cookie(&router, "POST", "/api/alerts/test?id=al_plain", &engineer).await;
    assert!(
        !matches!(
            allowed.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ),
        "a holder of alert:write must pass the guard, got {}",
        allowed.status()
    );
}

/// `BI-40` D1 and D4 kept: the new door opens for a person and the scheduler's
/// door stays shut to one.
#[tokio::test]
async fn the_scheduler_run_door_stays_shut_to_a_person_when_the_test_door_is_open() {
    let (TestApp { router, pool }, _ch) = alert_test_app().await;
    let analyst = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;

    let scheduler = request_with_cookie(&router, "POST", "/api/alerts/run", &analyst).await;
    assert!(
        matches!(
            scheduler.status(),
            StatusCode::UNAUTHORIZED | StatusCode::SERVICE_UNAVAILABLE
        ),
        "POST /api/alerts/run must stay closed to a person, got {}",
        scheduler.status()
    );

    let tested =
        request_with_cookie(&router, "POST", "/api/alerts/test?id=al_chart", &analyst).await;
    assert!(
        !matches!(
            tested.status(),
            StatusCode::UNAUTHORIZED | StatusCode::SERVICE_UNAVAILABLE
        ),
        "POST /api/alerts/test is a person's door, got {}",
        tested.status()
    );
}

/// `BI-43` D1, both directions: `GET /api/alerts/mine` is signed in at the
/// router (no session is 401), and a Dashboard Viewer, who holds neither
/// `alert:read` nor `alert:write`, is not refused: the person's own alerts are
/// theirs to list. The same person is still refused `GET /api/alerts`.
#[tokio::test]
async fn listing_ones_own_chart_alerts_is_signed_in_at_the_router_and_needs_no_alert_permission() {
    let (TestApp { router, pool }, _ch) = alert_test_app().await;

    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == "/api/alerts/mine")
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresAuth)
    );

    let no_session = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/alerts/mine?chart=c_kpi")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_session.status(), StatusCode::UNAUTHORIZED);

    let viewer = create_principal_with_permissions(&pool, "dashboard:read").await;
    let cookie = session_cookie_for_user(&pool, viewer).await;
    let own = request_with_cookie(&router, "GET", "/api/alerts/mine?chart=c_kpi", &cookie).await;
    assert_eq!(own.status(), StatusCode::OK);
    let list = request_with_cookie(&router, "GET", "/api/alerts", &cookie).await;
    assert_eq!(list.status(), StatusCode::FORBIDDEN);
}

/// ADM-4 T1/T2: the four new identity write routes are in `POLICY_TABLE`
/// as `identity:write`, and the gate agrees both ways: no session is 401,
/// a principal without `identity:write` is 403, and one holding it gets
/// past the gate (what follows is the handler's own answer — 400 for the
/// concretized ids used here — never 401 or 403).
#[tokio::test]
async fn the_adm_4_identity_write_routes_are_gated_in_both_directions() {
    let TestApp { router, pool } = spin_up().await;
    for (method, path) in [
        ("PUT", "/api/identity/users/{id}/roles"),
        ("DELETE", "/api/identity/users/{id}/tenants/{tenant_id}"),
        ("POST", "/api/identity/users/{id}/deactivate"),
        ("POST", "/api/identity/users/{id}/reactivate"),
        ("PATCH", "/api/identity/users/{id}"),
    ] {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == path)
                .map(|(_, _, policy)| *policy),
            Some(Policy::RequiresPermission("identity:write")),
            "{method} {path}"
        );
        let concrete = concretize(path);
        let anonymous = request_with_cookie(&router, method, &concrete, "").await;
        assert_eq!(
            anonymous.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {path}"
        );
        let plain = create_principal_with_permissions(&pool, "query:read").await;
        let cookie = session_cookie_for_user(&pool, plain).await;
        let refused = request_with_cookie(&router, method, &concrete, &cookie).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{method} {path}");
        let writer = create_principal_with_permissions(&pool, "identity:write").await;
        let cookie = session_cookie_for_user(&pool, writer).await;
        let allowed = request_with_cookie(&router, method, &concrete, &cookie).await;
        assert!(
            !matches!(
                allowed.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ),
            "{method} {path}: a caller holding identity:write must get past the gate, got {}",
            allowed.status()
        );
    }
}

/// `WEB-3` S3a-D2: editing or removing a role needs `identity:write`, the
/// permission creating one needs, and the gate agrees both ways. A reader
/// is refused (403) and nothing changes; a writer gets the handler's own
/// answer — here the built-in refusal for the seeded `Analyst` role — never
/// 401 or 403, and the row stays.
#[tokio::test]
async fn role_edit_and_delete_are_gated_in_both_directions() {
    let TestApp { router, pool } = spin_up().await;
    // The seeded `Analyst` role (`0002_seed_identity.sql`).
    let built_in = "22222222-2222-4222-8222-000000000001";
    let url = format!("/api/identity/roles/{built_in}");

    let members_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM app_user_role WHERE role_id = $1")
            .bind(Uuid::parse_str(built_in).expect("a uuid"))
            .fetch_one(&pool)
            .await
            .expect("count the role's members");

    for (method, path) in [
        ("PUT", "/api/identity/roles/{id}"),
        ("DELETE", "/api/identity/roles/{id}"),
    ] {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == path)
                .map(|(_, _, policy)| *policy),
            Some(Policy::RequiresPermission("identity:write")),
            "{method} {path}"
        );
        let anonymous = request_with_cookie(&router, method, &url, "").await;
        assert_eq!(
            anonymous.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {path}"
        );
        let reader = create_principal_with_permissions(&pool, "identity:read").await;
        let cookie = session_cookie_for_user(&pool, reader).await;
        let refused = request_with_cookie(&router, method, &url, &cookie).await;
        assert_eq!(
            refused.status(),
            StatusCode::FORBIDDEN,
            "{method} {path}: identity:read alone must not change a role"
        );
    }

    assert_eq!(
        sqlx::query_as::<_, (String, String)>("SELECT name, permissions FROM role WHERE id = $1")
            .bind(Uuid::parse_str(built_in).expect("a uuid"))
            .fetch_one(&pool)
            .await
            .expect("read the role"),
        (
            "Analyst".to_owned(),
            // SEC-66: 0153 appends the two read grants to every working
            // built-in role; the refused caller must not rewrite any of it.
            "query:read, catalog:read, lineage:read,assistant:use,ops:read,alert:read,governance:read,gold:read,agent:read".to_owned()
        ),
        "a refused caller must not rewrite the role"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM app_user_role WHERE role_id = $1")
            .bind(Uuid::parse_str(built_in).expect("a uuid"))
            .fetch_one(&pool)
            .await
            .expect("count the role's members"),
        members_before,
        "a refused caller must not change who holds the role"
    );

    let writer = create_principal_with_permissions(&pool, "identity:write").await;
    let cookie = session_cookie_for_user(&pool, writer).await;
    let allowed = request_with_cookie(&router, "DELETE", &url, &cookie).await;
    assert_eq!(
        allowed.status(),
        StatusCode::CONFLICT,
        "identity:write reaches the delete handler, which refuses a built-in role"
    );
    let body = to_bytes(allowed.into_body(), usize::MAX)
        .await
        .expect("read body");
    let body: serde_json::Value = serde_json::from_slice(&body).expect("the body is JSON");
    assert_eq!(
        body["error"],
        serde_json::json!("A built-in role cannot be deleted.")
    );

    let blank =
        request_with_cookie_and_body(&router, "PUT", &url, &cookie, br#"{"name":"   "}"#.to_vec())
            .await;
    assert_eq!(
        blank.status(),
        StatusCode::BAD_REQUEST,
        "identity:write reaches the update handler, which refuses a blank name"
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT name FROM role WHERE id = $1")
            .bind(Uuid::parse_str(built_in).expect("a uuid"))
            .fetch_one(&pool)
            .await
            .expect("read the role"),
        "Analyst",
        "a refused update leaves the role alone"
    );
}

/// `WEB-8` D4: GET /api/identity/permissions requires identity:read both ways.
#[tokio::test]
async fn permissions_route_is_gated_in_both_directions() {
    let TestApp { router, pool } = spin_up().await;
    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == "/api/identity/permissions")
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresPermission("identity:read")),
    );
    let anonymous = request_with_cookie(&router, "GET", "/api/identity/permissions", "").await;
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

    let plain = create_principal_with_permissions(&pool, "query:read").await;
    let cookie = session_cookie_for_user(&pool, plain).await;
    let refused = request_with_cookie(&router, "GET", "/api/identity/permissions", &cookie).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);

    let reader = create_principal_with_permissions(&pool, "identity:read").await;
    let cookie = session_cookie_for_user(&pool, reader).await;
    let allowed = request_with_cookie(&router, "GET", "/api/identity/permissions", &cookie).await;
    assert_eq!(allowed.status(), StatusCode::OK);
}

/// `GOV-11` (`DEC-20`; QA `LH-DATA-15-03` F2): the table's page takes
/// `catalog:read`, or a `query:read` grant made from exactly that asset. On
/// its own, `query:read` is not enough — a role permission is not a grant on
/// a table — and neither is no session at all.
#[tokio::test]
async fn the_asset_page_route_is_gated_in_both_directions() {
    let TestApp { router, pool } = spin_up().await;
    let asset = "/api/catalog/silver.orders";

    let reader = create_principal_with_permissions(&pool, "catalog:read").await;
    let cookie = session_cookie_for_user(&pool, reader).await;
    let allowed = request_with_cookie(&router, "GET", asset, &cookie).await;
    assert_ne!(allowed.status(), StatusCode::UNAUTHORIZED);
    assert_ne!(allowed.status(), StatusCode::FORBIDDEN);

    let nobody = create_zero_permission_principal(&pool).await;
    let cookie = session_cookie_for_user(&pool, nobody).await;
    let refused = request_with_cookie(&router, "GET", asset, &cookie).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);

    let querier = create_principal_with_permissions(&pool, "query:read").await;
    let cookie = session_cookie_for_user(&pool, querier).await;
    let refused = request_with_cookie(&router, "GET", asset, &cookie).await;
    assert_eq!(
        refused.status(),
        StatusCode::FORBIDDEN,
        "query:read without a grant on the table is not enough"
    );
    let bytes = to_bytes(refused.into_body(), usize::MAX)
        .await
        .expect("read body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("parse json");
    assert_eq!(
        body["error"],
        serde_json::json!("permission_denied: catalog:read")
    );

    let anonymous = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(asset)
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
}

/// ADM-13 (D10.2), ADM-13 review round 1, B3:
/// `GET /api/notifications` is `RequiresAuth`, but a `dashboard:read`-only principal
/// gets empty `openAlerts` and `pendingApprovals` without error.
#[tokio::test]
async fn notifications_returns_empty_alerts_and_approvals_for_dashboard_read_principal() {
    let TestApp { router, pool } = spin_up().await;
    let viewer = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let cookie = session_cookie_for_user(&pool, viewer).await;

    let resp = request_with_cookie(&router, "GET", "/api/notifications", &cookie).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("parse json");
    assert_eq!(body["supported"], serde_json::json!(true));
    assert_eq!(body["openAlerts"], serde_json::json!([]));
    assert_eq!(body["pendingApprovals"], serde_json::json!([]));
}

/// ADM-13 (D10.3), ADM-13 review round 1, B3:
/// `GET /api/overview/alerts` requires alert:read or alert:write; a dashboard:read-only
/// principal gets 403, and an alert:read principal gets past the gate.
#[tokio::test]
async fn overview_alerts_refuses_dashboard_read_principal() {
    let TestApp { router, pool } = spin_up().await;
    let viewer = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let cookie = session_cookie_for_user(&pool, viewer).await;

    let resp = request_with_cookie(&router, "GET", "/api/overview/alerts", &cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let reader = common::create_principal_with_permissions(&pool, "alert:read").await;
    let cookie = session_cookie_for_user(&pool, reader).await;
    let allowed = request_with_cookie(&router, "GET", "/api/overview/alerts", &cookie).await;
    assert_ne!(allowed.status(), StatusCode::FORBIDDEN);
    assert_ne!(allowed.status(), StatusCode::UNAUTHORIZED);
}

/// SEC-67: the three overview alert state-change routes are `alert:write`
/// writes, while the list above stays readable with `alert:read` alone. Pin
/// the table rows and both sides of the gate on each route: no session is
/// 401, an `alert:read`-only principal is 403, and an `alert:write` principal
/// gets past the gate (the handler then returns 404 for the unknown id).
#[tokio::test]
async fn overview_alert_state_change_routes_require_alert_write() {
    let TestApp { router, pool } = spin_up().await;

    for (pattern, action) in [
        ("/api/overview/alerts/{id}/acknowledge", "acknowledge"),
        ("/api/overview/alerts/{id}/resolve", "resolve"),
        ("/api/overview/alerts/{id}/silence", "silence"),
    ] {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == "POST" && *p == pattern)
                .map(|(_, _, policy)| *policy),
            Some(Policy::RequiresPermission("alert:write")),
            "POST {pattern}"
        );

        let path = format!("/api/overview/alerts/sec67-unknown-id/{action}");

        // No session -> 401.
        let anonymous = request_with_cookie(&router, "POST", &path, "").await;
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED, "{path}");

        // `alert:read` may see the list but not change it -> 403.
        let reader = create_principal_with_permissions(&pool, "alert:read").await;
        let reader_cookie = session_cookie_for_user(&pool, reader).await;
        let denied = request_with_cookie(&router, "POST", &path, &reader_cookie).await;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN, "{path}");

        // `alert:write` gets past auth/authz. Silence needs a JSON body; the
        // unknown alert id then makes the handler answer 404.
        let writer = create_principal_with_permissions(&pool, "alert:write").await;
        let writer_cookie = session_cookie_for_user(&pool, writer).await;
        let allowed = if action == "silence" {
            request_with_cookie_and_body(
                &router,
                "POST",
                &path,
                &writer_cookie,
                br#"{"untilMinutes":60}"#.to_vec(),
            )
            .await
        } else {
            request_with_cookie(&router, "POST", &path, &writer_cookie).await
        };
        let status = allowed.status();
        assert!(
            status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN,
            "{path}: an alert:write principal must get past the gate, got {status}"
        );
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{path}: the handler returns 404 for an unknown alert id"
        );
    }
}

/// BLD-1 part 1 / D8: the run route that replaced `.../enforce` is in
/// `POLICY_TABLE` as `pipeline:read`, the old path is gone from the table, and
/// the gate answers both ways: no session is 401, `query:read` alone is 403,
/// and `pipeline:read` gets past authentication (the handler then refuses a
/// caller who is neither a service identity nor a Platform Admin).
#[tokio::test]
async fn the_pipeline_compile_route_authorization_is_asserted_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/pipelines/runnable/pl-test/compile";

    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "POST" && *p == "/api/pipelines/runnable/{id}/compile")
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresPermission("pipeline:read")),
    );
    assert!(
        !POLICY_TABLE
            .iter()
            .any(|(_, path, _)| *path == "/api/pipelines/runnable/{id}/enforce"),
        "the enforce route is gone in BLD-1 part 1 (D8); `tests/route_walk.rs` \
         would otherwise still find it registered"
    );

    // The handler refuses anyone who is neither a service identity nor a
    // Platform Admin (D8's caller rule), so the principal that gets past the
    // permission floor is the seeded admin; the floor itself is what the two
    // refusals above this line prove.
    let reader_cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let refused_user = common::create_principal_with_permissions(&pool, "query:read").await;
    let refused = common::session_cookie_for_user(&pool, refused_user).await;

    let none = request_with_cookie(&router, "POST", uri, "").await;
    assert_eq!(none.status(), StatusCode::UNAUTHORIZED);
    let denied = request_with_cookie(&router, "POST", uri, &refused).await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let through = request_with_cookie(&router, "POST", uri, &reader_cookie).await;
    assert!(
        through.status() != StatusCode::UNAUTHORIZED && through.status() != StatusCode::FORBIDDEN,
        "a Platform Admin must get past the gate, got {}",
        through.status()
    );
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

/// BLD-1 part 1 / D16: the pipeline preview is in `POLICY_TABLE` as
/// `pipeline:write`, and the gate answers both ways: no session is 401,
/// `query:read` alone is 403, and a `pipeline:write` holder gets past
/// authentication (the handler then refuses the empty body it was sent with a
/// 400, which is not an authorization answer).
#[tokio::test]
async fn the_pipeline_preview_route_authorization_is_asserted_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/pipelines/preview";

    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "POST" && *p == "/api/pipelines/preview")
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresPermission("pipeline:write")),
    );

    let reader = create_principal_with_permissions(&pool, "query:read").await;
    let refused = session_cookie_for_user(&pool, reader).await;
    let writer = create_principal_with_permissions(&pool, "pipeline:write").await;
    let allowed = session_cookie_for_user(&pool, writer).await;

    let none = request_with_cookie(&router, "POST", uri, "").await;
    assert_eq!(none.status(), StatusCode::UNAUTHORIZED);
    let denied = request_with_cookie(&router, "POST", uri, &refused).await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let through = request_with_cookie(&router, "POST", uri, &allowed).await;
    assert!(
        through.status() != StatusCode::UNAUTHORIZED && through.status() != StatusCode::FORBIDDEN,
        "a pipeline:write holder must get past the gate, got {}",
        through.status()
    );
}

/// BLD-16 / J6: the step-SQL route is in `POLICY_TABLE` as `pipeline:write`,
/// and the gate answers both ways: no session is 401, `query:read` alone is
/// 403, and a `pipeline:write` holder gets past authentication (the handler
/// then refuses the empty body it was sent with a 400, which is not an
/// authorization answer).
#[tokio::test]
async fn the_pipeline_step_sql_route_authorization_is_asserted_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/pipelines/step-sql";

    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "POST" && *p == "/api/pipelines/step-sql")
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresPermission("pipeline:write")),
    );

    let reader = create_principal_with_permissions(&pool, "query:read").await;
    let refused = session_cookie_for_user(&pool, reader).await;
    let writer = create_principal_with_permissions(&pool, "pipeline:write").await;
    let allowed = session_cookie_for_user(&pool, writer).await;

    let none = request_with_cookie(&router, "POST", uri, "").await;
    assert_eq!(none.status(), StatusCode::UNAUTHORIZED);
    let denied = request_with_cookie(&router, "POST", uri, &refused).await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let through = request_with_cookie(&router, "POST", uri, &allowed).await;
    assert!(
        through.status() != StatusCode::UNAUTHORIZED && through.status() != StatusCode::FORBIDDEN,
        "a pipeline:write holder must get past the gate, got {}",
        through.status()
    );
}

/// WEB-4 (regression): the routes the audit found no caller for are gone;
/// the three employee routes and the run detail that DO have live callers
/// are still mounted. With no credentials the gate answers 401 for a
/// registered route, while the router's fallback — set after the gate —
/// answers 404 for a path with no route at all. That difference is the
/// clean "is it mounted?" probe this test asserts.
#[tokio::test]
async fn web4_retired_paths_are_not_registered_and_kept_paths_are() {
    // A real harness: with no Postgres the auth extractor itself is
    // unavailable (503), which would mask the 401-vs-404 probe below.
    let TestApp { router, pool: _ } = spin_up().await;

    for (method, path) in [
        ("GET", "/api/agents/workflows"),
        ("POST", "/api/agents/workflows"),
        ("POST", "/api/agents/employees/emp-x/suspend"),
        ("POST", "/api/agents/employees/emp-x/resume"),
        ("POST", "/api/agents/employees/emp-x/revoke"),
        ("GET", "/api/agents/runs"),
    ] {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{method} {path}");
    }

    // `POST /api/agents/employees` is a method gone from a path that is
    // still registered for GET (Dagster's schedule factory reads it), so
    // axum correctly answers 405 — not the 404 an unregistered path gets.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agents/employees")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);

    // These have live consumers: Dagster's schedule factory and job
    // (list + run), the retained run-detail page (detail + run), approvals
    // (run detail), and the assistant's `list_workloads` (`ops/workloads`).
    for (method, path) in [
        ("GET", "/api/agents/employees"),
        ("GET", "/api/agents/employees/emp-x"),
        ("POST", "/api/agents/employees/emp-x/run"),
        ("GET", "/api/agents/runs/run-x"),
        ("GET", "/api/agents/approvals"),
        ("GET", "/api/ops/workloads"),
        ("GET", "/api/ops/services"),
    ] {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{method} {path}");
    }
}

/// WEB-4: `/api/ops/observability` still matches the `{kind}` dispatcher
/// that serves `workloads`/`services`, so it needs a signed-in caller to
/// reach the handler. There it is 404, distinct from a never-known kind's
/// 400 (which the parity corpus pins).
#[tokio::test]
async fn web4_retired_observability_kind_answers_404_to_a_signed_in_caller() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;

    let retired = request_with_cookie(&router, "GET", "/api/ops/observability", &cookie).await;
    assert_eq!(retired.status(), StatusCode::NOT_FOUND);

    let unknown = request_with_cookie(&router, "GET", "/api/ops/bogus-kind", &cookie).await;
    assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);
}

/// SEC-76 decision 3: `PUT /api/agents/employees/{id}/tenant` needs
/// `agent:manage`, and both directions are named here with real principals.
/// A seeded Analyst (no `agent:manage`) is refused with 403. Platform Admin
/// is not refused by the auth gate; the handler then answers 404 for the
/// unknown agent this request names, which is the handler's business.
#[tokio::test]
async fn the_agent_tenant_route_is_refused_without_agent_manage_and_admitted_with_it() {
    let TestApp { router, pool } = spin_up().await;
    let analyst = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;
    let admin = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let body = br#"{"tenantId":"11111111-1111-4111-8111-000000000002"}"#.to_vec();

    let refused = request_with_cookie_and_body(
        &router,
        "PUT",
        "/api/agents/employees/emp-x/tenant",
        &analyst,
        body.clone(),
    )
    .await;
    assert_eq!(
        refused.status(),
        StatusCode::FORBIDDEN,
        "a seeded Analyst must be denied agent:manage"
    );

    let admitted = request_with_cookie_and_body(
        &router,
        "PUT",
        "/api/agents/employees/emp-x/tenant",
        &admin,
        body,
    )
    .await;
    assert_ne!(admitted.status(), StatusCode::FORBIDDEN);
    assert_ne!(admitted.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(admitted.status(), StatusCode::NOT_FOUND);
}
