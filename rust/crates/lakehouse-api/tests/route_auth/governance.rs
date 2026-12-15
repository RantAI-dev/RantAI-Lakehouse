use super::{
    Body, POLICY_TABLE, Policy, Request, ServiceExt, StatusCode, TestApp, Uuid,
    create_principal_with_permissions, request_with_cookie, session_cookie_for_seeded_user,
    session_cookie_for_user, spin_up, to_bytes,
};
use crate::common;

/// `DATA-13`: `GET /api/governance/lineage/columns` needs `lineage:read`.
/// A seeded Data Engineer holds `pipeline:*`, `catalog:write` and
/// `connector:manage` but not `lineage:read`, so the permission middleware
/// refuses it with a 403 naming the permission. The table-driven loops above
/// walk the new `POLICY_TABLE` row both ways; this names the case.
#[tokio::test]
async fn a_seeded_data_engineer_is_denied_column_lineage() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "bayu@meridian.example").await;

    let resp = request_with_cookie(
        &router,
        "GET",
        "/api/governance/lineage/columns?table=serving.x&column=y",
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
        Some("permission_denied: lineage:read")
    );
}

/// `DATA-13`: the other half. A seeded Analyst holds `lineage:read`, so the
/// permission middleware lets it through to the handler (whatever the
/// handler then answers for an unreachable `ClickHouse` is not an auth
/// failure).
#[tokio::test]
async fn a_seeded_analyst_is_not_denied_column_lineage() {
    let TestApp { router, pool } = spin_up().await;
    let cookie = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;

    let resp = request_with_cookie(
        &router,
        "GET",
        "/api/governance/lineage/columns?table=serving.x&column=y",
        &cookie,
    )
    .await;
    assert!(
        !matches!(
            resp.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ),
        "lineage:read must reach the handler, got {}",
        resp.status()
    );
}

// ── Dataset SLA (WS5 item E1, Y6) ────────────────────────────────────────

/// A principal holding ONLY `policy:read` (not `governance:write`) may
/// `GET /api/governance/sla` and is refused `PUT` on the same route —
/// mirrors `ingest_read_only_principal_may_get_but_not_put_ingest_spec`'s
/// shape: `GET`/`PUT` on one path are gated by two DIFFERENT seeded
/// permissions, not by one permission implying the other.
#[tokio::test]
async fn policy_read_only_principal_may_get_but_not_put_sla() {
    let TestApp { router, pool } = spin_up().await;
    let user_id = create_principal_with_permissions(&pool, "policy:read").await;

    let get_cookie = session_cookie_for_user(&pool, user_id).await;
    let get_resp = request_with_cookie(&router, "GET", "/api/governance/sla", &get_cookie).await;
    assert_ne!(
        get_resp.status(),
        StatusCode::FORBIDDEN,
        "policy:read alone must be enough to GET /api/governance/sla"
    );
    assert_ne!(
        get_resp.status(),
        StatusCode::UNAUTHORIZED,
        "a valid session must never be treated as unauthenticated"
    );

    let put_cookie = session_cookie_for_user(&pool, user_id).await;
    let put_resp = request_with_cookie(&router, "PUT", "/api/governance/sla", &put_cookie).await;
    assert_eq!(
        put_resp.status(),
        StatusCode::FORBIDDEN,
        "policy:read alone must NOT be enough to PUT /api/governance/sla -- that would hand \
         a read-only caller write authority"
    );
}

/// A principal holding ONLY `governance:write` (not `policy:read`) may
/// `PUT /api/governance/sla` and is refused `GET` on the same route — the
/// mirror image of the test above.
#[tokio::test]
async fn governance_write_only_principal_may_put_but_not_get_sla() {
    let TestApp { router, pool } = spin_up().await;
    let user_id = create_principal_with_permissions(&pool, "governance:write").await;

    let get_cookie = session_cookie_for_user(&pool, user_id).await;
    let get_resp = request_with_cookie(&router, "GET", "/api/governance/sla", &get_cookie).await;
    assert_eq!(
        get_resp.status(),
        StatusCode::FORBIDDEN,
        "governance:write alone must NOT be enough to GET /api/governance/sla -- that is a \
         distinct, policy:read-gated route"
    );

    let put_cookie = session_cookie_for_user(&pool, user_id).await;
    let put_resp = request_with_cookie(&router, "PUT", "/api/governance/sla", &put_cookie).await;
    assert_ne!(
        put_resp.status(),
        StatusCode::FORBIDDEN,
        "governance:write alone must be enough to PUT /api/governance/sla"
    );
    assert_ne!(
        put_resp.status(),
        StatusCode::UNAUTHORIZED,
        "a valid session must never be treated as unauthenticated"
    );
}

