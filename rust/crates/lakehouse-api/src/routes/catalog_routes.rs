//! The `catalog` sub-router, extracted from `routes/catalog.rs` so every
//! `.route(` registration is visible to the SEC-11 source scan. This module
//! deliberately contains no test module at all.

use crate::routes::catalog_drop;
use crate::routes::catalog_grants;
use crate::routes::catalog_restore;
use crate::state::AppState;
use axum::Router;

/// The `/api/catalog/{id}/access-request` +
/// `/api/catalog/access-requests/{id}/decide` sub-router (WS7 items E2/E3),
/// split out for the same `clippy::too_many_lines` reason as
/// [`pipelines_router`]. Two distinct paths under `/api/catalog` — one has
/// a literal `access-requests` segment where the other has a `{id}`
/// capture at the same position, so axum's router never treats them as
/// ambiguous.
pub(crate) fn routes() -> Router<AppState> {
    // Access, grant, restore and drop doors share the catalog {id} namespace; one router keeps them from shadowing each other.
    Router::new()
        .route(
            "/api/catalog/{id}/access-request",
            axum::routing::post(super::catalog::access_request),
        )
        .route(
            "/api/catalog/access-requests/{id}/decide",
            axum::routing::post(super::catalog::decide_access_request),
        )
        // `DATA-15` F3: grant and revoke from the asset's page.
        .route(
            "/api/catalog/{id}/grants",
            axum::routing::get(catalog_grants::list).post(catalog_grants::create),
        )
        .route(
            "/api/catalog/{id}/grants/{grant_id}",
            axum::routing::delete(catalog_grants::revoke),
        )
        // `DATA-15` F4: undrop a dropped Iceberg table within its window.
        .route(
            "/api/catalog/{id}/restore",
            axum::routing::get(catalog_restore::status).post(catalog_restore::restore),
        )
        // `DATA-55` (QA `LH-DATA-15-06`, `TC-1731`): drop a table a file upload
        // made, keeping the catalog's soft delete so the restore above can
        // bring it back.
        .route(
            "/api/catalog/{id}/drop",
            axum::routing::get(catalog_drop::status).post(catalog_drop::drop_table),
        )
        // `DATA-55` D13: the dropped tables of the caller's tenants. TWO
        // literal segments, so the path can never shadow `/api/catalog/{id}`,
        // the same shape `access-requests` explains above.
        .route(
            "/api/catalog/dropped/tables",
            axum::routing::get(catalog_drop::list),
        )
}
