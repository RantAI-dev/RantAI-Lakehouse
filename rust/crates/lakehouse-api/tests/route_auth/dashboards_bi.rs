use super::{
    Body, POLICY_TABLE, Policy, Request, ServiceExt, StatusCode, TestApp, Uuid,
    create_principal_with_permissions, request_with_cookie, request_with_cookie_and_body,
    session_cookie_for_user, spin_up,
};
use crate::common;

/// SEC-12: the two routes the embed work added are in `POLICY_TABLE` with the
/// policies the plan names, so the table-driven loops above walk them both
/// ways (a `dashboard:read`-only principal is refused on the withdrawal; the
/// frame answer is reachable with no credentials at all).
#[test]
fn the_sec12_embed_routes_are_registered_with_the_policies_the_plan_names() {
    let policy_of = |method: &str, path: &str| {
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == method && *p == path)
            .map(|(_, _, policy)| *policy)
    };
    assert_eq!(
        policy_of("POST", "/api/embed/frame"),
        Some(Policy::Public),
        "the frame answer is read by the console's proxy with only the embed token"
    );
    assert_eq!(
        policy_of("POST", "/api/dashboard/embed-revoke"),
        // BI-19 B2: "signed in" at the router, `manage` on the dashboard in the handler.
        Some(Policy::RequiresAuth),
        "withdrawing a token is a write"
    );
}

/// BI-16 part A (T8): the whole-result table export needs `dashboard:read` and
/// nothing more, and not the Query Studio permission. Asserted both ways: a
/// principal holding only `dashboard:read` gets past the gate, one holding only
/// `query:read` is refused.
#[tokio::test]
async fn the_table_export_needs_dashboard_read_and_not_query_read() {
    let TestApp { router, pool } = spin_up().await;
    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == "/api/dashboard/table-export")
            .map(|(_, _, policy)| *policy),
        // BI-19 part B1 (plan D8): "signed in" at the router, `dashboard:read`
        // or a rule in the handler (see `the_moved_dashboard_reads_are_refused_without_a_rule_and_pass_with_one`).
        Some(Policy::RequiresAuth)
    );
    let viewer = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let cookie = common::session_cookie_for_user(&pool, viewer).await;
    let resp = request_with_cookie(
        &router,
        "GET",
        "/api/dashboard/table-export?chart=x",
        &cookie,
    )
    .await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "a dashboard viewer must get past the gate, got {}",
        resp.status()
    );
    let analyst = common::create_principal_with_permissions(&pool, "query:read").await;
    let cookie = common::session_cookie_for_user(&pool, analyst).await;
    let resp = request_with_cookie(
        &router,
        "GET",
        "/api/dashboard/table-export?chart=x",
        &cookie,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// BI-1 (D6): the chart download needs `dashboard:read` and nothing more,
/// and not the Query Studio permission. Both ways, as for the table export.
#[tokio::test]
async fn the_chart_export_needs_dashboard_read_and_not_query_read() {
    let TestApp { router, pool } = spin_up().await;
    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == "/api/dashboard/chart-export")
            .map(|(_, _, policy)| *policy),
        // BI-19 part B1 (plan D8): "signed in" at the router, `dashboard:read`
        // or a rule in the handler (see `the_moved_dashboard_reads_are_refused_without_a_rule_and_pass_with_one`).
        Some(Policy::RequiresAuth)
    );
    let uri = "/api/dashboard/chart-export?chart=x&format=xlsx";
    let viewer = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let cookie = common::session_cookie_for_user(&pool, viewer).await;
    let resp = request_with_cookie(&router, "GET", uri, &cookie).await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "a dashboard viewer must get past the gate, got {}",
        resp.status()
    );
    let analyst = common::create_principal_with_permissions(&pool, "query:read").await;
    let cookie = common::session_cookie_for_user(&pool, analyst).await;
    let resp = request_with_cookie(&router, "GET", uri, &cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let resp = request_with_cookie(&router, "GET", uri, "").await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

/// BI-7: the join suggestions need `dashboard:read` and nothing more. Asserted
/// both ways: a principal holding only `dashboard:read` gets past the gate, one
/// holding only `query:read` is refused.
#[tokio::test]
async fn the_join_suggestions_need_dashboard_read_and_not_query_read() {
    let TestApp { router, pool } = spin_up().await;
    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == "/api/dashboard/join-suggestions")
            .map(|(_, _, policy)| *policy),
        // BI-19 B2: "signed in" at the router, the entry check in the handler.
        Some(Policy::RequiresAuth)
    );
    let uri = "/api/dashboard/join-suggestions?left=a&right=b";
    let viewer = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let cookie = common::session_cookie_for_user(&pool, viewer).await;
    let resp = request_with_cookie(&router, "GET", uri, &cookie).await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "a dashboard viewer must get past the gate, got {}",
        resp.status()
    );
    let analyst = common::create_principal_with_permissions(&pool, "query:read").await;
    let cookie = common::session_cookie_for_user(&pool, analyst).await;
    let resp = request_with_cookie(&router, "GET", uri, &cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// BI-10: hierarchies are read with `dashboard:read` and defined, changed and
/// deleted with `dashboard:write`. Asserted both ways for every method: a
/// reader gets past the gate on `GET` and is refused on the writes, a writer
/// gets past on all four, and a principal with neither is refused on all four.
#[tokio::test]
async fn hierarchies_are_read_with_dashboard_read_and_defined_with_dashboard_write() {
    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/dashboard/hierarchies?mart=m&id=x";
    let reader = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let reader = common::session_cookie_for_user(&pool, reader).await;
    let writer = common::create_principal_with_permissions(&pool, "dashboard:write").await;
    let writer = common::session_cookie_for_user(&pool, writer).await;
    let neither = common::create_principal_with_permissions(&pool, "query:read").await;
    let neither = common::session_cookie_for_user(&pool, neither).await;
    for (method, needs) in [
        ("GET", "dashboard:read"),
        ("POST", "dashboard:write"),
        ("PUT", "dashboard:write"),
        ("DELETE", "dashboard:write"),
    ] {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == "/api/dashboard/hierarchies")
                .map(|(_, _, policy)| *policy),
            // BI-19 part B1: the read is "signed in" plus the handler's entry check.
            Some(if needs == "dashboard:read" {
                Policy::RequiresAuth
            } else {
                Policy::RequiresPermission(needs)
            }),
            "{method}"
        );
        let allowed = if needs == "dashboard:read" {
            &reader
        } else {
            &writer
        };
        let refused = if needs == "dashboard:read" {
            &neither
        } else {
            &reader
        };
        let resp = request_with_cookie(&router, method, uri, allowed).await;
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
            "{method}: the right principal must get past the gate, got {}",
            resp.status()
        );
        let resp = request_with_cookie(&router, method, uri, refused).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method}");
        let resp = request_with_cookie(&router, method, uri, &neither).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} (neither)");
    }
}

