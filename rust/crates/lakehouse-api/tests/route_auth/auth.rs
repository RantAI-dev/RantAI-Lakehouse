use super::{
    Body, Request, ServiceExt, StatusCode, TestApp, Uuid, request_with_cookie,
    session_cookie_for_seeded_user, session_cookie_for_user, spin_up, to_bytes,
};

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
