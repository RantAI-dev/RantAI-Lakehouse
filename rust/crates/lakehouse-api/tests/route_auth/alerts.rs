use super::{
    Body, POLICY_TABLE, Policy, Request, ServiceExt, StatusCode, TestApp, Uuid,
    create_principal_with_permissions, request_with_cookie, request_with_cookie_and_body,
    session_cookie_for_seeded_user, session_cookie_for_user, spin_up, spin_up_with_env, to_bytes,
};
use crate::common;

/// `BI-19` part C (C3): `/api/alerts` is "signed in" at the router, because a
/// person who can view a chart may alert on it for themselves; the handler asks
/// for `alert:write` for everything else. Both directions, with real principals:
/// the seeded Analyst (no `alert:write`) is refused a plain threshold rule and a
/// chart alert to somebody else's address; the Data Engineer (has it) is not
/// refused by the auth gate; with no session the router answers 401.
#[tokio::test]
async fn the_alert_routes_are_signed_in_at_the_router_and_the_handler_asks_for_the_right() {
    // `SEC-50` slice 2 review round 2 BLOCKER 1, the same fixture rule as
    // `tests/dashboard_export.rs`: the mart rule below reads the shared
    // catalog, and the tenant gate runs before the `alert:write` check this
    // test is about. Without a catalog tenant the gate answers `SEC-20`'s
    // 404 for `serving.m` and the Analyst never reaches the 403. The
    // deployment names the catalog's tenant and both seeded readers are in
    // it, so the only refusal left is the permission.
    let mut overrides = std::collections::HashMap::new();
    overrides.insert(
        "CATALOG_TENANT_ID".to_owned(),
        common::CATALOG_TENANT.to_owned(),
    );
    let TestApp { router, pool } = spin_up_with_env(&overrides).await;
    for method in ["POST", "PUT", "DELETE"] {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == "/api/alerts")
                .map(|(_, _, policy)| *policy),
            Some(Policy::RequiresAuth)
        );
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri("/api/alerts")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{method} with no session"
        );
    }
    for email in ["sari@meridian.example", "bayu@meridian.example"] {
        let (id,): (Uuid,) = sqlx::query_as("SELECT id FROM app_user WHERE email = $1")
            .bind(email)
            .fetch_one(&pool)
            .await
            .expect("a seeded reader (0002_seed_identity.sql)");
        common::in_the_catalog_tenant(&pool, id).await;
    }
    let analyst = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;
    let engineer = session_cookie_for_seeded_user(&pool, "bayu@meridian.example").await;
    let plain = br#"{"name":"n","type":"alert","mart":"m","measure":"x","target":"https://hooks.example.com/x"}"#.to_vec();
    let to_someone_else = br#"{"name":"n","type":"alert","chart":"c1","condition":"any_rows","channel":"email","target":"other@example.com"}"#.to_vec();
    for body in [plain.clone(), to_someone_else] {
        let resp =
            request_with_cookie_and_body(&router, "POST", "/api/alerts", &analyst, body).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "an Analyst without alert:write"
        );
    }
    let resp = request_with_cookie_and_body(&router, "POST", "/api/alerts", &engineer, plain).await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "a holder of alert:write got {}",
        resp.status()
    );
}

