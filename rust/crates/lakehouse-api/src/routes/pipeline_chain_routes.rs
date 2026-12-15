//! The `pipeline_chain` sub-router, extracted from `routes/pipeline_chain.rs` so every
//! `.route(` registration is visible to the SEC-11 source scan. This module
//! deliberately contains no test module at all.

use crate::state::AppState;
use axum::Router;

/// `BLD-14` D8: the chain sensor's one write per (re-upload, pipeline).
/// Orchestrator-only like `lag-check`, hence under `/runnable/`.
pub(crate) fn routes() -> Router<AppState> {
    // The chain-step write is orchestrator-only; it stays out of the person-facing pipeline router it is merged into.
    Router::new().route(
        "/api/pipelines/runnable/{id}/chain-step",
        axum::routing::post(super::pipeline_chain::record_chain_step),
    )
}