// ── Who reads the audit trail (`GOV-1`, feature page Decision 9) ─────────

/// Every role holds `governance:read`, so that permission alone must not open
/// the audit trail list: `Kind::Audit` also needs `audit:read`, with a fixed
/// sentence that names it.
#[tokio::test]
async fn the_audit_list_needs_audit_read_and_a_governance_reader_without_it_is_refused() {
    let TestApp { router, pool } = spin_up().await;
    let analyst = create_principal_with_permissions(&pool, "query:read,governance:read").await;
    let cookie = session_cookie_for_user(&pool, analyst).await;
    let resp = request_with_cookie(&router, "GET", "/api/governance/audit", &cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let body = String::from_utf8_lossy(&bytes).into_owned();
    assert!(
        body.contains("audit:read"),
        "the refusal names the permission: {body}"
    );

    let auditor = create_principal_with_permissions(&pool, "governance:read,audit:read").await;
    let cookie = session_cookie_for_user(&pool, auditor).await;
    let resp = request_with_cookie(&router, "GET", "/api/governance/audit", &cookie).await;
    assert_eq!(resp.status(), StatusCode::OK);

    // The other kinds keep `governance:read` alone.
    let cookie = session_cookie_for_user(&pool, analyst).await;
    let resp = request_with_cookie(&router, "GET", "/api/governance/residency", &cookie).await;
    assert_eq!(resp.status(), StatusCode::OK);
}

/// The audit trail's actor list — the person filter's source (`GOV-1`
/// acceptance follow-up, D2) — is its own route with `audit:read` and nothing
/// else, asserted both ways: no session is 401, a `governance:read` holder
/// without `audit:read` is 403 with the permission named, and a holder gets
/// in.
#[tokio::test]
async fn the_audit_actors_route_needs_audit_read_and_a_governance_reader_without_it_is_refused() {
    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/governance/audit/actors";

    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == uri)
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresPermission("audit:read")),
    );

    let none = request_with_cookie(&router, "GET", uri, "").await;
    assert_eq!(none.status(), StatusCode::UNAUTHORIZED);

    let analyst = create_principal_with_permissions(&pool, "query:read,governance:read").await;
    let analyst_cookie = session_cookie_for_user(&pool, analyst).await;
    let refused = request_with_cookie(&router, "GET", uri, &analyst_cookie).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(refused.into_body(), usize::MAX).await.unwrap();
    let body = String::from_utf8_lossy(&bytes).into_owned();
    assert!(
        body.contains("audit:read"),
        "the refusal names the permission: {body}"
    );

    let auditor = create_principal_with_permissions(&pool, "governance:read,audit:read").await;
    let cookie = session_cookie_for_user(&pool, auditor).await;
    let allowed = request_with_cookie(&router, "GET", uri, &cookie).await;
    assert_eq!(allowed.status(), StatusCode::OK);
}

