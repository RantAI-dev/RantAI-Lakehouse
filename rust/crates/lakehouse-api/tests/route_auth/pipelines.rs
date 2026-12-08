use axum::body::Body;
use axum::http::Request;
use lakehouse_auth::Secret;
use tower::ServiceExt;

use super::{
    POLICY_TABLE, Policy, StatusCode, TestApp, create_principal_with_permissions,
    request_with_cookie, request_with_cookie_and_body, session_cookie_for_seeded_user,
    session_cookie_for_user, spin_up,
};
use crate::common;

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

/// BLD-24 D4a (`LH-BLD-1-12`): batch `lag-checks` route authorization asserted
/// both ways — `POLICY_TABLE` carries `pipeline:read`, unauthenticated gets
/// 401, wrong permission / non-orchestrator human gets 403, and both a
/// Platform Admin and a valid orchestrator service token pass the gate.
#[tokio::test]
async fn lag_checks_batch_route_authorization_asserted_both_ways() {
    use axum::body::Body;
    use axum::http::Request;
    use lakehouse_auth::Secret;
    use tower::ServiceExt;

    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/pipelines/runnable/lag-checks";

    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "POST" && *p == "/api/pipelines/runnable/lag-checks")
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresPermission("pipeline:read")),
    );

    let allowed = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let wrong_perm_user = common::create_principal_with_permissions(&pool, "query:read").await;
    let wrong_perm = common::session_cookie_for_user(&pool, wrong_perm_user).await;
    let human_reader = common::create_principal_with_permissions(&pool, "pipeline:read").await;
    let human_reader_cookie = common::session_cookie_for_user(&pool, human_reader).await;

    // 1. No credentials -> 401.
    let resp = request_with_cookie(&router, "POST", uri, "").await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 2. Wrong bearer token -> 401.
    let bad_bearer = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("authorization", "Bearer not-a-real-orchestrator-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_bearer.status(), StatusCode::UNAUTHORIZED);

    // 3. Wrong permission -> 403.
    let resp = request_with_cookie(&router, "POST", uri, &wrong_perm).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // 4. Human with pipeline:read (not orchestrator, not Platform Admin) -> 403.
    let resp = request_with_cookie(&router, "POST", uri, &human_reader_cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // 5. Platform Admin gets past auth gate (not 401/403).
    let resp = request_with_cookie(&router, "POST", uri, &allowed).await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "Platform Admin must get past auth gate, got {}",
        resp.status()
    );

    // 6. Valid orchestrator service token gets past auth gate (not 401/403).
    let token = format!("orc-batch-{}", uuid::Uuid::new_v4().simple());
    let identity = lakehouse_store::identity::create_service_identity(
        &pool,
        &lakehouse_store::identity::CreateServiceIdentityInput {
            name: format!("lag-checks-auth-{}", uuid::Uuid::new_v4().simple()),
            scopes: vec!["pipeline:read".to_owned()],
            environment: "test".to_owned(),
        },
    )
    .await
    .unwrap();
    lakehouse_auth::service_token::ensure_service_credential(
        &pool,
        identity.id.parse().unwrap(),
        &Secret::new(token.clone()),
    )
    .await
    .unwrap();
    let ok_bearer = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        ok_bearer.status() != StatusCode::UNAUTHORIZED
            && ok_bearer.status() != StatusCode::FORBIDDEN,
        "valid orchestrator service token must get past auth gate, got {}",
        ok_bearer.status()
    );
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

