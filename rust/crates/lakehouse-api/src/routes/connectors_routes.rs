//! The `connectors` sub-router, extracted from `routes/connectors.rs` so every
//! `.route(` registration is visible to the SEC-11 source scan. This module
//! deliberately contains no test module at all.

use crate::routes::connector_discovery;
use crate::routes::connector_oauth;
use crate::routes::connector_runs;
use crate::routes::schema_changes;
use crate::state::AppState;
use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware::from_fn_with_state;

/// The tenant-gated half of [`connectors_router`], split out of it for
/// `clippy::too_many_lines` (`SRC-11` review 1 BLOCKER 1), the same way
/// [`pipelines_router`] is split from its parent.
pub(crate) fn per_connector_routes(state: &AppState) -> Router<AppState> {
    // Every {id} connector door sits behind one tenant gate; one router keeps that layer on all of them.
    Router::new()
        .route(
            "/api/connectors/{id}",
            axum::routing::get(super::connectors::detail)
                .patch(super::connectors::update)
                .delete(super::connectors::delete),
        )
        .route(
            "/api/connectors/{id}/test",
            axum::routing::post(super::connectors::test_connection),
        )
        .route(
            "/api/connectors/{id}/probe-history",
            axum::routing::get(super::connectors::probe_history),
        )
        .route(
            "/api/connectors/{id}/secret",
            axum::routing::put(super::connectors::rotate_secret),
        )
        .route(
            "/api/connectors/{id}/credential",
            axum::routing::put(super::connectors::set_credential),
        )
        // `SRC-13`: list and preview what a connector's source holds, for a
        // person with `connector:manage` on a connector of their own tenant (D11).
        // `{kind}` is `list` or `preview`; POST asks, GET reads the latest answer.
        .route(
            "/api/connectors/{id}/discovery/{kind}",
            axum::routing::post(connector_discovery::start).get(connector_discovery::poll),
        )
        .route(
            "/api/connectors/{id}/ingest-spec",
            axum::routing::get(super::connectors::ingest_spec_get)
                .put(super::connectors::ingest_spec_put),
        )
        .route(
            "/api/connectors/{id}/ingest/run",
            axum::routing::post(super::connectors::ingest_run_request),
        )
        // `SRC-11` decisions D4, D5, D7, D8: the run history, a run's log and
        // Resume, for a person with `connector:manage` on a connector of their
        // own tenant.
        .route(
            "/api/connectors/{id}/runs",
            axum::routing::get(connector_runs::list),
        )
        .route(
            "/api/connectors/{id}/runs/{runId}/log",
            axum::routing::get(connector_runs::log),
        )
        .route(
            "/api/connectors/{id}/resume",
            axum::routing::post(connector_runs::resume),
        )
        // `SRC-4` slice 2 (S2-e, S2-h): a person's pause, and the state of a
        // change-capture connector in Kafka Connect.
        .route(
            "/api/connectors/{id}/pause",
            axum::routing::post(connector_runs::pause),
        )
        .route(
            "/api/connectors/{id}/change-capture",
            axum::routing::get(connector_runs::change_capture),
        )
        // `SRC-55`: start a failed capture again.
        .route(
            "/api/connectors/{id}/change-capture/restart",
            axum::routing::post(connector_runs::restart_capture),
        )
        // `SRC-12` part C: signing a REST connector in with `OAuth2`, for a
        // person with `connector:manage` on a connector of their own tenant.
        .route(
            "/api/connectors/{id}/oauth",
            axum::routing::get(connector_oauth::status),
        )
        .route(
            "/api/connectors/{id}/oauth/start",
            axum::routing::post(connector_oauth::start),
        )
        .route(
            "/api/connectors/{id}/oauth/sign-out",
            axum::routing::post(connector_oauth::sign_out),
        )
        // `SRC-8` decision D6: a person with `connector:manage` on a
        // connector of their own tenant reads and approves schema changes.
        .route(
            "/api/connectors/{id}/schema-changes",
            axum::routing::get(schema_changes::list),
        )
        .route(
            "/api/connectors/{id}/schema-changes/approve",
            axum::routing::post(schema_changes::approve),
        )
        .route_layer(from_fn_with_state(
            state.clone(),
            super::connectors::require_connector_in_tenants,
        ))
}

