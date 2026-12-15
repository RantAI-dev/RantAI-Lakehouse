//! The `lakehouse` sub-router, extracted from `routes/lakehouse.rs` so every
//! `.route(` registration is visible to the SEC-11 source scan. This module
//! deliberately contains no test module at all.

use crate::state::AppState;
use axum::Router;

/// The `/api/lakehouse/*` sub-router (WS2 §4), split out for the same
/// `clippy::too_many_lines` reason as [`pipelines_router`].
pub(crate) fn routes() -> Router<AppState> {
    // Lakehouse reads are one block, merged before the Iceberg door so its catch-all stays unambiguous.
    Router::new()
        .route(
            "/api/lakehouse/warehouses",
            axum::routing::get(super::lakehouse::warehouses),
        )
        .route(
            "/api/lakehouse/namespaces",
            axum::routing::get(super::lakehouse::namespaces),
        )
        .route(
            "/api/lakehouse/tables",
            axum::routing::get(super::lakehouse::tables),
        )
        .route(
            "/api/lakehouse/tables/{ns}/{table}",
            axum::routing::get(super::lakehouse::table_detail),
        )
        .route(
            "/api/lakehouse/tables/{ns}/{table}/maintenance",
            axum::routing::get(super::lakehouse::maintenance)
                .post(super::lakehouse::set_maintenance_policy),
        )
        .route(
            "/api/lakehouse/maintenance-policies",
            axum::routing::get(super::lakehouse::list_maintenance_policies),
        )
        .route(
            "/api/lakehouse/capacity",
            axum::routing::get(super::lakehouse::capacity),
        )
        .route(
            "/api/lakehouse/compaction-status",
            axum::routing::get(super::lakehouse::compaction_status),
        )
}
