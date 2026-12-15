//! The `capture_lag` sub-router, extracted from `routes/capture_lag.rs` so every
//! `.route(` registration is visible to the SEC-11 source scan. This module
//! deliberately contains no test module at all.

use crate::state::AppState;
use axum::Router;
use axum::middleware::from_fn_with_state;

/// The change-capture lag routes (`SRC-4` slice 4), merged into
/// [`connectors_router`] and split from it for `clippy::too_many_lines`. The orchestrator's
/// observations sit outside the tenant gate (a service identity belongs to no
/// tenant; the handler checks `schema_changes::require_orchestrator`); a
/// person's lag limit sits behind it.
pub(crate) fn routes(state: &AppState) -> Router<AppState> {
    // The orchestrator's observation sits outside the tenant gate; the person's lag limit sits inside it.
    let gated = Router::new()
        .route(
            "/api/connectors/{id}/lag-limit",
            axum::routing::put(super::capture_lag::set_limit),
        )
        .route_layer(from_fn_with_state(
            state.clone(),
            crate::routes::connectors::require_connector_in_tenants,
        ));
    Router::new()
        .route(
            "/api/connectors/{id}/capture/observations",
            axum::routing::post(super::capture_lag::observe),
        )
        .merge(gated)
}