/// BLD-17 D5: the publish-check route is in `POLICY_TABLE` as
/// `pipeline:read`, and the gate answers both ways: no session is 401,
/// `query:read` alone is 403, and a Platform Admin gets past authentication
/// (the handler then refuses the empty body it was sent with a 400, which is
/// not an authorization answer).
#[tokio::test]
async fn the_publish_check_route_authorization_is_asserted_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/pipelines/runnable/pl-test/publish-check";

    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "POST" && *p == "/api/pipelines/runnable/{id}/publish-check")
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresPermission("pipeline:read")),
    );

    let admin_cookie = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;
    let refused_user = common::create_principal_with_permissions(&pool, "query:read").await;
    let refused = common::session_cookie_for_user(&pool, refused_user).await;

    let none = request_with_cookie(&router, "POST", uri, "").await;
    assert_eq!(none.status(), StatusCode::UNAUTHORIZED);
    let denied = request_with_cookie(&router, "POST", uri, &refused).await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let through = request_with_cookie(&router, "POST", uri, &admin_cookie).await;
    assert!(
        through.status() != StatusCode::UNAUTHORIZED && through.status() != StatusCode::FORBIDDEN,
        "a Platform Admin must get past the gate, got {}",
        through.status()
    );
}

/// `BLD-25` (QA `LH-BLD-1-12` & `LH-BLD-2-03`): `/api/pipelines/{id}/target-lag`
/// only registers `PUT`, so `GET` and `DELETE` must answer `405 Method Not Allowed`
/// (never `500`), and `PUT` must reject unknown or missing JSON fields with `400`
/// without mutating the stored target lag.
#[tokio::test]
async fn target_lag_route_rejects_disallowed_methods_with_405_and_unknown_put_fields_with_400() {
    let TestApp { router, pool } = spin_up().await;
    let pl = lakehouse_store::pipelines::create_pipeline(
        &pool,
        &lakehouse_store::pipelines::CreatePipelineInput {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            inputs: Vec::new(),
            steps: Vec::new(),
            name: "pl-target-lag-hygiene".to_owned(),
            kind: "batch".to_owned(),
            source_zone: "bronze".to_owned(),
            source_table: "orders".to_owned(),
            incremental_column: None,
            transforms: Vec::new(),
            fbic_enabled: false,
            target_zone: "silver".to_owned(),
            target_table: "orders_clean".to_owned(),
            schedule: "manual".to_owned(),
            owner: None,
            description: None,
            max_retries: None,
            tenant_id: Some("11111111-1111-4111-8111-000000000001".parse().unwrap()),
            depends_on: Vec::new(),
            connector_id: None,
            id: Some("pl-target-lag-hygiene".to_owned()),
            target_lag: Some(lakehouse_store::pipelines::TargetLag::Lag { minutes: 15 }),
            run_as: None,
        },
        None,
    )
    .await
    .unwrap();
    let uri = format!("/api/pipelines/{}/target-lag", pl.id);
    let admin = session_cookie_for_seeded_user(&pool, "fajar@meridian.example").await;

    for method in ["GET", "DELETE"] {
        for (label, cookie) in [("authenticated", admin.as_str()), ("unauthenticated", "")] {
            let resp = request_with_cookie(&router, method, &uri, cookie).await;
            assert_eq!(
                resp.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "{method} ({label}) on {uri} must answer 405, got {}",
                resp.status()
            );
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                body["error"], "This method is not allowed on this address.",
                "{method} ({label}) 405 body must use the canonical sentence"
            );
        }
    }

    for (label, payload) in [
        ("misspelled top-level key", br#"{"lagSeconds":60}"#.to_vec()),
        ("empty object", b"{}".to_vec()),
        (
            "unknown key inside targetLag",
            br#"{"targetLag":{"kind":"lag","minutes":15,"lagSeconds":60}}"#.to_vec(),
        ),
        (
            "extra field on downstream targetLag",
            br#"{"targetLag":{"kind":"downstream","minutes":15}}"#.to_vec(),
        ),
    ] {
        let resp = request_with_cookie_and_body(&router, "PUT", &uri, &admin, payload).await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "PUT {uri} with {label} must answer 400, got {}",
            resp.status()
        );
    }

    let stored = lakehouse_store::pipelines::get_pipeline(&pool, &pl.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.target_lag,
        Some(lakehouse_store::pipelines::TargetLag::Lag { minutes: 15 }),
        "rejected PUT payloads must leave stored target lag untouched"
    );
}