/// BI-18 part C, part 2: history, the trash, the personal space, favourites,
/// recent items and search. Going back, restoring and creating the personal
/// space edit dashboards and need `dashboard:write` (restoring needs the
/// permission that deletes); everything else is read with `dashboard:read`.
/// Asserted both ways for every route: the right principal gets past the gate,
/// a principal holding only the other permission is refused, and so is one
/// holding neither.
#[tokio::test]
async fn history_trash_personal_space_favourites_and_search_have_the_right_permissions() {
    let TestApp { router, pool } = spin_up().await;
    let reader = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let reader = common::session_cookie_for_user(&pool, reader).await;
    let writer = common::create_principal_with_permissions(&pool, "dashboard:write").await;
    let writer = common::session_cookie_for_user(&pool, writer).await;
    let neither = common::create_principal_with_permissions(&pool, "query:read").await;
    let neither = common::session_cookie_for_user(&pool, neither).await;
    for (method, path, needs) in [
        ("GET", "/api/dashboard/versions", "dashboard:read"),
        ("POST", "/api/dashboard/versions/revert", "dashboard:write"),
        ("GET", "/api/dashboard/trash", "dashboard:read"),
        ("POST", "/api/dashboard/trash/restore", "dashboard:write"),
        ("GET", "/api/dashboard/shortcuts", "dashboard:read"),
        ("PUT", "/api/dashboard/favourites", "dashboard:read"),
        ("POST", "/api/dashboard/recent", "dashboard:read"),
        ("GET", "/api/dashboard/search", "dashboard:read"),
        ("POST", "/api/dashboard/personal", "dashboard:write"),
    ] {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == path)
                .map(|(_, _, policy)| *policy),
            // BI-19 B1/B2: the reads and the writes on a dashboard are "signed in" plus
            // the handler's check; only the personal space keeps a permission.
            Some(
                if needs == "dashboard:read" || path != "/api/dashboard/personal" {
                    Policy::RequiresAuth
                } else {
                    Policy::RequiresPermission(needs)
                }
            ),
            "{method} {path}"
        );
        let (allowed, other) = if needs == "dashboard:read" {
            (&reader, &writer)
        } else {
            (&writer, &reader)
        };
        let resp = request_with_cookie(&router, method, path, allowed).await;
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
            "{method} {path}: the right principal must get past the gate, got {}",
            resp.status()
        );
        // `dashboard:write` and `dashboard:read` are separate grants: neither
        // implies the other, so the other one is refused too.
        let resp = request_with_cookie(&router, method, path, other).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "{method} {path} (other)"
        );
        let resp = request_with_cookie(&router, method, path, &neither).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "{method} {path} (neither)"
        );
    }
}

