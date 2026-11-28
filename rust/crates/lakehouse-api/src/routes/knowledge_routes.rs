//! The `knowledge` sub-router, extracted from `routes/knowledge.rs` so every
//! `.route(` registration is visible to the SEC-11 source scan. This module
//! deliberately contains no test module at all.

use crate::state::AppState;
use axum::Router;

/// The `/api/knowledge/*` sub-router (Task 2.8), split out for the same
/// `clippy::too_many_lines` reason as [`pipelines_router`].
pub(crate) fn routes() -> Router<AppState> {
    // Knowledge doors are one block; there is deliberately no search route in this module.
    Router::new()
        .route(
            "/api/knowledge/sources",
            axum::routing::get(super::knowledge::list_sources)
                .post(super::knowledge::create_source),
        )
        .route(
            "/api/knowledge/vector-jobs",
            axum::routing::get(super::knowledge::list_vector_jobs)
                .post(super::knowledge::create_vector_job),
        )
}