/// `QA LH-ADM-13-03` (ADM-22): the permission is decided on the raw body,
/// before `AlertRuleInput`'s `deny_unknown_fields` parse.
///
/// The Analyst (seeded, no `alert:write`) used to get serde's answer for
/// every body that reached the deserialiser: `{}` read "name is required",
/// and an unknown field read a 400 listing every field of the write schema —
/// an unprivileged caller could map the API. Now every body that is not a
/// chart alert of their own is the permission's own refusal, which names no
/// field. Both directions are asserted: a `alert:write` holder still reaches
/// the handler's real validation (the first test), and a plain rule is never
/// refused to them.
#[tokio::test]
async fn an_analyst_without_alert_write_never_sees_the_alert_body_schema() {
    let mut overrides = std::collections::HashMap::new();
    overrides.insert(
        "CATALOG_TENANT_ID".to_owned(),
        common::CATALOG_TENANT.to_owned(),
    );
    let TestApp { router, pool } = spin_up_with_env(&overrides).await;
    let analyst = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;
    let refusal = serde_json::json!({ "error": "permission_denied: alert:write" });
    let bodies = [
        ("an empty body", Vec::new()),
        ("an empty object", br"{}".to_vec()),
        ("an unparseable body", b"not json at all".to_vec()),
        (
            "an unknown field",
            br#"{"name":"n","notAField":true}"#.to_vec(),
        ),
        (
            "a valid threshold rule",
            br#"{"name":"n","type":"alert","mart":"m","measure":"x","target":"https://hooks.example.com/x"}"#
                .to_vec(),
        ),
    ];
    for (case, body) in bodies {
        for method in ["POST", "PUT"] {
            let resp = request_with_cookie_and_body(
                &router,
                method,
                "/api/alerts",
                &analyst,
                body.clone(),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{case} on {method}");
            let bytes = to_bytes(resp.into_body(), usize::MAX)
                .await
                .expect("read body");
            let answer: serde_json::Value =
                serde_json::from_slice(&bytes).expect("a JSON error envelope");
            assert_eq!(
                answer, refusal,
                "{case} on {method}: the permission's own sentence, no body text"
            );
            let text = String::from_utf8_lossy(&bytes);
            for leak in [
                "unknown field",
                "expected one of",
                "name is required",
                "notAField",
            ] {
                assert!(
                    !text.contains(leak),
                    "{case} on {method}: `{leak}` reached an unprivileged caller: {text}"
                );
            }
        }
    }

    // `BI-19` part C (C3) is not narrowed: a chart alert to the viewer's own
    // address still reaches the checks that decide it (and then the dead
    // `ClickHouse`, which this test does not stand up). Only an unprivileged
    // body that is NOT their own chart alert is refused up front.
    let viewer_id = create_principal_with_permissions(&pool, "dashboard:read").await;
    let viewer_email: String = sqlx::query_scalar("SELECT email FROM app_user WHERE id = $1")
        .bind(viewer_id)
        .fetch_one(&pool)
        .await
        .expect("the single-permission user's email");
    let viewer = session_cookie_for_user(&pool, viewer_id).await;
    let own_chart = format!(
        r#"{{"name":"n","type":"alert","chart":"c1","condition":"any_rows","channel":"email","target":"{viewer_email}"}}"#
    )
    .into_bytes();
    let resp =
        request_with_cookie_and_body(&router, "POST", "/api/alerts", &viewer, own_chart).await;
    assert!(
        resp.status() != StatusCode::FORBIDDEN && resp.status() != StatusCode::UNAUTHORIZED,
        "a viewer's own chart alert must not be refused by the pre-check, got {}",
        resp.status()
    );
}

// `BI-40` T2 (`D1`, `D2`, `D6`): `POST /api/alerts/test` is a person's door, so
// it is `RequiresAuth` at the router and the handler decides who may run which
// rule. The `ClickHouse` below serves the two rule reads the guard makes: a
// plain threshold rule and a chart rule the Analyst owns.
mod alert_test_fixture {
    use serde_json::{Value, json};
    use uuid::Uuid;
    use wiremock::{Request as MockRequest, Respond, ResponseTemplate};

    /// The two rules this fixture's `ClickHouse` serves.
    pub struct TwoRules {
        pub chart_owner: Uuid,
        pub plain_owner: Uuid,
    }

    impl TwoRules {
        fn plain(owner: Uuid) -> Value {
            json!({
                "id": "al_plain", "name": "Visitors", "type": "alert", "mart": "mart_x",
                "measure": "visitors", "agg": "sum", "op": ">", "threshold": "100",
                "board": "", "channel": "email", "target": "someone@test.invalid",
                "enabled": "1", "created_at": "2026-11-02 00:00:00", "severity": "",
                "pipeline": "", "metric": "", "connector": "", "asset": "", "chart": "",
                "series": "", "condition": "", "owner_id": owner.to_string(), "filters_json": "[]",
            })
        }

        fn mine(owner: Uuid) -> Value {
            json!({
                "id": "al_chart", "name": "Visitors in Bali", "type": "alert", "mart": "",
                "measure": "", "agg": "sum", "op": ">", "threshold": "100", "board": "",
                "channel": "email", "target": "sari@meridian.example", "enabled": "1",
                "created_at": "2026-11-02 00:00:00", "severity": "", "pipeline": "",
                "metric": "", "connector": "", "asset": "", "chart": "c_kpi", "series": "",
                "condition": "above", "owner_id": owner.to_string(), "filters_json": "[]",
            })
        }
    }

    impl Respond for TwoRules {
        fn respond(&self, request: &MockRequest) -> ResponseTemplate {
            let sql = String::from_utf8_lossy(&request.body).into_owned();
            let data = if sql.contains("FROM console.alert_rule") {
                if sql.contains("id='al_plain'") {
                    vec![Self::plain(self.plain_owner)]
                } else if sql.contains("id='al_chart'") {
                    vec![Self::mine(self.chart_owner)]
                } else {
                    Vec::new()
                }
            } else if sql.contains("system.columns") {
                vec![json!({ "table": "mart_x", "name": "visitors", "type": "Float64" })]
            } else if sql.contains("FROM serving.mart_x") {
                vec![json!({ "v": 0.0 })]
            } else {
                return ResponseTemplate::new(200).set_body_string("Ok.\n");
            };
            let n = data.len();
            ResponseTemplate::new(200).set_body_json(json!({ "meta": [], "data": data, "rows": n }))
        }
    }
}

/// A test app whose `ClickHouse` serves [`alert_test_fixture::TwoRules`].
///
/// The mock server is returned with the app: wiremock hands a dropped server
/// back to a shared pool and resets it, so a server dropped here could be
/// taken by another test while this app still dials its `CH_URL`. Bind it
/// to a named variable for the whole test.
async fn alert_test_app() -> (TestApp, wiremock::MockServer) {
    use std::collections::HashMap;

    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer};

    let seed_pool = spin_up().await.pool;
    let sari = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM app_user WHERE email = 'sari@meridian.example'",
    )
    .fetch_one(&seed_pool)
    .await
    .expect("seeded sari@meridian.example");
    let bayu = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM app_user WHERE email = 'bayu@meridian.example'",
    )
    .fetch_one(&seed_pool)
    .await
    .expect("seeded bayu@meridian.example");
    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(alert_test_fixture::TwoRules {
            chart_owner: sari,
            plain_owner: bayu,
        })
        .mount(&ch)
        .await;
    let env: HashMap<String, String> = HashMap::from([
        ("CH_URL".to_owned(), ch.uri()),
        (
            "CATALOG_TENANT_ID".to_owned(),
            common::CATALOG_TENANT.to_owned(),
        ),
    ]);
    let app = spin_up_with_env(&env).await;
    for email in ["sari@meridian.example", "bayu@meridian.example"] {
        let id: Uuid = sqlx::query_scalar("SELECT id FROM app_user WHERE email = $1")
            .bind(email)
            .fetch_one(&app.pool)
            .await
            .expect("seeded user");
        common::in_the_catalog_tenant(&app.pool, id).await;
    }
    (app, ch)
}