async fn bearer_status(
    router: &axum::Router,
    method: &str,
    uri: &str,
    token: &str,
    body_bytes: Vec<u8>,
) -> StatusCode {
    router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body_bytes))
                .expect("build bearer request"),
        )
        .await
        .expect("dispatch bearer request")
        .status()
}

async fn assert_orchestrator_trigger_route_auth(
    router: &axum::Router,
    pool: &sqlx::PgPool,
    method: &str,
    uri: &str,
    body_bytes: Vec<u8>,
) {
    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == method && *p == uri)
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresPermission("pipeline:read")),
        "{method} {uri} must carry pipeline:read in POLICY_TABLE"
    );

    // 1. Unauthenticated -> 401.
    let unauth = request_with_cookie_and_body(router, method, uri, "", body_bytes.clone()).await;
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 2. Bad bearer token -> 401.
    let bad = bearer_status(
        router,
        method,
        uri,
        "invalid-trigger-token",
        body_bytes.clone(),
    )
    .await;
    assert_eq!(bad, StatusCode::UNAUTHORIZED);

    // 3. Human without pipeline:read -> 403.
    let no_perm_user = create_principal_with_permissions(pool, "query:read").await;
    let no_perm_cookie = session_cookie_for_user(pool, no_perm_user).await;
    let resp =
        request_with_cookie_and_body(router, method, uri, &no_perm_cookie, body_bytes.clone())
            .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // 4. Human with pipeline:read (non-admin) -> 403 (orchestrator-only handler gate).
    let reader_user = create_principal_with_permissions(pool, "pipeline:read").await;
    let reader_cookie = session_cookie_for_user(pool, reader_user).await;
    let resp =
        request_with_cookie_and_body(router, method, uri, &reader_cookie, body_bytes.clone()).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // 5. Platform Admin -> allowed (200).
    let admin_cookie = session_cookie_for_seeded_user(pool, "fajar@meridian.example").await;
    let resp =
        request_with_cookie_and_body(router, method, uri, &admin_cookie, body_bytes.clone()).await;
    assert_eq!(resp.status(), StatusCode::OK, "{method} {uri} admin");

    // 6. Valid orchestrator service token -> allowed (200).
    let token = format!("orc-trig-{}", uuid::Uuid::new_v4().simple());
    let identity = lakehouse_store::identity::create_service_identity(
        pool,
        &lakehouse_store::identity::CreateServiceIdentityInput {
            name: format!("triggers-auth-{}", uuid::Uuid::new_v4().simple()),
            scopes: vec!["pipeline:read".to_owned()],
            environment: "test".to_owned(),
        },
    )
    .await
    .expect("create service identity");
    lakehouse_auth::service_token::ensure_service_credential(
        pool,
        identity.id.parse().expect("uuid"),
        &Secret::new(token.clone()),
    )
    .await
    .expect("seed credential");
    let ok = bearer_status(router, method, uri, &token, body_bytes).await;
    assert_eq!(ok, StatusCode::OK, "{method} {uri} orchestrator bearer");
}

/// BLD-24 D4b (`LH-EXTRA-16`): `GET /api/pipelines/runnable/triggers` and
/// `POST /api/pipelines/runnable/trigger-checks` are in `POLICY_TABLE` as
/// `pipeline:read` and enforce orchestrator-only access both ways: unauth 401,
/// bad bearer 401, human non-admin (`query:read` and `pipeline:read`) 403,
/// while Platform Admin and a valid orchestrator service token pass the gate.
#[tokio::test]
async fn the_runnable_triggers_and_trigger_checks_routes_authorization_is_asserted_both_ways() {
    let TestApp { router, pool } = spin_up().await;

    assert_orchestrator_trigger_route_auth(
        &router,
        &pool,
        "GET",
        "/api/pipelines/runnable/triggers",
        Vec::new(),
    )
    .await;
    assert_orchestrator_trigger_route_auth(
        &router,
        &pool,
        "POST",
        "/api/pipelines/runnable/trigger-checks",
        br#"{"checks":[]}"#.to_vec(),
    )
    .await;
}
