//! The `uploads` sub-router, extracted from `routes/uploads.rs` so every
//! `.route(` registration is visible to the SEC-11 source scan. This module
//! deliberately contains no test module at all.

use crate::state::AppState;
use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware::from_fn_with_state;

/// The `/api/uploads/*` sub-router (ADR 0014, plan T6), shaped like
/// [`connectors_router`].
///
/// Every `/api/uploads/{id}/*` route sits behind
/// [`super::uploads::require_upload_in_tenants`]: the caller must belong to the
/// upload's tenant, and another tenant's upload answers the 404 an unknown id
/// gets. `POST /api/uploads` alone takes a larger body than axum's 2 MB
/// default, up to the cap plus the multipart framing
/// ([`super::uploads::MAX_REQUEST_BODY_BYTES`]); `.layer` on that one method router
/// is what keeps the raised limit off every other route, `GET /api/uploads`
/// included (it is added after the layer).
pub(crate) fn routes(state: &AppState) -> Router<AppState> {
    // The per-upload doors sit behind one tenant layer; the static paths beside them name no upload.
    let per_upload = Router::new()
        .route(
            "/api/uploads/{id}",
            axum::routing::get(super::uploads::get).delete(super::uploads::delete),
        )
        .route(
            "/api/uploads/{id}/preview",
            axum::routing::get(super::uploads::preview),
        )
        // DATA-18: apply a column list to the sample, store nothing.
        .route(
            "/api/uploads/{id}/check",
            axum::routing::post(super::uploads::columns::check),
        )
        .route(
            "/api/uploads/{id}/ingest",
            axum::routing::post(super::uploads::ingest),
        )
        // DATA-17 slice 5: which other files can load into one table with this one.
        .route(
            "/api/uploads/{id}/compare",
            axum::routing::post(super::uploads::group::compare),
        )
        // DATA-17: the pieces of a chunked upload. Only the piece route takes
        // a large body, and its own limit (a piece plus 64 KiB); the other
        // routes keep axum's 2 MB default.
        .route(
            "/api/uploads/{id}/parts/{n}",
            axum::routing::put(super::uploads::sessions::put_part).layer(DefaultBodyLimit::max(
                super::uploads::sessions::MAX_PART_BODY_BYTES,
            )),
        )
        .route(
            "/api/uploads/{id}/parts",
            axum::routing::get(super::uploads::sessions::list_parts),
        )
        .route(
            "/api/uploads/{id}/complete",
            axum::routing::post(super::uploads::sessions::complete),
        )
        .route_layer(from_fn_with_state(
            state.clone(),
            super::uploads::require_upload_in_tenants,
        ));
    Router::new()
        .route(
            "/api/uploads",
            axum::routing::post(super::uploads::create)
                .layer(DefaultBodyLimit::max(
                    super::uploads::MAX_REQUEST_BODY_BYTES,
                ))
                .get(super::uploads::list),
        )
        // DATA-17: opens a chunked upload. A static path next to `{id}`; it
        // belongs to no existing upload, so it sits outside the tenant layer.
        .route(
            "/api/uploads/sessions",
            axum::routing::post(super::uploads::sessions::create_session),
        )
        // DATA-35: folders for uploaded files. Static paths next to `{id}` (the
        // router prefers a static segment, and an upload id is `up-<uuid>`), outside
        // the per-upload layer because they name no upload: each folder is checked
        // against the caller's tenant by the store (`super::uploads::folders`).
        .route(
            "/api/uploads/folders",
            axum::routing::get(super::uploads::folders::list).post(super::uploads::folders::create),
        )
        .route(
            "/api/uploads/folders/{id}",
            axum::routing::patch(super::uploads::folders::update)
                .delete(super::uploads::folders::delete),
        )
        .route(
            "/api/uploads/move",
            axum::routing::post(super::uploads::folders::move_uploads),
        )
        .merge(per_upload)
}