/// `SEC-66`: the Gold-export and agent-run GETs are no longer open to any
/// signed-in user. A Dashboard Viewer is refused with 403 at the gate on
/// every one of them; a holder of the new read permission (and, for Gold,
/// the pre-existing `gold:export` holder) clears it. The bodies name the
/// permission so the console can say what is missing. Downstream handlers
/// are allowed to answer 5xx here — only 401/403 is an authz failure.
/// WEB-4 retired the runs-LIST route, so only the retained `{id}` detail
/// is probed for the agent-run read permission; the retired path's 404 is
/// pinned by `web4_retired_paths_are_not_registered_and_kept_paths_are`.
#[tokio::test]
async fn sec66_read_routes_refuse_a_dashboard_viewer_and_accept_the_new_read_grants() {
    let TestApp { router, pool } = spin_up().await;

    let gold_gets = [
        "/api/gold/export/mart_x",
        "/api/gold/exports?mart=mart_x",
        "/api/gold/export/mart_x/consumers",
        "/api/gold/publications",
        "/api/gold/export/mart_x/publication",
        // DATA-66 D8/D10: the watcher's due list.
        "/api/gold/sync-due",
    ];
    // WEB-4 retired `GET /api/agents/runs` (list); only the detail route is
    // mounted, so the SEC-66 read gate is checked on that one path.
    let agent_gets = ["/api/agents/runs/run-x"];

    let viewer = create_principal_with_permissions(&pool, "dashboard:read").await;
    let viewer_cookie = session_cookie_for_user(&pool, viewer).await;
    for path in gold_gets.iter().chain(agent_gets.iter()) {
        let refused = request_with_cookie(&router, "GET", path, &viewer_cookie).await;
        assert_eq!(
            refused.status(),
            StatusCode::FORBIDDEN,
            "a Dashboard Viewer must be refused on GET {path}"
        );
        let bytes = to_bytes(refused.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8_lossy(&bytes).into_owned();
        let expected = if path.starts_with("/api/gold/") {
            "gold:read"
        } else {
            "agent:read"
        };
        assert!(
            body.contains(expected),
            "the 403 for GET {path} must name {expected}: {body}"
        );
    }

    for (path, permissions, label) in [
        (gold_gets[0], "gold:read", "a gold:read holder"),
        (gold_gets[1], "gold:export", "a gold:export holder"),
        (gold_gets[2], "gold:read", "a gold:read holder"),
        (gold_gets[3], "gold:read", "a gold:read holder"),
        (gold_gets[4], "gold:export", "a gold:export holder"),
        // DATA-66 D10: the watcher's handler guard is `check_export_token`,
        // so `gold:export` is the permission that clears it (the
        // scheduler's own path is the service identity / run token).
        (gold_gets[5], "gold:export", "a gold:export holder"),
        (agent_gets[0], "agent:read", "an agent:read holder"),
    ] {
        let user_id = create_principal_with_permissions(&pool, permissions).await;
        let cookie = session_cookie_for_user(&pool, user_id).await;
        let response = request_with_cookie(&router, "GET", path, &cookie).await;
        assert!(
            !matches!(
                response.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ),
            "{label} must clear the gate on GET {path}, got {}",
            response.status()
        );
    }
}

/// `WEB-8` S2 T8 (D8): `GET /api/governance/row-filter-grammar` needs
/// `policy:read` and nothing less, asserted both ways: no session is 401, a
/// principal with another permission is 403, and a `policy:read` holder gets
/// past the gate with the grammar's two lists.
#[tokio::test]
async fn row_filter_grammar_route_needs_policy_read_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/governance/row-filter-grammar";

    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == uri)
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresPermission("policy:read")),
    );

    let none = request_with_cookie(&router, "GET", uri, "").await;
    assert_eq!(none.status(), StatusCode::UNAUTHORIZED);

    let analyst = create_principal_with_permissions(&pool, "query:read").await;
    let analyst_cookie = session_cookie_for_user(&pool, analyst).await;
    let refused = request_with_cookie(&router, "GET", uri, &analyst_cookie).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);

    let reader = create_principal_with_permissions(&pool, "policy:read").await;
    let reader_cookie = session_cookie_for_user(&pool, reader).await;
    let allowed = request_with_cookie(&router, "GET", uri, &reader_cookie).await;
    assert_eq!(allowed.status(), StatusCode::OK);
    let body = to_bytes(allowed.into_body(), usize::MAX)
        .await
        .expect("the grammar body reads");
    let body: serde_json::Value = serde_json::from_slice(&body).expect("the body is JSON");
    assert!(
        body["functions"]
            .as_array()
            .is_some_and(|functions| !functions.is_empty()),
        "the route answers its functions: {body}"
    );
    assert!(
        body["operators"]
            .as_array()
            .is_some_and(|operators| !operators.is_empty()),
        "the route answers its operators: {body}"
    );
    assert!(
        body["forms"]
            .as_array()
            .is_some_and(|forms| !forms.is_empty()),
        "the route answers its forms: {body}"
    );
}