/// `BI-18` part D (T1 and T2, feature R2 and `BI-18D-AC8`): reading reports (and their PDF) is
/// "signed in" at the router and `dashboard:read` (or a rule) in the handler;
/// writing them needs `dashboard:write` at the router. Asserted both ways for
/// every route: the right principal gets past the gate, the one holding only
/// the other permission is refused, and so is one holding neither.
#[tokio::test]
async fn report_routes_need_dashboard_read_to_read_and_dashboard_write_to_write() {
    let TestApp { router, pool } = spin_up().await;
    let reader = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let reader = common::session_cookie_for_user(&pool, reader).await;
    let writer = common::create_principal_with_permissions(&pool, "dashboard:write").await;
    let writer = common::session_cookie_for_user(&pool, writer).await;
    let neither = common::create_principal_with_permissions(&pool, "query:read").await;
    let neither = common::session_cookie_for_user(&pool, neither).await;
    let id = Uuid::new_v4();
    for (method, pattern, uri, needs) in [
        (
            "GET",
            "/api/dashboard/reports",
            "/api/dashboard/reports".to_owned(),
            "dashboard:read",
        ),
        (
            "POST",
            "/api/dashboard/reports",
            "/api/dashboard/reports".to_owned(),
            "dashboard:write",
        ),
        (
            "GET",
            "/api/dashboard/reports/{id}",
            format!("/api/dashboard/reports/{id}"),
            "dashboard:read",
        ),
        (
            "PUT",
            "/api/dashboard/reports/{id}",
            format!("/api/dashboard/reports/{id}"),
            "dashboard:write",
        ),
        (
            "DELETE",
            "/api/dashboard/reports/{id}",
            format!("/api/dashboard/reports/{id}"),
            "dashboard:write",
        ),
        (
            "GET",
            "/api/dashboard/reports/{id}/pdf",
            format!("/api/dashboard/reports/{id}/pdf"),
            "dashboard:read",
        ),
    ] {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == pattern)
                .map(|(_, _, policy)| *policy),
            Some(if needs == "dashboard:read" {
                Policy::RequiresAuth
            } else {
                Policy::RequiresPermission(needs)
            }),
            "{method} {pattern}"
        );
        let (allowed, other) = if needs == "dashboard:read" {
            (&reader, &writer)
        } else {
            (&writer, &reader)
        };
        let resp = request_with_cookie(&router, method, &uri, allowed).await;
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
            "{method} {uri}: the right principal must get past the gate, got {}",
            resp.status()
        );
        let resp = request_with_cookie(&router, method, &uri, other).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "{method} {uri} (other)"
        );
        let resp = request_with_cookie(&router, method, &uri, &neither).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "{method} {uri} (neither)"
        );
    }
}

/// `BI-72` (D3): `GET /api/dashboard/frame-check` needs `dashboard:read`, both
/// ways. A reader gets past the gate (the handler's own 400 for an address
/// off the content sites is not a refusal by the gate); a writer without
/// `dashboard:read` and a principal with neither are refused with 403.
#[tokio::test]
async fn frame_check_needs_dashboard_read_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    let reader = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let reader = common::session_cookie_for_user(&pool, reader).await;
    let writer = common::create_principal_with_permissions(&pool, "dashboard:write").await;
    let writer = common::session_cookie_for_user(&pool, writer).await;
    let neither = common::create_principal_with_permissions(&pool, "query:read").await;
    let neither = common::session_cookie_for_user(&pool, neither).await;
    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == "/api/dashboard/frame-check")
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresPermission("dashboard:read"))
    );
    let uri = "/api/dashboard/frame-check?url=https://status.example/";
    let resp = request_with_cookie(&router, "GET", uri, &reader).await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "a reader must get past the gate, got {}",
        resp.status()
    );
    for (who, cookie) in [("writer", &writer), ("neither", &neither)] {
        let resp = request_with_cookie(&router, "GET", uri, cookie).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{who}");
    }
    let anonymous = router
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
}

/// `BI-18` part D (T3, feature T4 and `BI-18D-AC8`): every template route
/// needs `dashboard:write`. Both ways: a writer gets past the gate, a reader
/// with `dashboard:read` alone is refused with 403, and so is one with neither.
#[tokio::test]
async fn template_routes_need_dashboard_write_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    let reader = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let reader = common::session_cookie_for_user(&pool, reader).await;
    let writer = common::create_principal_with_permissions(&pool, "dashboard:write").await;
    let writer = common::session_cookie_for_user(&pool, writer).await;
    let neither = common::create_principal_with_permissions(&pool, "query:read").await;
    let neither = common::session_cookie_for_user(&pool, neither).await;
    let id = Uuid::new_v4();
    for (method, pattern, uri) in [
        (
            "GET",
            "/api/dashboard/templates",
            "/api/dashboard/templates".to_owned(),
        ),
        (
            "POST",
            "/api/dashboard/templates",
            "/api/dashboard/templates".to_owned(),
        ),
        (
            "DELETE",
            "/api/dashboard/templates/{id}",
            format!("/api/dashboard/templates/{id}"),
        ),
        (
            "POST",
            "/api/dashboard/templates/{id}/use",
            format!("/api/dashboard/templates/{id}/use"),
        ),
    ] {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == pattern)
                .map(|(_, _, policy)| *policy),
            Some(Policy::RequiresPermission("dashboard:write")),
            "{method} {pattern}"
        );
        let resp = request_with_cookie(&router, method, &uri, &writer).await;
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
            "{method} {uri}: a writer must get past the gate, got {}",
            resp.status()
        );
        for (who, cookie) in [("reader", &reader), ("neither", &neither)] {
            let resp = request_with_cookie(&router, method, &uri, cookie).await;
            assert_eq!(
                resp.status(),
                StatusCode::FORBIDDEN,
                "{method} {uri} ({who})"
            );
        }
    }
}

