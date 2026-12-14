use super::{
    Body, Request, ServiceExt, StatusCode, TestApp, create_principal_with_permissions,
    create_zero_permission_principal, request_with_cookie, session_cookie_for_seeded_user,
    session_cookie_for_user, spin_up, to_bytes,
};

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

/// `SRC-55`: restarting a failed capture is a person's (`connector:manage`), both ways. The
/// right principal passes the permission gate (what it is answered after that, by the tenant
/// gate for a user in no tenant, is not this test's claim); an `ingest:read`-only principal is
/// refused by the permission gate.
#[tokio::test]
async fn restarting_a_capture_needs_connector_manage() {
    let TestApp { router, pool } = spin_up().await;
    let manage = create_principal_with_permissions(&pool, "connector:manage").await;
    let ingest = create_principal_with_permissions(&pool, "ingest:read").await;
    let path = "/api/connectors/conn-pg-lakehouse/change-capture/restart";

    let cookie = session_cookie_for_user(&pool, manage).await;
    let resp = request_with_cookie(&router, "POST", path, &cookie).await;
    assert_ne!(resp.status(), StatusCode::FORBIDDEN, "{path}");
    assert_ne!(resp.status(), StatusCode::UNAUTHORIZED, "{path}");

    let cookie = session_cookie_for_user(&pool, ingest).await;
    let resp = request_with_cookie(&router, "POST", path, &cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path}");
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
