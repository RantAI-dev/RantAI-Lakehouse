//! The `auth` sub-router, extracted from `routes/auth.rs` so every
//! `.route(` registration is visible to the SEC-11 source scan. This module
//! deliberately contains no test module at all.

use crate::state::AppState;
use axum::Router;

/// The `/api/auth/*` sub-router (Task 3.2), split out for the same
/// `clippy::too_many_lines` reason as [`pipelines_router`].
pub(crate) fn routes() -> Router<AppState> {
    // Login/logout/session doors share one namespace: keeping them in one router keeps the public-vs-session split visible at the gate.
    Router::new()
        .route("/api/auth/login", axum::routing::post(super::auth::login))
        .route(
            "/api/auth/password-rules",
            axum::routing::get(super::auth::password_rules),
        )
        .route("/api/auth/logout", axum::routing::post(super::auth::logout))
        .route("/api/auth/me", axum::routing::get(super::auth::me))
        .route(
            "/api/auth/change-password",
            axum::routing::post(super::auth::change_password),
        )
        // Unauthenticated by design — see
        // `super::auth::oidc_start`'s own doc comment and its
        // `crate::policy::POLICY_TABLE` entry.
        .route(
            "/api/auth/oidc/start",
            axum::routing::get(super::auth::oidc_start),
        )
        // Unauthenticated by necessity — the caller has
        // no session yet at this point in the flow. Fails closed to 401 on
        // every verification gap (see `super::auth::oidc_callback`'s own doc
        // comment and its `crate::policy::POLICY_TABLE` entry).
        .route(
            "/api/auth/oidc/callback",
            axum::routing::get(super::auth::oidc_callback),
        )
        // Unauthenticated by necessity — the login page
        // calls this before any session exists to decide whether to render an
        // SSO button. See `super::auth::providers`'s own doc comment and its
        // `crate::policy::POLICY_TABLE` entry.
        .route(
            "/api/auth/providers",
            axum::routing::get(super::auth::providers),
        )
        // List the caller's own browser sessions (or
        // every live session, for an `identity:sessions:manage` holder).
        // `Policy::RequiresAuth` floor; the own-vs-all split lives inside
        // the handler — see `super::auth::sessions` and `super::auth::SessionsDecision`.
        .route(
            "/api/auth/sessions",
            axum::routing::get(super::auth::sessions),
        )
        // Revoke a single live session by id. Same
        // floor as the list route; the admin-vs-own split lives inside
        // the handler — see `super::auth::revoke_session`. The path-segment id
        // is validated as a UUID by the handler itself (400 on a
        // malformed id, rather than a 404 — see that route's doc
        // comment for why a non-UUID path must not look like
        // "doesn't exist").
        .route(
            "/api/auth/sessions/{id}",
            axum::routing::delete(super::auth::revoke_session),
        )
}
