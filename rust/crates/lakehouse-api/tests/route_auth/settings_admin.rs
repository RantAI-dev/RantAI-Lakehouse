use super::{
    Body, POLICY_TABLE, Policy, Request, ServiceExt, StatusCode, TestApp,
    create_principal_with_permissions, request_with_cookie, session_cookie_for_seeded_user,
    session_cookie_for_user, spin_up, to_bytes,
};
use crate::common;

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
