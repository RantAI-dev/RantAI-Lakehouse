//! HTTP-level authorization tests, driven entirely by
//! `lakehouse_api::policy::POLICY_TABLE` — Phase 3a.
//!
//! # Why driven from the table, not hand-written per route
//!
//! `lakehouse_api::routes::route_policy_tests` (in-crate, `src/routes/mod.rs`)
//! already proves, against the real router, that every table entry is
//! mounted and that presenting NO credentials at all yields exactly the
//! policy-appropriate refusal (`Policy::Public` never 401/403,
//! `Policy::RequiresAuth`/`Policy::RequiresPermission` always 401). What is
//! missing — and what this file adds — is the other two-thirds of the
//! authz contract the task brief calls out as "the most valuable set":
//! a real, authenticated-but-under-permissioned principal must be refused
//! (403) on every `Policy::RequiresPermission` route, and a real,
//! correctly-permissioned principal must never be refused (401/403) on
//! ANY route.
//!
//! Looping `POLICY_TABLE` itself (rather than writing ~120 individual test
//! functions) is deliberate: a route added to `routes::router` with a
//! matching `POLICY_TABLE` entry is automatically covered by both loops
//! below the moment it exists — nothing here needs updating. A route added
//! WITHOUT a table entry is caught by the deny-by-default regression in
//! `src/routes/mod.rs` instead (a 500, not a 401/403, so it would not
//! silently blend into either loop's counts here).
//!
//! # What "not 401/403" does and doesn't prove
//!
//! For a correctly-permissioned request, this file only ever asserts the
//! response is NOT 401/403 — never a specific 2xx body. Almost every
//! handler beyond the auth gate itself calls `ClickHouse`, `Dagster`, or
//! the LLM, which `tests/common::spin_up` deliberately points at
//! `127.0.0.1:1` (an instantly-refused connection, never a real or even a
//! reachable host — see that module's doc comment). Such a handler
//! legitimately answers 500/502/503, and that is fine: what this file
//! exists to catch is authorization being wrong, not an unrelated
//! downstream outage. `tests/parity.rs` (out of scope for this phase) is
//! what proves response bodies against real backends.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use lakehouse_api::policy::{POLICY_TABLE, Policy};
use tower::ServiceExt;

use common::{
    TestApp, create_principal_with_permissions, create_zero_permission_principal,
    session_cookie_for_seeded_user, session_cookie_for_user, spin_up, spin_up_with_env,
};
use sqlx::PgPool;
use uuid::Uuid;

/// Look up the seeded `fajar@meridian.example` (Platform Admin) user id
/// once, so each loop iteration below can mint a FRESH session for it.
async fn platform_admin_user_id(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT id FROM app_user WHERE email = 'fajar@meridian.example'")
        .fetch_one(pool)
        .await
        .expect("seeded fajar@meridian.example (0002_seed_identity.sql)")
}

/// `{id}`/`{token}`/`{kind}`/`{runId}` — any `{...}` capture segment —
/// substituted with a fixed placeholder so the concrete request resolves
/// to the exact route pattern the table names. Mirrors
/// `routes::route_policy_tests::concretize` exactly (kept as a separate
/// copy: that one is `crate`-private to the binary's own test module and
/// cannot be reused from here).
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

async fn request_with_cookie(
    app: &axum::Router,
    method: &str,
    path: &str,
    cookie: &str,
) -> axum::http::Response<Body> {
    app.clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("cookie", cookie)
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright")
}

/// [`request_with_cookie`] with a JSON body, for routes whose handler needs
/// one to get past the auth gate. The auth gate runs first, so the body is
/// only ever read by a handler that has already been let in.
async fn request_with_cookie_and_body(
    app: &axum::Router,
    method: &str,
    path: &str,
    cookie: &str,
    body: Vec<u8>,
) -> axum::http::Response<Body> {
    app.clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("cookie", cookie)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright")
}

