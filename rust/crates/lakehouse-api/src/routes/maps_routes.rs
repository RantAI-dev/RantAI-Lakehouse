//! The `maps` sub-router, extracted from `routes/maps.rs` so every
//! `.route(` registration is visible to the SEC-11 source scan. This module
//! deliberately contains no test module at all.

use crate::state::AppState;
use axum::Router;
use axum::extract::DefaultBodyLimit;

/// The `/api/maps/*` sub-router (`BI-16` part C2b): `POST /api/maps` alone
/// takes the larger body ([`super::maps::MAX_REQUEST_BODY_BYTES`]), as
/// `POST /api/uploads` does; the layer on that one method router keeps the
/// raised limit off every other route.
pub(crate) fn routes() -> Router<AppState> {
    // POST /api/maps alone raises the body limit; the layer on that method keeps it off the other doors.
    Router::new()
        .route(
            "/api/maps",
            axum::routing::post(super::maps::create)
                .layer(DefaultBodyLimit::max(super::maps::MAX_REQUEST_BODY_BYTES))
                .get(super::maps::list),
        )
        .route(
            "/api/maps/{id}",
            axum::routing::patch(super::maps::rename).delete(super::maps::delete),
        )
        .route(
            "/api/maps/{id}/geojson",
            axum::routing::get(super::maps::geojson),
        )
}