/// BI-19 part B1 (plan D8): the reads a person needs to see a dashboard are
/// `RequiresAuth` at the router and refuse in the handler. Asserted both ways
/// for every moved row: a principal with no `dashboard:read` and no rule is
/// refused with 403 (as before the floor moved), one holding only
/// `dashboard:write` is refused too (it was never a way to read), and one with
/// no permission at all but a rule on one dashboard gets past the guard (what
/// follows is the unreachable `ClickHouse` of this harness, never 401/403).
#[tokio::test]
async fn the_moved_dashboard_reads_are_refused_without_a_rule_and_pass_with_one() {
    let TestApp { router, pool } = spin_up().await;
    let moved: [(&str, &str); 21] = [
        ("GET", "/api/dashboard"),
        ("GET", "/api/dashboard/boards"),
        ("GET", "/api/dashboard/folders"),
        ("GET", "/api/dashboard/versions?board=b1"),
        ("GET", "/api/dashboard/shortcuts"),
        ("PUT", "/api/dashboard/favourites"),
        ("POST", "/api/dashboard/recent"),
        ("GET", "/api/dashboard/search?q=a"),
        // BI-19 B1 review R4: a rule alone must name a tile / a dashboard.
        ("GET", "/api/dashboard/records?mart=m&chart=x"),
        ("GET", "/api/dashboard/values?mart=m&column=c&board=b1"),
        ("GET", "/api/dashboard/export"),
        ("GET", "/api/dashboard/table-export?chart=x"),
        ("GET", "/api/dashboard/chart-export?chart=x&format=xlsx"),
        ("GET", "/api/dashboard/export/pdf?board=b1"),
        ("GET", "/api/dashboard/fields"),
        ("GET", "/api/dashboard/metrics"),
        ("GET", "/api/dashboard/segments"),
        ("GET", "/api/dashboard/params"),
        ("GET", "/api/dashboard/calc-fields?mart=m"),
        ("GET", "/api/dashboard/hierarchies?mart=m"),
        // BI-19 B1 review R9: the Trash dialog works for a rule-only person.
        ("GET", "/api/dashboard/trash"),
    ];
    let nothing = common::create_principal_with_permissions(&pool, "query:read").await;
    let writer = common::create_principal_with_permissions(&pool, "dashboard:write").await;
    let ruled = common::create_principal_with_permissions(&pool, "query:read").await;
    lakehouse_store::dashboard_access::replace_item(
        &pool,
        "board",
        "b1",
        &[lakehouse_store::dashboard_access::NewRule {
            user_id: Some(ruled),
            role_id: None,
            level: "view".to_owned(),
        }],
        false,
        None,
    )
    .await
    .expect("give the principal view on one dashboard");
    for (method, uri) in moved {
        let path = uri.split('?').next().unwrap_or(uri);
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == path)
                .map(|(_, _, policy)| *policy),
            Some(Policy::RequiresAuth),
            "{method} {path}"
        );
        let anonymous = request_with_cookie(&router, method, uri, "").await;
        assert_eq!(
            anonymous.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {uri}"
        );
        for who in [nothing, writer] {
            let cookie = common::session_cookie_for_user(&pool, who).await;
            let resp = request_with_cookie(&router, method, uri, &cookie).await;
            assert_eq!(
                resp.status(),
                StatusCode::FORBIDDEN,
                "{method} {uri}: no dashboard:read and no rule"
            );
        }
        let cookie = common::session_cookie_for_user(&pool, ruled).await;
        let resp = request_with_cookie(&router, method, uri, &cookie).await;
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
            "{method} {uri}: a rule must get past the guard, got {}",
            resp.status()
        );
    }
}

