use super::{
    Body, Request, ServiceExt, StatusCode, TestApp, request_with_cookie_and_body,
    session_cookie_for_seeded_user, spin_up,
};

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
