//! The `storage` sub-router, extracted from `routes/storage.rs` so every
//! `.route(` registration is visible to the SEC-11 source scan. This module
//! deliberately contains no test module at all.

use crate::state::AppState;
use axum::Router;

/// The `/api/storage/*` sub-router (Task 2.6), split out for the same
/// `clippy::too_many_lines` reason as [`pipelines_router`].
pub(crate) fn routes() -> Router<AppState> {
    // Storage reads are one block, merged before the Iceberg door that owns the /api/iceberg catch-all.
    Router::new()
        .route("/api/storage", axum::routing::get(super::storage::get))
        .route(
            "/api/storage/policies",
            axum::routing::get(super::storage::list_policies).post(super::storage::create_policy),
        )
        .route(
            "/api/storage/operations",
            axum::routing::get(super::storage::list_operations),
        )
        .route(
            "/api/storage/restore",
            axum::routing::post(super::storage::restore_asset),
        )
}
