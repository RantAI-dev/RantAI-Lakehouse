use super::{
    Body, POLICY_TABLE, Policy, Request, ServiceExt, StatusCode, TestApp, Uuid,
    request_with_cookie, session_cookie_for_seeded_user, session_cookie_for_user, spin_up,
    to_bytes,
};
use lakehouse_api::auth::SESSION_COOKIE_NAME;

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

/// A sign-out must answer with the `Set-Cookie` that clears
/// [`SESSION_COOKIE_NAME`] — `Max-Age=0`, and the same `Path`/`HttpOnly`/
/// `SameSite` attributes the login cookie sets, so the browser replaces the
/// cookie instead of keeping a variant of it (`QA LH-EXTRA-09`, ADM-22).
fn assert_clears_the_session_cookie(response: &axum::http::Response<Body>, case: &str) {
    let cookie = response
        .headers()
        .get("set-cookie")
        .unwrap_or_else(|| panic!("{case}: a sign-out must carry a Set-Cookie"))
        .to_str()
        .expect("the Set-Cookie value is ASCII");
    assert!(
        cookie.starts_with(&format!("{SESSION_COOKIE_NAME}=;")),
        "{case}: the cookie must be emptied, got {cookie}"
    );
    for attribute in ["Max-Age=0", "Path=/", "HttpOnly", "SameSite=Lax"] {
        assert!(
            cookie.contains(attribute),
            "{case}: the clearing cookie must keep {attribute}, got {cookie}"
        );
    }
}

/// `QA LH-EXTRA-09` (ADM-22): signing out is best effort.
///
/// Before this, `POST /api/auth/logout` extracted
/// [`lakehouse_api::auth::AuthenticatedPrincipal`], whose extractor refuses a
/// dead cookie with 401 — so the `Set-Cookie` that clears `lh_session` never
/// ran, and a browser whose session had expired or been revoked kept that
/// cookie forever. The route is `Policy::Public` now: an anonymous caller and
/// a caller carrying a dead cookie both reach the handler and both get the
/// clearing answer. Both directions: a live session must still be revoked
/// (below), and no session state ever yields a 401/403.
#[tokio::test]
async fn logout_clears_the_session_cookie_for_a_dead_or_missing_session() {
    let TestApp { router, .. } = spin_up().await;

    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(method, path, _)| *method == "POST" && *path == "/api/auth/logout")
            .map(|(_, _, policy)| *policy),
        Some(Policy::Public),
        "logout must admit an unauthenticated caller: the clearing cookie is \
         the whole point of the route"
    );

    // No cookie at all: nothing to revoke, still a sign-out.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/logout")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");
    assert_eq!(resp.status(), StatusCode::OK, "a missing session");
    assert_clears_the_session_cookie(&resp, "a missing session");

    // A cookie no live session row matches — what an expired or already
    // revoked session leaves in the browser. It used to be the 401.
    let resp = request_with_cookie(
        &router,
        "POST",
        "/api/auth/logout",
        &format!("{SESSION_COOKIE_NAME}=deadbeefdeadbeef"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "a dead cookie");
    assert_clears_the_session_cookie(&resp, "a dead cookie");
}

/// The other half of `QA LH-EXTRA-09` (ADM-22): a live session is still
/// revoked, and the answer still carries the clearing cookie — the fix must
/// not trade the server-side revoke for the browser-side one.
#[tokio::test]
async fn logout_revokes_a_live_session_and_clears_the_cookie() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;

    let resp = request_with_cookie(&router, "POST", "/api/auth/logout", &cookie).await;
    assert_eq!(resp.status(), StatusCode::OK, "a live session");
    assert_clears_the_session_cookie(&resp, "a live session");

    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM session s JOIN app_user u ON u.id = s.app_user_id \
         WHERE u.email = 'sari@meridian.example' \
           AND s.revoked_at IS NULL AND s.expires_at > now()",
    )
    .fetch_one(&pool)
    .await
    .expect("count the user's live sessions");
    assert_eq!(
        live, 0,
        "logout must revoke the live session it was sent, not just clear the cookie"
    );
}

/// `QA LH-ADM-19-02` (ADM-22): the Sessions list marks the one row the
/// caller's own cookie belongs to with the additive `current` flag, so the
/// console can say "This session" and an admin does not revoke their own
/// browser by accident. Only that row is marked, the row keeps every field it
/// had, and no token or token hash ever reaches the wire.
#[tokio::test]
async fn sessions_list_marks_the_callers_own_row_current() {
    let TestApp { router, pool } = spin_up().await;
    let user_id: Uuid = sqlx::query_scalar(
        "INSERT INTO app_user (name, username, email) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind("caller")
    .bind("caller-current")
    .bind("caller-current@x.invalid")
    .fetch_one(&pool)
    .await
    .expect("insert a caller");

    // Two live sessions for the same person: the one doing the reading, and
    // one other browser that must stay unmarked.
    let cookie = session_cookie_for_user(&pool, user_id).await;
    let _other = session_cookie_for_user(&pool, user_id).await;
    let token = cookie
        .strip_prefix(&format!("{SESSION_COOKIE_NAME}="))
        .expect("the helper returns a lh_session cookie")
        .to_owned();
    let own_session_id: Uuid = sqlx::query_scalar("SELECT id FROM session WHERE token_hash = $1")
        .bind(lakehouse_auth::hash_token(&lakehouse_auth::Secret::new(
            token,
        )))
        .fetch_one(&pool)
        .await
        .expect("the session row the cookie belongs to");

    let resp = request_with_cookie(&router, "GET", "/api/auth/sessions", &cookie).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let rows: Vec<serde_json::Value> =
        serde_json::from_slice(&bytes).expect("the list is a JSON array");
    assert_eq!(rows.len(), 2, "both live sessions are listed");

    let current: Vec<&serde_json::Value> = rows
        .iter()
        .filter(|row| row["current"].as_bool() == Some(true))
        .collect();
    assert_eq!(
        current.len(),
        1,
        "exactly the caller's own session says `current`"
    );
    assert_eq!(
        current[0]["id"].as_str(),
        Some(own_session_id.to_string().as_str()),
        "the marked row is the session the request is using"
    );
    assert!(
        current[0]["userName"].is_string(),
        "the additive flag keeps the row's own fields"
    );
    for row in &rows {
        assert!(row.get("token").is_none(), "never the raw token");
        assert!(row.get("tokenHash").is_none(), "never the token hash");
        assert!(row.get("token_hash").is_none(), "never the token hash");
    }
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
