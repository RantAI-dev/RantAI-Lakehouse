//! The `pipeline_preview` sub-router, extracted from `routes/pipeline_preview.rs` so every
//! `.route(` registration is visible to the SEC-11 source scan. This module
//! deliberately contains no test module at all.

use crate::state::AppState;
use axum::Router;

/// `POST /api/pipelines/preview` (BLD-1 part 1 / D16): the first rows of one
/// input or step of a definition that is not saved yet.
/// `POST /api/pipelines/step-sql` (BLD-16 / J6): the SQL of one form step of
/// such a definition, over names, answered as text.
///
/// Their own function for the same reason [`pipeline_compile_router`] is: so the
/// routes can be added without pushing [`pipelines_router`] over
/// `clippy::too_many_lines`. It merges straight back in and carries no
/// middleware or state of its own. Static, like `generate`, so axum never
/// reads it as `/api/pipelines/{id}`.
pub(crate) fn routes() -> Router<AppState> {
    // Preview and step-sql are static authoring doors; keeping them together keeps either from being read as a stored-pipeline id.
    Router::new()
        .route(
            "/api/pipelines/preview",
            axum::routing::post(super::pipeline_preview::preview),
        )
        .route(
            "/api/pipelines/step-sql",
            axum::routing::post(super::pipeline_preview::step_sql),
        )
}