/// SEC-23 (F1/F2): a principal holding other write permissions but NOT
/// `governance:write` is refused (403) when it adds a quality,
/// classification or residency rule, and nothing is stored. The bodies are
/// valid, so a 403 can only come from the permission gate, and the row
/// counts prove the handler never ran.
#[tokio::test]
async fn adding_a_governance_rule_without_governance_write_is_refused_and_stores_nothing() {
    let TestApp { router, pool } = spin_up().await;
    let user_id = create_principal_with_permissions(
        &pool,
        "catalog:read,catalog:write,policy:read,policy:write,query:read,pipeline:write",
    )
    .await;

    let cases = [
        (
            "quality",
            "quality_rule",
            serde_json::json!({
                "name": "sec23-no-write", "asset": "gold.orders", "dimension": "completeness",
                "threshold": "99%", "severity": "high",
            }),
        ),
        (
            "classification",
            "classification_rule",
            serde_json::json!({
                "asset": "gold.orders", "column": "email", "classification": "PII",
                "maskingRule": "hash",
            }),
        ),
        (
            "residency",
            "residency_rule",
            serde_json::json!({
                "tenant": "sec23", "classification": "PII", "approvedSites": ["site-a"],
                "crossSiteAllowed": false, "allowedOutput": "none",
            }),
        ),
    ];
    for (kind, table, body) in cases {
        // safe: only the constant `table` from the array above is formatted
        // in; never user input.
        let count_sql = format!("SELECT count(*) FROM {table}");
        let before: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql.as_str()))
            .fetch_one(&pool)
            .await
            .expect("count rules before");
        let cookie = session_cookie_for_user(&pool, user_id).await;
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/governance/{kind}"))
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
            resp.status(),
            StatusCode::FORBIDDEN,
            "adding a {kind} rule without governance:write must be refused"
        );
        // safe: `table` is a constant from the array above, never user input.
        let after: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql.as_str()))
            .fetch_one(&pool)
            .await
            .expect("count rules after");
        assert_eq!(before, after, "a refused {kind} rule must store nothing");
    }
}

/// # Input validation: `expectedIntervalMinutes: 0` is refused at the
/// route, never reaching the database (WS5 plan review U12 — both layers
/// tested, not just the store-level `CHECK` in
/// `lakehouse-store/tests/governance.rs`).
///
/// `put_sla` validates the body (`validate_namespaced_table`, then the
/// `expectedIntervalMinutes <= 0` check) BEFORE it ever calls `pool(&state)`
/// to reach Postgres, so this is a real 400, not a database error
/// reinterpreted as one — see `routes::governance::put_sla`'s doc comment.
#[tokio::test]
async fn put_sla_rejects_a_non_positive_interval_before_touching_the_database() {
    let TestApp { router, pool } = spin_up().await;
    let user_id = create_principal_with_permissions(&pool, "governance:write").await;
    let cookie = session_cookie_for_user(&pool, user_id).await;

    let body = serde_json::json!({
        "tableName": "gold.orders",
        "expectedIntervalMinutes": 0,
    });

    let response = router
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/governance/sla")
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
        "a zero expectedIntervalMinutes must be refused at the route, not surfaced as a \
         500 from the database CHECK constraint"
    );
}

/// A malformed `tableName` (no `.`, so it cannot split into
/// `<namespace>.<table>`) is refused the same way, for the same reason.
#[tokio::test]
async fn put_sla_rejects_a_table_name_with_no_namespace() {
    let TestApp { router, pool } = spin_up().await;
    let user_id = create_principal_with_permissions(&pool, "governance:write").await;
    let cookie = session_cookie_for_user(&pool, user_id).await;

    let body = serde_json::json!({
        "tableName": "orders",
        "expectedIntervalMinutes": 60,
    });

    let response = router
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/governance/sla")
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
        "a tableName with no <namespace>.<table> split must be refused at the route"
    );
}