/// The `/api/connectors/*` sub-router (Task 2.7), split out for the same
/// `clippy::too_many_lines` reason as [`pipelines_router`].
///
/// Every `/api/connectors/{id}/*` route sits behind
/// [`super::connectors::require_connector_in_tenants`]: the caller must belong to
/// the connector's tenant. `PUT .../tenant` stays outside it — it is
/// identity administration (`identity:write`), and the only way a
/// connector with no tenant gets one.
pub(crate) fn routes(state: &AppState) -> Router<AppState> {
    // Connector doors keep static paths ahead of {id}, and the tenant-gated half behind its layer.
    let per_connector = per_connector_routes(state);
    Router::new()
        .route(
            "/api/connectors",
            axum::routing::get(super::connectors::list).post(super::connectors::create),
        )
        .route(
            // A dedicated route (not `?ingestible=true` on `/api/connectors`):
            // `Policy::RequiresPermission` takes one string per route, so
            // overloading the existing `connector:manage`-gated route would
            // need an "either permission" `Policy` variant this workstream
            // does not otherwise need (the ingest:read scope this route is gated on, below). matchit (axum's router)
            // matches this static segment ahead of the `{id}` param route
            // below for the literal path `/api/connectors/ingestible`.
            "/api/connectors/ingestible",
            axum::routing::get(super::connectors::list_ingestible),
        )
        .route(
            // Gap fix (WS3 item 33): `list_connector_types`/`listTypes` both
            // already existed with no route between them — the wizard's
            // connector-type list 404d. A dedicated static route, matching
            // `/ingestible`'s shape immediately above, matched ahead of
            // `/api/connectors/{id}` for the same reason.
            "/api/connectors/types",
            axum::routing::get(super::connectors::list_types),
        )
        .route(
            // `SRC-12` part B: static, so matched ahead of
            // `/api/connectors/{id}` like `/types`.
            "/api/connectors/credential-settings",
            axum::routing::get(super::connectors::credential_settings),
        )
        // The assignment route for connector
        // rows `0042_tenant_provisioning.sql` leaves `tenant_id = NULL`.
        .route(
            "/api/connectors/{id}/tenant",
            axum::routing::put(super::connectors::assign_connector_tenant),
        )
        // `SRC-8`: the orchestrator's observation. Outside the tenant gate on
        // purpose: its only caller is a service identity, which belongs to no
        // tenant (see `schema_changes`' module doc).
        .route(
            "/api/connectors/{id}/schema-observations",
            axum::routing::post(schema_changes::observe),
        )
        .route(
            "/api/connectors/{id}/schema-observations/tables",
            axum::routing::post(schema_changes::new_tables),
        )
        // `SRC-11`: the orchestrator's run reports. Outside the tenant gate for
        // the same reason (its caller is a service identity); each handler
        // checks `schema_changes::require_orchestrator`.
        .route(
            "/api/connectors/{id}/run-reports",
            axum::routing::post(connector_runs::report_start),
        )
        .route(
            "/api/connectors/{id}/run-reports/{runId}/attempts",
            axum::routing::post(connector_runs::report_attempt),
        )
        .route(
            "/api/connectors/{id}/run-reports/{runId}/log",
            axum::routing::post(connector_runs::report_log),
        )
        .route(
            "/api/connectors/{id}/run-reports/{runId}/end",
            axum::routing::post(connector_runs::report_end),
        )
        // `SRC-12` part C: the provider sends the person's browser back here. It
        // has no connector in its path, so it sits outside the tenant gate; the
        // handler checks the user, the tenant and `connector:manage` itself.
        // Static, so matched ahead of `/api/connectors/{id}` like `/types`.
        .route(
            "/api/connectors/oauth/callback",
            axum::routing::get(connector_oauth::callback),
        )
        // `SRC-12` part C: the orchestrator reports a refresh token the provider
        // rotated. Outside the tenant gate (a service identity belongs to no
        // tenant); the handler checks `schema_changes::require_orchestrator`.
        .route(
            "/api/connectors/{id}/oauth/refresh-token",
            axum::routing::post(connector_oauth::update_refresh_token),
        )
        // `SRC-13`: the orchestrator's answer to a discovery request. Outside the
        // tenant gate for the same reason (a service identity belongs to no
        // tenant); the handler checks `schema_changes::require_orchestrator`. The
        // body may carry a listing of up to 3 MiB, so this route, and only this
        // one, takes the larger body limit.
        .route(
            "/api/connectors/{id}/discovery-results",
            axum::routing::post(connector_discovery::report_result).layer(DefaultBodyLimit::max(
                connector_discovery::MAX_RESULT_BODY_BYTES,
            )),
        )
        .merge(per_connector)
        .merge(crate::routes::capture_lag_routes::routes(state))
}
