use super::{
    Body, Request, ServiceExt, StatusCode, TestApp, create_principal_with_permissions,
    create_zero_permission_principal, request_with_cookie, session_cookie_for_seeded_user,
    session_cookie_for_user, spin_up, to_bytes,
};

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