/// BI-19 part B2 (plan D8): the write routes of a dashboard are `RequiresAuth`
/// at the router and judge the caller's level in the handler. Both ways for
/// every moved row: no session is 401; no permission and no rule is 403;
/// `dashboard:read` alone (view) is 403 on every write; a rule giving `edit`
/// is past the guard on the edit rows and still 403 on the manage rows; a rule
/// giving `manage` is past on all (what follows is the harness's unreachable
/// `ClickHouse`, never 401 or 403).
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "the table of moved rows is the test; splitting it would hide a row from one of the four checks"
)]
async fn the_moved_dashboard_writes_need_edit_or_manage_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    // (method, uri, body, needs manage)
    let moved: [(&str, &str, &str, bool); 16] = [
        ("POST", "/api/dashboard/specs", r#"{"board":"b1"}"#, false),
        // BI-19 part D (plan D14): importing a dashboard file is creating one.
        (
            "POST",
            "/api/dashboard/import/preview",
            r#"{"file":{}}"#,
            false,
        ),
        ("POST", "/api/dashboard/import", r#"{"file":{}}"#, false),
        (
            "PUT",
            "/api/dashboard/specs",
            r#"{"id":"c1","board":"b1"}"#,
            false,
        ),
        ("DELETE", "/api/dashboard/specs?id=c1", "", false),
        ("POST", "/api/dashboard/boards", r#"{"name":"x"}"#, false),
        (
            "PUT",
            "/api/dashboard/boards",
            r#"{"id":"b1","name":"x"}"#,
            false,
        ),
        ("DELETE", "/api/dashboard/boards?id=b1", "", true),
        (
            "POST",
            "/api/dashboard/versions/revert",
            r#"{"board":"b1","version":1}"#,
            false,
        ),
        (
            "POST",
            "/api/dashboard/trash/restore",
            r#"{"kind":"chart","id":"c1"}"#,
            false,
        ),
        ("GET", "/api/dashboard/public-link?board=b1", "", true),
        (
            "PUT",
            "/api/dashboard/public-link",
            r#"{"board":"b1"}"#,
            true,
        ),
        ("DELETE", "/api/dashboard/public-link?board=b1", "", true),
        ("GET", "/api/dashboard/embed-info?board=b1", "", true),
        (
            "PUT",
            "/api/dashboard/embed-settings",
            r#"{"board":"b1","filterModes":{}}"#,
            true,
        ),
        (
            "POST",
            "/api/dashboard/embed-revoke",
            r#"{"board":"b1","token":"t"}"#,
            true,
        ),
    ];
    let nothing = common::create_principal_with_permissions(&pool, "query:read").await;
    let viewer = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let editor = common::create_principal_with_permissions(&pool, "query:read").await;
    let manager = common::create_principal_with_permissions(&pool, "query:read").await;
    for (who, level, board) in [(editor, "edit", "b1"), (manager, "manage", "b2")] {
        lakehouse_store::dashboard_access::replace_item(
            &pool,
            "board",
            board,
            &[lakehouse_store::dashboard_access::NewRule {
                user_id: Some(who),
                role_id: None,
                level: level.to_owned(),
            }],
            false,
            None,
        )
        .await
        .expect("give the principal a level on one dashboard");
    }
    for (method, uri, body, manage) in moved {
        let path = uri.split('?').next().unwrap_or(uri);
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == path)
                .map(|(_, _, policy)| *policy),
            Some(Policy::RequiresAuth),
            "{method} {path}"
        );
        let send = |cookie: String| {
            let router = router.clone();
            async move {
                request_with_cookie_and_body(
                    &router,
                    method,
                    uri,
                    &cookie,
                    body.as_bytes().to_vec(),
                )
                .await
                .status()
            }
        };
        assert_eq!(
            send(String::new()).await,
            StatusCode::UNAUTHORIZED,
            "{method} {uri}"
        );
        for who in [nothing, viewer] {
            let cookie = common::session_cookie_for_user(&pool, who).await;
            assert_eq!(
                send(cookie).await,
                StatusCode::FORBIDDEN,
                "{method} {uri}: no write level"
            );
        }
        let cookie = common::session_cookie_for_user(&pool, editor).await;
        let status = send(cookie).await;
        if manage {
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{method} {uri}: edit is not manage"
            );
        } else {
            assert!(
                status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN,
                "{method} {uri}: edit must get past the guard, got {status}"
            );
        }
        let cookie = common::session_cookie_for_user(&pool, manager).await;
        let status = send(cookie).await;
        assert!(
            status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN,
            "{method} {uri}: manage must get past the guard, got {status}"
        );
    }
}

/// BI-19 part B1 (plan D10): the permissions routes are `RequiresAuth` at the
/// router and "manage on the item" in the handler. Both ways: no session is
/// 401, no `dashboard:read` and no rule is 403, and a principal holding
/// `dashboard:read` + `dashboard:write` (manage on every unrestricted item) is
/// past the guard (what follows is the harness's unreachable `ClickHouse`).
#[tokio::test]
async fn the_access_routes_need_manage_on_the_item_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/dashboard/access?kind=board&id=b1";
    let manager =
        common::create_principal_with_permissions(&pool, "dashboard:read, dashboard:write").await;
    let nobody = common::create_principal_with_permissions(&pool, "query:read").await;
    for method in ["GET", "PUT"] {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == "/api/dashboard/access")
                .map(|(_, _, policy)| *policy),
            Some(Policy::RequiresAuth),
            "{method}"
        );
        let anonymous = request_with_cookie(&router, method, uri, "").await;
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED, "{method}");
        let cookie = common::session_cookie_for_user(&pool, nobody).await;
        let body = br#"{"kind":"board","id":"b1","rules":[],"restricted":false}"#.to_vec();
        let resp = request_with_cookie_and_body(&router, method, uri, &cookie, body.clone()).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} (nobody)");
        let cookie = common::session_cookie_for_user(&pool, manager).await;
        let resp = request_with_cookie_and_body(&router, method, uri, &cookie, body).await;
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
            "{method}: a manager must get past the guard, got {}",
            resp.status()
        );
    }
}

