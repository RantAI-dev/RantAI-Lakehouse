use super::{
    Body, POLICY_TABLE, Policy, Request, ServiceExt, StatusCode, TestApp,
    create_principal_with_permissions, create_zero_permission_principal, request_with_cookie,
    request_with_cookie_and_body, session_cookie_for_seeded_user, session_cookie_for_user, spin_up,
    to_bytes,
};
use crate::common;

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