// ── Governed tag keys (DATA-12 part 2) ───────────────────────────────────

/// The four `/api/governance/tag-keys` routes, asserted in both directions:
/// a principal holding ONLY `catalog:read` may list the keys (an editor needs
/// them to render pickers) and is refused every write; a principal holding
/// ONLY `governance:write` may define, change and remove keys and is refused
/// the list, which is a distinct, `catalog:read`-gated route. Each write is
/// sent with an empty body, so a pass is anything but 401/403 (the handler
/// then answers 400/404 for the body or key) and a refusal stores nothing.
#[tokio::test]
async fn tag_key_routes_are_gated_in_both_directions() {
    // PR #106 review R2 SHOULD-FIX 1: catalog-tenant caller
    let mut env = std::collections::HashMap::new();
    let catalog_tenant = "11111111-1111-4111-8111-000000000001";
    env.insert("CATALOG_TENANT_ID".to_owned(), catalog_tenant.to_owned());
    let TestApp { router, pool } = common::spin_up_with_env(&env).await;

    let reader = create_principal_with_permissions(&pool, "catalog:read").await;
    let admin = create_principal_with_permissions(&pool, "governance:write").await;
    let tenant_uuid: Uuid = catalog_tenant.parse().unwrap();
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2), ($3, $2)")
        .bind(reader)
        .bind(tenant_uuid)
        .bind(admin)
        .execute(&pool)
        .await
        .expect("associate test users with catalog tenant");

    let writes = [
        ("POST", "/api/governance/tag-keys", StatusCode::BAD_REQUEST),
        (
            "PUT",
            "/api/governance/tag-keys/data_domain",
            StatusCode::BAD_REQUEST,
        ),
        (
            "DELETE",
            "/api/governance/tag-keys/data_domain",
            StatusCode::NOT_FOUND,
        ),
    ];

    let reader_cookie = session_cookie_for_user(&pool, reader).await;
    let listed =
        request_with_cookie(&router, "GET", "/api/governance/tag-keys", &reader_cookie).await;
    // PR #106 review R3 SHOULD-FIX 15: strict positive assertions
    assert_eq!(
        listed.status(),
        StatusCode::OK,
        "catalog:read alone must be enough to list the tag keys"
    );
    for (method, path, _) in writes {
        let resp = request_with_cookie(&router, method, path, &reader_cookie).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "catalog:read alone must NOT be enough to {method} {path}"
        );
    }

    let admin_cookie = session_cookie_for_user(&pool, admin).await;
    let refused =
        request_with_cookie(&router, "GET", "/api/governance/tag-keys", &admin_cookie).await;
    assert_eq!(
        refused.status(),
        StatusCode::FORBIDDEN,
        "governance:write alone must NOT be enough to list the tag keys"
    );
    // PR #106 review R3 SHOULD-FIX 15: strict positive assertions with exact handler status
    for (method, path, expected) in writes {
        let resp = request_with_cookie(&router, method, path, &admin_cookie).await;
        assert_eq!(
            resp.status(),
            expected,
            "governance:write must reach handler for {method} {path} (answering {expected})"
        );
    }

    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM governed_tag_key")
        .fetch_one(&pool)
        .await
        .expect("count keys");
    assert_eq!(stored, 0, "no empty-bodied request may store a key");
}

// ── Quality incidents (DATA-14) ─────────────────────────────────────────