/// Every `(method, pattern)` the route sources register, deduped and sorted.
///
/// This walks every `.rs` file under `src/routes/` rather than reading one
/// file: registrations move into per-feature modules in a later step, and a
/// single-file `include_str!` would silently stop seeing them after that move.
fn registered_routes() -> Vec<(String, String)> {
    // The extractor is applied to one source file at a time; its mechanics are
    // unchanged from the single-file version this replaced.
    fn parse_source(src: &str, registered: &mut Vec<(String, String)>) {
        // Strip comment lines first. The route sources' own doc comments (in
        // particular `routes/mod.rs`) contain a worked example of a
        // deliberately-unclassified route (`/api/__throwaway`), which a naive
        // scan reports as a real registration.
        let code: String = src
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");

        let mut rest = code.as_str();
        while let Some(at) = rest.find(".route(") {
            rest = &rest[at + ".route(".len()..];
            // The pattern is the first string literal in the call.
            let Some(open) = rest.find('"') else { break };
            let Some(close) = rest[open + 1..].find('"') else {
                break;
            };
            let pattern = &rest[open + 1..open + 1 + close];
            // Only the routes this file cares about: the `/api/*` surface and
            // the two health routes (`/health` and, since REL-2 decision D7,
            // `/health/ready` — the readiness probe is public too, so it must
            // be classified like every other route).
            if !pattern.starts_with("/api/") && pattern != "/health" && pattern != "/health/ready" {
                continue;
            }
            // Method handlers appear between the pattern and the closing paren
            // of this `.route(` call; a following `.route(` bounds the search.
            let tail = &rest[open + 1 + close..];
            let bound = tail.find(".route(").unwrap_or(tail.len());
            let handlers = &tail[..bound];
            for (needle, method) in [
                ("get(", "GET"),
                ("post(", "POST"),
                ("put(", "PUT"),
                ("patch(", "PATCH"),
                ("delete(", "DELETE"),
            ] {
                if handlers.contains(needle) {
                    registered.push((method.to_owned(), pattern.to_owned()));
                }
            }
        }
    }

    fn visit(dir: &std::path::Path, registered: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).expect("read src/routes directory") {
            let path = entry.expect("read src/routes entry").path();
            if path.is_dir() {
                visit(&path, registered);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                let src = std::fs::read_to_string(&path).expect("read route source");
                parse_source(&src, registered);
            }
        }
    }

    let routes_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/routes");
    let mut registered = Vec::new();
    visit(&routes_dir, &mut registered);
    // One static `.route(` call can be reached through more than one source
    // file, so dedupe before the list is pinned as a fixture.
    registered.sort();
    registered.dedup();
    registered
}

/// Every route the router actually registers must have a `POLICY_TABLE`
/// entry — the direction the two loops above do NOT cover.
///
/// They iterate `POLICY_TABLE` and prove each entry behaves correctly, which
/// says nothing about a route that was registered and then never classified.
/// `auth_gate` denies an unclassified route with a hard 500 rather than a
/// silent allow, so the failure mode is loud at runtime but invisible to the
/// test suite — `DELETE /api/connectors/{id}` shipped exactly that way, 500ing
/// on every call.
///
/// `axum::Router` exposes no way to enumerate its routes, so this parses the
/// `.route("<pattern>", get(..).post(..).delete(..))` registrations out of the
/// route sources via [`registered_routes`]. Parsing source is unlovely, but the
/// alternative is a hand-maintained list that drifts in exactly the same way
/// the bug it is catching did.
#[test]
fn every_registered_route_has_a_policy_entry() {
    let registered = registered_routes();

    assert!(
        registered.len() > 50,
        "parsed only {} routes from src/routes/ — the extractor is probably \
         broken rather than the router being tiny",
        registered.len()
    );

    let missing: Vec<_> = registered
        .iter()
        .filter(|(m, p)| !POLICY_TABLE.iter().any(|(pm, pp, _)| pm == m && pp == p))
        .collect();

    assert!(
        missing.is_empty(),
        "these routes are registered but absent from POLICY_TABLE, so auth_gate \
         will 500 on every call to them: {missing:?}"
    );
}

/// Pin the whole route/policy surface byte-for-byte so the by-feature split
/// that follows cannot change a route or a policy unnoticed: code may move
/// between files, but this fixture must not change by even one byte.
#[test]
fn route_policy_snapshot_matches_fixture() {
    let mut policy_lines: Vec<String> = POLICY_TABLE
        .iter()
        .map(|(m, p, pol)| format!("{m} {p} {pol:?}"))
        .collect();
    policy_lines.sort();

    let mut route_lines: Vec<String> = registered_routes()
        .into_iter()
        .map(|(m, p)| format!("{m} {p}"))
        .collect();
    route_lines.sort();
    route_lines.dedup();

    let actual = format!(
        "# policy\n{}\n# routes\n{}\n",
        policy_lines.join("\n"),
        route_lines.join("\n")
    );

    let fixture_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/route_policy_snapshot.txt"
    );
    // Regeneration is opt-in so an accidental diff fails loudly instead of
    // quietly rewriting the pin.
    if std::env::var_os("UPDATE_ROUTE_POLICY_SNAPSHOT").is_some() {
        std::fs::write(fixture_path, &actual).expect("write snapshot fixture");
        return;
    }
    let expected = std::fs::read_to_string(fixture_path).expect("read snapshot fixture");
    assert_eq!(
        actual, expected,
        "the route/policy surface changed; if that is intentional, set \
         UPDATE_ROUTE_POLICY_SNAPSHOT=1 on purpose, commit the fixture diff, \
         and say why"
    );
}

mod agents;
mod alerts;
mod auth;
mod catalog;
mod connectors;
mod crosscutting;
mod dashboards_bi;
mod gold;
mod governance;
mod identity;
mod pipelines;
mod render_public;
mod settings_admin;
mod usage_ops;