/// BI-11: parameters are read with `dashboard:read` and defined, changed and
/// deleted with `dashboard:write`. Asserted both ways for every method: a
/// reader gets past the gate on `GET` and is refused on the writes, a writer
/// gets past on all four, and a principal with neither is refused on all four.
#[tokio::test]
async fn parameters_are_read_with_dashboard_read_and_defined_with_dashboard_write() {
    let TestApp { router, pool } = spin_up().await;
    let uri = "/api/dashboard/params?id=x";
    let reader = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let reader = common::session_cookie_for_user(&pool, reader).await;
    let writer = common::create_principal_with_permissions(&pool, "dashboard:write").await;
    let writer = common::session_cookie_for_user(&pool, writer).await;
    let neither = common::create_principal_with_permissions(&pool, "query:read").await;
    let neither = common::session_cookie_for_user(&pool, neither).await;
    for (method, needs) in [
        ("GET", "dashboard:read"),
        ("POST", "dashboard:write"),
        ("PUT", "dashboard:write"),
        ("DELETE", "dashboard:write"),
    ] {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == "/api/dashboard/params")
                .map(|(_, _, policy)| *policy),
            // BI-19 part B1: the read is "signed in" plus the handler's entry check.
            Some(if needs == "dashboard:read" {
                Policy::RequiresAuth
            } else {
                Policy::RequiresPermission(needs)
            }),
            "{method}"
        );
        let allowed = if needs == "dashboard:read" {
            &reader
        } else {
            &writer
        };
        let refused = if needs == "dashboard:read" {
            &neither
        } else {
            &reader
        };
        let resp = request_with_cookie(&router, method, uri, allowed).await;
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
            "{method}: the right principal must get past the gate, got {}",
            resp.status()
        );
        let resp = request_with_cookie(&router, method, uri, refused).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method}");
        let resp = request_with_cookie(&router, method, uri, &neither).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} (neither)");
    }
}

/// BI-1 review fix (SHOULD-FIX) R8: the PDF route needs `dashboard:read` and
/// nothing more, and not the Query Studio permission; both ways, as for the
/// chart download.
#[tokio::test]
async fn the_pdf_export_needs_dashboard_read_and_not_query_read() {
    let TestApp { router, pool } = spin_up().await;
    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "GET" && *p == "/api/dashboard/export/pdf")
            .map(|(_, _, policy)| *policy),
        // BI-19 part B1 (plan D8): "signed in" at the router, `dashboard:read`
        // or a rule in the handler (see `the_moved_dashboard_reads_are_refused_without_a_rule_and_pass_with_one`).
        Some(Policy::RequiresAuth)
    );
    let uri = "/api/dashboard/export/pdf?board=x";
    let viewer = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let cookie = common::session_cookie_for_user(&pool, viewer).await;
    let resp = request_with_cookie(&router, "GET", uri, &cookie).await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "a dashboard viewer must get past the gate, got {}",
        resp.status()
    );
    let analyst = common::create_principal_with_permissions(&pool, "query:read").await;
    let cookie = common::session_cookie_for_user(&pool, analyst).await;
    let resp = request_with_cookie(&router, "GET", uri, &cookie).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let resp = request_with_cookie(&router, "GET", uri, "").await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

/// `RPT-1` (D7): every scheduled-report route needs `dashboard:read` and nothing
/// less or other, asserted both ways: no session is 401, a principal without it
/// is 403, a dashboard viewer gets past the gate (the handler's own owner and
/// download rules are in `report_routes.rs`).
#[tokio::test]
async fn the_report_routes_need_dashboard_read_both_ways() {
    let TestApp { router, pool } = spin_up().await;
    let routes: Vec<(&str, &str)> = POLICY_TABLE
        .iter()
        .filter(|(_, p, _)| p.starts_with("/api/reports/"))
        .map(|(m, p, policy)| {
            // BI-19 B2 (D10, PR #250 CI): the picker is `RequiresAuth` at the
            // router because the People panel asks it with `roles=1` for a
            // caller who manages a dashboard by a rule alone; its handler still
            // asks `dashboard:read` and the download right for the report
            // picker, which the loop below proves (analyst 403, viewer past).
            let expected = if *p == "/api/reports/recipients" {
                Policy::RequiresAuth
            } else {
                Policy::RequiresPermission("dashboard:read")
            };
            assert_eq!(*policy, expected, "{m} {p}");
            (*m, *p)
        })
        .collect();
    assert_eq!(
        routes.len(),
        8,
        "the seven subscription routes and the picker"
    );
    let viewer = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let viewer_cookie = common::session_cookie_for_user(&pool, viewer).await;
    let analyst = common::create_principal_with_permissions(&pool, "query:read").await;
    let analyst_cookie = common::session_cookie_for_user(&pool, analyst).await;
    for (method, path) in routes {
        let uri = path.replace("{id}", "00000000-0000-0000-0000-000000000000");
        let none = request_with_cookie(&router, method, &uri, "").await;
        assert_eq!(none.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
        let refused = request_with_cookie(&router, method, &uri, &analyst_cookie).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{method} {uri}");
        let through = request_with_cookie(&router, method, &uri, &viewer_cookie).await;
        assert!(
            through.status() != StatusCode::UNAUTHORIZED
                && through.status() != StatusCode::FORBIDDEN,
            "{method} {uri} got {}",
            through.status()
        );
    }
}

/// `BI-19` part A (D4, D5): the three link-management routes are in
/// `POLICY_TABLE` as `dashboard:write` and the unlock route as public, and the
/// gate agrees both ways: no session is 401, `dashboard:read` alone is 403,
/// `dashboard:write` gets past, and a visitor with no session reaches the
/// public routes (the handler then says 404, never 401 or 403).
#[tokio::test]
async fn the_public_link_routes_are_gated_in_both_directions() {
    let TestApp { router, pool } = spin_up().await;
    let policy_of = |method: &str, path: &str| {
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == method && *p == path)
            .map(|(_, _, policy)| *policy)
    };
    let managed = [
        ("GET", "/api/dashboard/public-link?board=b_x"),
        ("PUT", "/api/dashboard/public-link"),
        ("DELETE", "/api/dashboard/public-link?board=b_x"),
    ];
    for (method, uri) in managed {
        let pattern = uri.split('?').next().unwrap();
        assert_eq!(
            policy_of(method, pattern),
            // BI-19 B2: "signed in" at the router, `manage` on the dashboard in the handler.
            Some(Policy::RequiresAuth),
            "{method} {pattern}"
        );
        let reader = create_principal_with_permissions(&pool, "dashboard:read").await;
        let cookie = session_cookie_for_user(&pool, reader).await;
        let resp = request_with_cookie(&router, method, uri, &cookie).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} read-only");
        let writer = create_principal_with_permissions(&pool, "dashboard:write").await;
        let cookie = session_cookie_for_user(&pool, writer).await;
        let resp = request_with_cookie(&router, method, uri, &cookie).await;
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
            "{method} writer got {}",
            resp.status()
        );
        let resp = request_with_cookie(&router, method, uri, "").await;
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{method} anonymous"
        );
    }
    assert_eq!(
        policy_of("POST", "/api/public/dashboard/{token}/unlock"),
        Some(Policy::Public)
    );
    for (method, uri) in [
        ("POST", "/api/public/dashboard/p_nothing/unlock"),
        ("GET", "/api/public/dashboard/p_nothing"),
    ] {
        let resp = request_with_cookie(&router, method, uri, "").await;
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
            "{method} {uri} anonymous got {}",
            resp.status()
        );
    }
}