/// The two `/api/governance/quality/incidents` routes, asserted in both
/// directions: any login may list incidents (like the quality rule list), a
/// principal without `governance:write` is refused the resolve (403) and
/// nothing changes, and one holding `governance:write` alone is past the gate
/// (the unknown incident then answers 404, not 401/403).
#[tokio::test]
async fn quality_incident_routes_are_gated_in_both_directions() {
    // PR #106 review R2 SHOULD-FIX 1: catalog-tenant caller
    let mut env = std::collections::HashMap::new();
    let catalog_tenant = "11111111-1111-4111-8111-000000000001";
    env.insert("CATALOG_TENANT_ID".to_owned(), catalog_tenant.to_owned());
    let TestApp { router, pool } = common::spin_up_with_env(&env).await;

    let reader = create_principal_with_permissions(&pool, "catalog:read").await;
    let admin = create_principal_with_permissions(&pool, "governance:write").await;
    let tenant_uuid: Uuid = catalog_tenant.parse().unwrap();
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2), ($3, $2)")
        .bind(reader)
        .bind(tenant_uuid)
        .bind(admin)
        .execute(&pool)
        .await
        .expect("associate test users with catalog tenant");
    let resolve = "/api/governance/quality/incidents/00000000-0000-4000-8000-000000000000/resolve";

    let reader_cookie = session_cookie_for_user(&pool, reader).await;
    let listed = request_with_cookie(
        &router,
        "GET",
        "/api/governance/quality/incidents",
        &reader_cookie,
    )
    .await;
    // PR #106 review R3 SHOULD-FIX 15: strict positive assertion
    assert_eq!(
        listed.status(),
        StatusCode::OK,
        "any login may list incidents"
    );
    let refused = request_with_cookie(&router, "POST", resolve, &reader_cookie).await;
    assert_eq!(
        refused.status(),
        StatusCode::FORBIDDEN,
        "catalog:read alone must NOT be enough to resolve an incident"
    );

    let admin_cookie = session_cookie_for_user(&pool, admin).await;
    let allowed = request_with_cookie(&router, "POST", resolve, &admin_cookie).await;
    // PR #106 review R3 SHOULD-FIX 15: empty body answers 400
    assert_eq!(
        allowed.status(),
        StatusCode::BAD_REQUEST,
        "governance:write must be enough to reach resolve handler which answers 400 on empty body"
    );

    let anonymous = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/governance/quality/incidents")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
}

/// `GOV-10` (`DEC-17`; QA `LH-DATA-14-04`, `TC-1728`): running an authored
/// rule by hand needs `governance:write`. A principal holding `query:read`
/// and `governance:read` is refused (403); one holding `governance:write`
/// alone is past the gate and the unknown rule answers 404; no cookie at all
/// answers 401.
#[tokio::test]
async fn running_a_quality_rule_by_hand_is_gated_in_both_directions() {
    let TestApp { router, pool } = spin_up().await;
    let run = "/api/governance/quality/00000000-0000-4000-8000-000000000000/run";

    let viewer = create_principal_with_permissions(&pool, "query:read,governance:read").await;
    let cookie = session_cookie_for_user(&pool, viewer).await;
    let refused = request_with_cookie(&router, "POST", run, &cookie).await;
    assert_eq!(
        refused.status(),
        StatusCode::FORBIDDEN,
        "a viewer may not run a rule by hand"
    );

    let admin = create_principal_with_permissions(&pool, "governance:write").await;
    let cookie = session_cookie_for_user(&pool, admin).await;
    let allowed = request_with_cookie(&router, "POST", run, &cookie).await;
    assert_eq!(
        allowed.status(),
        StatusCode::NOT_FOUND,
        "past the gate, the rule does not exist"
    );

    let anonymous = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(run)
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
}