/// `BI-40` D2 & `SEC-91` (`LH-EXTRA-12`): no session is 401; the seeded
/// Analyst (no `alert:write`) is refused a mart rule with the permission's own
/// name and is let through on their own chart rule; a Data Engineer who OWNS
/// `al_plain` is let through, while a DIFFERENT `alert:write` user (non-owner)
/// is refused with 403.
#[tokio::test]
async fn testing_an_alert_is_signed_in_at_the_router_and_asks_for_alert_write() {
    use serde_json::json;

    let (TestApp { router, pool }, _ch) = alert_test_app().await;

    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "POST" && *p == "/api/alerts/test")
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresAuth)
    );

    let no_session = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/alerts/test?id=al_plain")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_session.status(), StatusCode::UNAUTHORIZED);

    let analyst = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;
    let engineer = session_cookie_for_seeded_user(&pool, "bayu@meridian.example").await;
    let other_writer_id = create_principal_with_permissions(&pool, "alert:read, alert:write").await;
    common::in_the_catalog_tenant(&pool, other_writer_id).await;
    let other_writer = session_cookie_for_user(&pool, other_writer_id).await;

    // A seeded Analyst has no `alert:write`, and a mart rule is nobody's chart
    // alert: refused with the permission's own name, never a 401.
    let denied =
        request_with_cookie(&router, "POST", "/api/alerts/test?id=al_plain", &analyst).await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(denied.into_body(), usize::MAX).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"], json!("permission_denied: alert:write"));

    // Their own chart alert is theirs to run (C3): not refused by the guard.
    let own = request_with_cookie(&router, "POST", "/api/alerts/test?id=al_chart", &analyst).await;
    assert!(
        !matches!(
            own.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ),
        "an Analyst's own chart rule must pass the guard, got {}",
        own.status()
    );

    // `SEC-91` + `SEC-109`: a non-owner holding `alert:write` cannot see or
    // test-run another user's mart rule; it answers as an unknown id (404).
    let non_owner = request_with_cookie(
        &router,
        "POST",
        "/api/alerts/test?id=al_plain",
        &other_writer,
    )
    .await;
    assert_eq!(
        non_owner.status(),
        StatusCode::NOT_FOUND,
        "a non-owner with alert:write must not see another user's mart rule to test-run it"
    );

    // The owner (`bayu`) holds `alert:write` and owns `al_plain`, so the guard
    // lets him through.
    let allowed =
        request_with_cookie(&router, "POST", "/api/alerts/test?id=al_plain", &engineer).await;
    assert!(
        !matches!(
            allowed.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ),
        "the rule owner with alert:write must pass the guard, got {}",
        allowed.status()
    );
}

