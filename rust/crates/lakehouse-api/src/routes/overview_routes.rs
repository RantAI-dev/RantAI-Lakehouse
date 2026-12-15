//! The `overview` sub-router, extracted from `routes/overview.rs` so every
//! `.route(` registration is visible to the SEC-11 source scan. This module
//! deliberately contains no test module at all.

use crate::state::AppState;
use axum::Router;

/// The `/api/overview/alerts/*` sub-router (Task 2.6), split out for the
/// same `clippy::too_many_lines` reason as [`pipelines_router`].
pub(crate) fn routes() -> Router<AppState> {
    // The alert doors are one block under /api/overview, merged next to the overview read.
    Router::new()
        .route(
            "/api/overview/alerts",
            axum::routing::get(super::overview::list_alerts),
        )
        .route(
            "/api/overview/alerts/{id}/acknowledge",
            axum::routing::post(super::overview::acknowledge_alert),
        )
        .route(
            "/api/overview/alerts/{id}/resolve",
            axum::routing::post(super::overview::resolve_alert),
        )
        // WS5 item C1: silence a fired alert (and its rule's future
        // firings) for a caller-chosen number of minutes.
        .route(
            "/api/overview/alerts/{id}/silence",
            axum::routing::post(super::overview::silence_alert),
        )
}
