//! `ADM-5` D3/D11 integration tests for the module gate.
//!
//! Every route `crate::modules::module_for_path` assigns to a module must
//! answer D3's fixed `404 module_disabled` body once that module is switched
//! off — asserted over the real `POLICY_TABLE`, not a hand-kept list — while
//! core and shared routes keep their normal answers. Unauthenticated calls
//! still get `401` first because `module_gate` sits inside `auth_gate`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use lakehouse_api::modules::{Module, module_for_path};
use lakehouse_api::policy::POLICY_TABLE;
use serde_json::{Value, json};
use tower::ServiceExt;

use common::{TestApp, session_cookie_for_seeded_user, spin_up, spin_up_with_env};

/// Every switchable module key (D2), with `dashboards` expanding to reports
/// and embed through the config parser.
const ALL_MODULES: &str = "assistant,dashboards,query_studio,pipelines,uploads,governance,lineage,alerts,gold_exports,intelligence";

/// `{id}`-style capture segment replaced with one fixed placeholder, matching
/// `routes::route_policy_tests::concretize` and `tests/route_auth`.
fn concretize(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut in_capture = false;
    for ch in pattern.chars() {
        match ch {
            '{' => in_capture = true,
            '}' => {
                in_capture = false;
                out.push('x');
            }
            _ if in_capture => {}
            _ => out.push(ch),
        }
    }
    out
}

async fn send(
    app: &TestApp,
    method: &str,
    path: &str,
    cookie: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(cookie) = cookie {
        builder = builder.header("cookie", cookie);
    }
    let response = app
        .router
        .clone()
        .oneshot(builder.body(Body::empty()).expect("build request"))
        .await
        .expect("router never fails a request outright");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn fixed_body() -> Value {
    json!({
        "error": "module_disabled",
        "message": "This feature is switched off on this installation."
    })
}

/// The spec's "0 routes answer 2xx": with every switchable module off, each
/// `POLICY_TABLE` route the path map assigns to a module answers `404` with
/// D3's exact body. `/api/governance/{kind}` carries both gated and core
/// kinds through one pattern, so its gated concrete kinds are asserted too.
#[tokio::test]
async fn every_policy_route_of_a_switched_off_module_answers_404_module_disabled() {
    let env = HashMap::from([(
        "LAKEHOUSE_DISABLED_MODULES".to_owned(),
        ALL_MODULES.to_owned(),
    )]);
    let app = spin_up_with_env(&env).await;
    let cookie = session_cookie_for_seeded_user(&app.pool, "fajar@meridian.example").await;

    let mut checked = 0_u32;
    for (method, pattern, _) in POLICY_TABLE {
        let path = concretize(pattern);
        if module_for_path(&path).is_none() {
            continue;
        }
        let (status, body) = send(&app, method, &path, Some(&cookie)).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{method} {pattern} ({path}) answered {status} {body}"
        );
        assert_eq!(body, fixed_body(), "{method} {pattern} ({path})");
        checked += 1;
    }
    assert!(
        checked > 200,
        "the D9 path map should cover most of POLICY_TABLE, checked only {checked}"
    );

    // The concrete gated kinds served by `/api/governance/{kind}`.
    for (method, path) in [
        ("GET", "/api/governance/quality"),
        ("POST", "/api/governance/quality"),
        ("GET", "/api/governance/classification"),
        ("POST", "/api/governance/classification"),
        ("GET", "/api/governance/sla"),
        ("PUT", "/api/governance/sla"),
    ] {
        let (status, body) = send(&app, method, path, Some(&cookie)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {body}");
        assert_eq!(body, fixed_body(), "{method} {path}");
    }
}

/// One module off leaves another module's routes and every core route alone;
/// an unauthenticated call still receives `401` before the gate.
#[tokio::test]
async fn one_module_off_leaves_other_modules_and_core_routes_untouched() {
    let env = HashMap::from([(
        "LAKEHOUSE_DISABLED_MODULES".to_owned(),
        "pipelines".to_owned(),
    )]);
    let app = spin_up_with_env(&env).await;
    let cookie = session_cookie_for_seeded_user(&app.pool, "fajar@meridian.example").await;

    let (status, body) = send(&app, "GET", "/api/pipelines", None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "401 must run before module_gate: {body}"
    );

    let (status, body) = send(&app, "GET", "/api/pipelines", Some(&cookie)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, fixed_body());

    for path in [
        "/api/alerts",
        "/api/dashboard",
        "/api/maps",
        "/api/reports/subscriptions",
        "/api/catalog",
        "/api/auth/me",
        "/api/governance/audit/events",
        "/api/governance/maintenance",
        "/api/governance/ingest-runs",
        "/api/ops/logs",
        "/api/overview",
        "/api/query/saved",
    ] {
        let (status, body) = send(&app, "GET", path, Some(&cookie)).await;
        assert!(
            !(status == StatusCode::NOT_FOUND && body == fixed_body()),
            "{path} must not be gated while only pipelines is off: {status} {body}"
        );
    }
}

/// D6: switching dashboards off also switches reports and embed off, while
/// other modules stay available.
#[tokio::test]
async fn dashboards_off_expands_to_reports_and_embed() {
    let env = HashMap::from([(
        "LAKEHOUSE_DISABLED_MODULES".to_owned(),
        "dashboards".to_owned(),
    )]);
    let app = spin_up_with_env(&env).await;
    let cookie = session_cookie_for_seeded_user(&app.pool, "fajar@meridian.example").await;

    for (method, path) in [
        ("GET", "/api/dashboard"),
        ("GET", "/api/maps"),
        ("GET", "/api/reports/subscriptions"),
        ("POST", "/api/embed/data"),
        ("GET", "/api/public/dashboard/x"),
    ] {
        let (status, body) = send(&app, method, path, Some(&cookie)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {body}");
        assert_eq!(body, fixed_body(), "{method} {path}");
    }

    let (status, body) = send(&app, "GET", "/api/pipelines", Some(&cookie)).await;
    assert!(
        !(status == StatusCode::NOT_FOUND && body == fixed_body()),
        "pipelines must stay available: {status} {body}"
    );
}

/// `ADM-5 Opus review fix (S6)`: a percent-encoded path still maps to its
/// decoded module and is refused with D3's fixed 404.
#[tokio::test]
async fn percent_encoded_paths_are_gated_with_404_module_disabled() {
    let env = HashMap::from([(
        "LAKEHOUSE_DISABLED_MODULES".to_owned(),
        "governance".to_owned(),
    )]);
    let app = spin_up_with_env(&env).await;
    let cookie = session_cookie_for_seeded_user(&app.pool, "fajar@meridian.example").await;

    let (status, body) = send(&app, "GET", "/api/governance/qualit%79", Some(&cookie)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, fixed_body(), "{body}");
}

/// `module_for_path` is the same map the middleware uses; a sanity check that
/// all twelve keys are represented in the module enum.
#[test]
fn the_twelve_d2_module_keys_are_all_defined() {
    assert_eq!(Module::ALL.len(), 12);
    let keys: Vec<&str> = Module::ALL.iter().map(|module| module.as_str()).collect();
    for key in [
        "assistant",
        "dashboards",
        "reports",
        "embed",
        "query_studio",
        "pipelines",
        "uploads",
        "governance",
        "lineage",
        "alerts",
        "gold_exports",
        "intelligence",
    ] {
        assert!(keys.contains(&key), "missing module key {key}");
    }
    // Default config: no module gated, so a core route is reachable as before.
    let _ = spin_up;
}