/// `BI-40` D1 and D4 kept: the new door opens for a person and the scheduler's
/// door stays shut to one.
#[tokio::test]
async fn the_scheduler_run_door_stays_shut_to_a_person_when_the_test_door_is_open() {
    let (TestApp { router, pool }, _ch) = alert_test_app().await;
    let analyst = session_cookie_for_seeded_user(&pool, "sari@meridian.example").await;

    let scheduler = request_with_cookie(&router, "POST", "/api/alerts/run", &analyst).await;
    assert!(
        matches!(
            scheduler.status(),
            StatusCode::UNAUTHORIZED | StatusCode::SERVICE_UNAVAILABLE
        ),
        "POST /api/alerts/run must stay closed to a person, got {}",
        scheduler.status()
    );

    let tested =
        request_with_cookie(&router, "POST", "/api/alerts/test?id=al_chart", &analyst).await;
    assert!(
        !matches!(
            tested.status(),
            StatusCode::UNAUTHORIZED | StatusCode::SERVICE_UNAVAILABLE
        ),
        "POST /api/alerts/test is a person's door, got {}",
        tested.status()
    );
}

/// `BI-43` D1, both directions: `GET /api/alerts/mine` is signed in at the
/// router (no session is 401), and a Dashboard Viewer, who holds neither
/// `alert:read` nor `alert:write`, is not refused: the person's own alerts are
/// theirs to list. The same person is still refused `GET /api/alerts`.
#[tokio::test]
async fn listing_ones_own_chart_alerts_is_signed_in_at_the_router_and_needs_no_alert_permission() {
    let (TestApp { router, pool }, _ch) = alert_test_app().await;

    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == "/api/alerts/mine")
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresAuth)
    );

    let no_session = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/alerts/mine?chart=c_kpi")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_session.status(), StatusCode::UNAUTHORIZED);

    let viewer = create_principal_with_permissions(&pool, "dashboard:read").await;
    let cookie = session_cookie_for_user(&pool, viewer).await;
    let own = request_with_cookie(&router, "GET", "/api/alerts/mine?chart=c_kpi", &cookie).await;
    assert_eq!(own.status(), StatusCode::OK);
    let list = request_with_cookie(&router, "GET", "/api/alerts", &cookie).await;
    assert_eq!(list.status(), StatusCode::FORBIDDEN);
}