/// `BI-19` part E (D15): the six comment routes are in `POLICY_TABLE` as
/// "signed in" (the level is the dashboard's, checked in the handler), and the
/// gate agrees both ways: no session is 401, a person with neither
/// `dashboard:read` nor a rule is 403, and `dashboard:read` gets past the gate
/// (the handler then answers for the dashboard, never 401 or 403).
#[tokio::test]
async fn the_comment_routes_are_gated_in_both_directions() {
    let TestApp { router, pool } = spin_up().await;
    let id = "00000000-0000-0000-0000-000000000001";
    let comment_routes = [
        (
            "GET",
            "/api/dashboard/comments",
            "/api/dashboard/comments?board=b_x",
        ),
        ("POST", "/api/dashboard/comments", "/api/dashboard/comments"),
        (
            "GET",
            "/api/dashboard/comments/people",
            "/api/dashboard/comments/people?board=b_x",
        ),
        (
            "POST",
            "/api/dashboard/comments/mentions/read",
            "/api/dashboard/comments/mentions/read",
        ),
        (
            "PUT",
            "/api/dashboard/comments/{id}",
            "/api/dashboard/comments/00000000-0000-0000-0000-000000000001",
        ),
        (
            "DELETE",
            "/api/dashboard/comments/{id}",
            "/api/dashboard/comments/00000000-0000-0000-0000-000000000001",
        ),
    ];
    let nothing = create_principal_with_permissions(&pool, "query:read").await;
    let reader = create_principal_with_permissions(&pool, "dashboard:read").await;
    for (method, pattern, uri) in comment_routes {
        assert_eq!(
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == pattern)
                .map(|(_, _, policy)| *policy),
            Some(Policy::RequiresAuth),
            "{method} {pattern}"
        );
        let body = format!("{{\"board\":\"b_x\",\"body\":\"hi\",\"id\":\"{id}\"}}");
        let send = |cookie: String| {
            let router = router.clone();
            let body = body.clone();
            async move {
                request_with_cookie_and_body(&router, method, uri, &cookie, body.into_bytes())
                    .await
                    .status()
            }
        };
        assert_eq!(
            send(String::new()).await,
            StatusCode::UNAUTHORIZED,
            "{method} {uri}"
        );
        let cookie = session_cookie_for_user(&pool, nothing).await;
        let status = send(cookie).await;
        // The mark-read route belongs to the caller alone, so it has no
        // dashboard to refuse on; every other route is refused for them.
        if pattern.ends_with("/mentions/read") {
            assert!(
                status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN,
                "{method} {uri}: {status}"
            );
        } else {
            assert!(
                status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND,
                "{method} {uri}: no access got {status}"
            );
        }
        let cookie = session_cookie_for_user(&pool, reader).await;
        let status = send(cookie).await;
        assert!(
            status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN,
            "{method} {uri}: reader got {status}"
        );
    }
}