/// `DATA-14` (F3): any login may read the schedules, and setting one needs
/// `governance:write`. A principal without it is refused (403) and nothing is
/// stored; one with it is past the gate (an empty body then answers 400).
#[tokio::test]
async fn quality_schedule_routes_are_gated_in_both_directions() {
    // PR #106 review R2 SHOULD-FIX 1: catalog-tenant caller
    let mut env = std::collections::HashMap::new();
    let catalog_tenant = "11111111-1111-4111-8111-000000000001";
    env.insert("CATALOG_TENANT_ID".to_owned(), catalog_tenant.to_owned());
    // A schedule's table must be there (`SEC-80`): ClickHouse has `silver.orders`
    // and no other table, so the reset of it reaches the handler's answer.
    let ch = wiremock::MockServer::start().await;
    // Every other lookup answers no columns; the table-specific answer below is
    // mounted at a higher priority and wins for `silver.orders`.
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::body_string_contains("system.columns"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [{"name": "name", "type": "String"}, {"name": "type", "type": "String"}],
                "data": [],
                "rows": 0,
            })),
        )
        .mount(&ch)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::body_string_contains(
            "database = 'silver'",
        ))
        .and(wiremock::matchers::body_string_contains("table = 'orders'"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [{"name": "name", "type": "String"}, {"name": "type", "type": "String"}],
                "data": [{"name": "id", "type": "String"}],
                "rows": 1,
            })),
        )
        .with_priority(1)
        .mount(&ch)
        .await;
    env.insert("CH_URL".to_owned(), ch.uri());
    let TestApp { router, pool } = common::spin_up_with_env(&env).await;

    let reader = create_principal_with_permissions(&pool, "catalog:read").await;
    let admin = create_principal_with_permissions(&pool, "governance:write").await;
    let tenant_uuid: Uuid = catalog_tenant.parse().unwrap();
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2), ($3, $2)")
        .bind(reader)
        .bind(tenant_uuid)
        .bind(admin)
        .execute(&pool)
        .await
        .expect("associate test users with catalog tenant");
    let set = "/api/governance/quality/schedules/silver.orders";

    let reader_cookie = session_cookie_for_user(&pool, reader).await;
    let listed = request_with_cookie(
        &router,
        "GET",
        "/api/governance/quality/schedules",
        &reader_cookie,
    )
    .await;
    // PR #106 review R3 SHOULD-FIX 15: strict positive assertion
    assert_eq!(
        listed.status(),
        StatusCode::OK,
        "any login may read schedules"
    );
    let refused = request_with_cookie(&router, "PUT", set, &reader_cookie).await;
    assert_eq!(
        refused.status(),
        StatusCode::FORBIDDEN,
        "catalog:read alone must NOT be enough to set a schedule"
    );
    // WEB-3 S3a-D3: resetting a schedule is the same write, both ways.
    let refused_reset = request_with_cookie(&router, "DELETE", set, &reader_cookie).await;
    assert_eq!(
        refused_reset.status(),
        StatusCode::FORBIDDEN,
        "catalog:read alone must NOT be enough to reset a schedule"
    );

    let admin_cookie = session_cookie_for_user(&pool, admin).await;
    let allowed = request_with_cookie(&router, "PUT", set, &admin_cookie).await;
    // PR #106 review R3 SHOULD-FIX 15: empty body answers 400
    assert_eq!(
        allowed.status(),
        StatusCode::BAD_REQUEST,
        "governance:write must be enough to reach set handler which answers 400 on empty body"
    );

    let allowed_reset = request_with_cookie(&router, "DELETE", set, &admin_cookie).await;
    assert_eq!(
        allowed_reset.status(),
        StatusCode::NO_CONTENT,
        "governance:write must be enough to reset a schedule"
    );

    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM quality_schedule")
        .fetch_one(&pool)
        .await
        .expect("count schedules");
    assert_eq!(stored, 0, "no empty-bodied request may store a schedule");
}

/// `DATA-14` (F5): any login may read a table's learning state; an anonymous
/// caller is refused.
#[tokio::test]
async fn the_learning_state_is_readable_by_any_login_and_not_anonymously() {
    // PR #106 review R2 SHOULD-FIX 1: catalog-tenant caller
    let mut env = std::collections::HashMap::new();
    let catalog_tenant = "11111111-1111-4111-8111-000000000001";
    env.insert("CATALOG_TENANT_ID".to_owned(), catalog_tenant.to_owned());
    let TestApp { router, pool } = common::spin_up_with_env(&env).await;

    let reader = create_principal_with_permissions(&pool, "catalog:read").await;
    let tenant_uuid: Uuid = catalog_tenant.parse().unwrap();
    sqlx::query("INSERT INTO app_user_tenant (user_id, tenant_id) VALUES ($1, $2)")
        .bind(reader)
        .bind(tenant_uuid)
        .execute(&pool)
        .await
        .expect("associate test user with catalog tenant");
    let cookie = session_cookie_for_user(&pool, reader).await;
    let path = "/api/governance/quality/learning/silver.orders";
    let read = request_with_cookie(&router, "GET", path, &cookie).await;
    // PR #106 review R2 SHOULD-FIX 1: restore strict positive assertion
    assert_eq!(read.status(), StatusCode::OK);
    let anonymous = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(path)
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
}
