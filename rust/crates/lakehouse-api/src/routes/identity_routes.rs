//! The `identity` sub-router, extracted from `routes/identity.rs` so every
//! `.route(` registration is visible to the SEC-11 source scan. This module
//! deliberately contains no test module at all.

use crate::state::AppState;
use axum::Router;

/// The `/api/identity/*` sub-router (Phase 2 identity domain), split out
/// for the same `clippy::too_many_lines` reason as [`pipelines_router`].
///
/// Grouped under a single `/api/identity` namespace rather than four
/// top-level nouns (`/api/users`, `/api/tenants`, ...): every Phase 1
/// route is already `/api/<domain>[/<sub>]` (`/api/governance/{kind}`,
/// `/api/dashboard/specs`, `/api/alerts/run`), the console's
/// `identityService` is a single contract, and top-level `/api/users`
/// would be the first route whose path says nothing about which domain
/// owns it. Collection paths are plural nouns with GET = list and POST =
/// create, per REST.
pub(crate) fn routes() -> Router<AppState> {
    // Identity doors are one namespace; collection and item paths share the same read/write gate.
    Router::new()
        .route(
            "/api/identity/users",
            axum::routing::get(super::identity::list_users).post(super::identity::create_user),
        )
        // ADM-11 D8: update a user's username and/or email.
        .route(
            "/api/identity/users/{id}",
            axum::routing::patch(super::identity::update_user),
        )
        // Give an existing user a tenant. Both ids are validated inside
        // the handler (400 when malformed, 404 when unknown).
        .route(
            "/api/identity/users/{id}/tenants/{tenant_id}",
            axum::routing::put(super::identity::add_user_to_tenant),
        )
        // ADM-4 D2: take a user out of a tenant — the counterpart of the
        // PUT above, under the same "who may" rule. `{id}` and
        // `{tenant_id}` are validated inside the handler.
        .route(
            "/api/identity/users/{id}/tenants/{tenant_id}",
            axum::routing::delete(super::identity::remove_user_from_tenant),
        )
        // ADM-4 D1: replace a user's local role set. The body names the
        // user's COMPLETE role set; `{id}` is validated inside the handler.
        .route(
            "/api/identity/users/{id}/roles",
            axum::routing::put(super::identity::set_user_roles),
        )
        // ADM-4 D3: switch a user off, and back on again. Both take no
        // body; `{id}` is validated inside the handler.
        .route(
            "/api/identity/users/{id}/deactivate",
            axum::routing::post(super::identity::deactivate_user),
        )
        .route(
            "/api/identity/users/{id}/reactivate",
            axum::routing::post(super::identity::reactivate_user),
        )
        // ADM-3 D2: hand an existing user a new temporary password. The
        // password is generated server-side and returned once; `{id}` is
        // validated inside the handler (400 when malformed, 404 when
        // unknown or when the caller may not reset that user).
        .route(
            "/api/identity/users/{id}/reset-password",
            axum::routing::post(super::identity::reset_user_password),
        )
        .route(
            "/api/identity/permissions",
            axum::routing::get(super::identity::list_permissions),
        )
        .route(
            "/api/identity/roles",
            axum::routing::get(super::identity::list_roles).post(super::identity::create_role),
        )
        // WEB-3 S3a-D2: a role can be rewritten and removed. `{id}` is
        // validated inside each handler (404 on an unknown or malformed id).
        .route(
            "/api/identity/roles/{id}",
            axum::routing::put(super::identity::update_role).delete(super::identity::delete_role),
        )
        // GOV-7 D7: what a role may read, per schema and table. Reading the
        // console's role form needs `identity:read`; changing it is the same
        // privilege bundle `PUT /api/identity/roles/{id}` edits.
        .route(
            "/api/identity/roles/{id}/table-access",
            axum::routing::get(super::identity::get_role_table_access)
                .put(super::identity::put_role_table_access),
        )
        .route(
            "/api/identity/tenants",
            axum::routing::get(super::identity::list_tenants).post(super::identity::create_tenant),
        )
        .route(
            "/api/identity/service-identities",
            axum::routing::get(super::identity::list_service_identities)
                .post(super::identity::create_service_identity),
        )
        // Rotate a service
        // identity's credential. `{id}` is validated as a UUID inside the
        // handler (400 on a malformed id, 404 via `StoreError::NotFound`
        // on a well-formed id with no row).
        .route(
            "/api/identity/service-identities/{id}/rotate",
            axum::routing::post(super::identity::rotate_service_identity),
        )
}