/// `BI-26` (D5, D8): the values route is public (the signed token is the
/// credential: with no token it answers 400, never 401 or 403, and nothing is
/// read), and the settings route is `dashboard:write`: no session is 401,
/// `dashboard:read` alone is 403, `dashboard:write` gets past the gate.
#[tokio::test]
async fn the_embed_values_and_settings_routes_are_gated_in_both_directions() {
    let TestApp { router, pool } = spin_up().await;
    let policy_of = |method: &str, path: &str| {
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == method && *p == path)
            .map(|(_, _, policy)| *policy)
    };
    assert_eq!(policy_of("POST", "/api/embed/values"), Some(Policy::Public));
    let resp =
        request_with_cookie_and_body(&router, "POST", "/api/embed/values", "", b"{}".to_vec())
            .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let path = "/api/dashboard/embed-settings";
    assert_eq!(
        policy_of("PUT", path),
        // BI-19 B2: `manage` on the dashboard, in the handler.
        Some(Policy::RequiresAuth)
    );
    let body = br#"{"board":"b_x","filterModes":{}}"#.to_vec();
    let resp = request_with_cookie_and_body(&router, "PUT", path, "", body.clone()).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let reader = create_principal_with_permissions(&pool, "dashboard:read").await;
    let cookie = session_cookie_for_user(&pool, reader).await;
    let resp = request_with_cookie_and_body(&router, "PUT", path, &cookie, body.clone()).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let writer = create_principal_with_permissions(&pool, "dashboard:write").await;
    let cookie = session_cookie_for_user(&pool, writer).await;
    let resp = request_with_cookie_and_body(&router, "PUT", path, &cookie, body).await;
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED && resp.status() != StatusCode::FORBIDDEN,
        "a writer got {}",
        resp.status()
    );
}

/// BI-19 B1 review R2/R9 + `SEC-104` (`LH-BI-58-04`):
/// `POST /api/dashboard/specs/preview` is "signed in" at the router. A drill
/// goes through the resolved viewer (a Dashboard Viewer or a rule is enough);
/// any other preview reads any table and needs the right to author a chart in
/// the handler: `dashboard:write` or an `edit` rule, never `dashboard:read`
/// alone.
#[tokio::test]
async fn the_spec_preview_lets_a_viewer_drill_and_an_author_preview_anything() {
    let TestApp { router, pool } = spin_up().await;
    assert_eq!(
        POLICY_TABLE
            .iter()
            .find(|(m, p, _)| *m == "POST" && *p == "/api/dashboard/specs/preview")
            .map(|(_, _, policy)| *policy),
        Some(Policy::RequiresAuth)
    );
    let nothing = common::create_principal_with_permissions(&pool, "query:read").await;
    let viewer = common::create_principal_with_permissions(&pool, "dashboard:read").await;
    let ruled = common::create_principal_with_permissions(&pool, "query:read").await;
    let editor = common::create_principal_with_permissions(&pool, "query:read").await;
    let writer = common::create_principal_with_permissions(&pool, "dashboard:write").await;
    lakehouse_store::dashboard_access::replace_item(
        &pool,
        "board",
        "b1",
        &[
            lakehouse_store::dashboard_access::NewRule {
                user_id: Some(ruled),
                role_id: None,
                level: "view".to_owned(),
            },
            lakehouse_store::dashboard_access::NewRule {
                user_id: Some(editor),
                role_id: None,
                level: "edit".to_owned(),
            },
        ],
        false,
        None,
    )
    .await
    .expect("give the principals rules on one dashboard");
    let post = |cookie: String, body: &'static str| {
        let router = router.clone();
        async move {
            router
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/dashboard/specs/preview")
                        .header("cookie", cookie)
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        }
    };
    let drill = r#"{"drillOf":"c1","level":1}"#;
    let plain = r#"{"title":"t","kind":"bar","mart":"m"}"#;
    let nobody = common::session_cookie_for_user(&pool, nothing).await;
    let viewer = common::session_cookie_for_user(&pool, viewer).await;
    let guest = common::session_cookie_for_user(&pool, ruled).await;
    let editor = common::session_cookie_for_user(&pool, editor).await;
    let writer = common::session_cookie_for_user(&pool, writer).await;
    // No permission and no rule: refused before anything is read.
    assert_eq!(post(nobody.clone(), drill).await, StatusCode::FORBIDDEN);
    assert_eq!(post(nobody, plain).await, StatusCode::FORBIDDEN);
    // `SEC-104`: a Dashboard Viewer drills a saved chart but cannot run an
    // ad-hoc preview.
    assert_eq!(post(viewer.clone(), plain).await, StatusCode::FORBIDDEN);
    let status = post(viewer, drill).await;
    assert!(
        status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN,
        "a viewer's drill must get past the guard, got {status}"
    );
    // A rule alone: a `view` rule can drill but not preview ad hoc; an `edit`
    // rule can do both, as can `dashboard:write`.
    assert_eq!(post(guest.clone(), plain).await, StatusCode::FORBIDDEN);
    let status = post(guest, drill).await;
    assert!(
        status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN,
        "a drill must get past the guard, got {status}"
    );
    for cookie in [editor, writer] {
        let status = post(cookie, plain).await;
        assert!(
            status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN,
            "an author must get past the guard, got {status}"
        );
    }
}
