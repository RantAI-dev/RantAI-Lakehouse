use super::{
    Body, POLICY_TABLE, Policy, Request, ServiceExt, StatusCode, TestApp, Uuid, concretize,
    create_principal_with_permissions, request_with_cookie, request_with_cookie_and_body,
    session_cookie_for_seeded_user, session_cookie_for_user, spin_up, to_bytes,
};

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