/// ADM-13 (D10.2), ADM-13 review round 1, B3:
/// `GET /api/notifications` is `RequiresAuth`, but a `dashboard:read`-only principal
/// gets empty `openAlerts` and `pendingApprovals` without error.
#[tokio::test]
async fn notifications_returns_empty_alerts_and_approvals_for_dashboard_read_principal() {
    let TestApp { router, pool } = spin_up().await;
    let viewer = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let cookie = session_cookie_for_user(&pool, viewer).await;

    let resp = request_with_cookie(&router, "GET", "/api/notifications", &cookie).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("parse json");
    assert_eq!(body["supported"], serde_json::json!(true));
    assert_eq!(body["openAlerts"], serde_json::json!([]));
    assert_eq!(body["pendingApprovals"], serde_json::json!([]));
}

/// ADM-13 (D10.3), ADM-13 review round 1, B3:
/// `GET /api/overview/alerts` requires alert:read or alert:write; a dashboard:read-only
/// principal gets 403, and an alert:read principal gets past the gate.
#[tokio::test]
async fn overview_alerts_refuses_dashboard_read_principal() {
    let TestApp { router, pool } = spin_up().await;
    let viewer = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let cookie = session_cookie_for_user(&pool, viewer).await;

    let resp = request_with_cookie(&router, "GET", "/api/overview/alerts", &cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let reader = common::create_principal_with_permissions(&pool, "alert:read").await;
    let cookie = session_cookie_for_user(&pool, reader).await;
    let allowed = request_with_cookie(&router, "GET", "/api/overview/alerts", &cookie).await;
    assert_ne!(allowed.status(), StatusCode::FORBIDDEN);
    assert_ne!(allowed.status(), StatusCode::UNAUTHORIZED);
}

/// SEC-67: the three overview alert state-change routes are `alert:write`
/// writes, while the list above stays readable with `alert:read` alone. Pin
/// the table rows and both sides of the gate on each route: no session is
/// 401, an `alert:read`-only principal is 403, and an `alert:write` principal
/// gets past the gate (the handler then returns 404 for the unknown id).
#[tokio::test]
async fn overview_alert_state_change_routes_require_alert_write() {
    let TestApp { router, pool } = spin_up().await;

    for (pattern, action) in [
        ("/api/overview/alerts/{id}/acknowledge", "acknowledge"),
        ("/api/overview/alerts/{id}/resolve", "resolve"),
        ("/api/overview/alerts/{id}/silence", "silence"),
    ] {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == "POST" && *p == pattern)
                .map(|(_, _, policy)| *policy),
            Some(Policy::RequiresPermission("alert:write")),
            "POST {pattern}"
        );

        let path = format!("/api/overview/alerts/sec67-unknown-id/{action}");

        // No session -> 401.
        let anonymous = request_with_cookie(&router, "POST", &path, "").await;
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED, "{path}");

        // `alert:read` may see the list but not change it -> 403.
        let reader = create_principal_with_permissions(&pool, "alert:read").await;
        let reader_cookie = session_cookie_for_user(&pool, reader).await;
        let denied = request_with_cookie(&router, "POST", &path, &reader_cookie).await;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN, "{path}");

        // `alert:write` gets past auth/authz. Silence needs a JSON body; the
        // unknown alert id then makes the handler answer 404.
        let writer = create_principal_with_permissions(&pool, "alert:write").await;
        let writer_cookie = session_cookie_for_user(&pool, writer).await;
        let allowed = if action == "silence" {
            request_with_cookie_and_body(
                &router,
                "POST",
                &path,
                &writer_cookie,
                br#"{"untilMinutes":60}"#.to_vec(),
            )
            .await
        } else {
            request_with_cookie(&router, "POST", &path, &writer_cookie).await
        };
        let status = allowed.status();
        assert!(
            status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN,
            "{path}: an alert:write principal must get past the gate, got {status}"
        );
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{path}: the handler returns 404 for an unknown alert id"
        );
    }
}
