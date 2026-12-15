use super::{
    Body, POLICY_TABLE, PgPool, Policy, Request, ServiceExt, StatusCode, TestApp, Uuid, spin_up,
};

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
