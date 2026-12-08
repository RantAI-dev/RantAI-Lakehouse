//! The `authored_pipelines` sub-router, extracted from `routes/authored_pipelines.rs` so every
//! `.route(` registration is visible to the SEC-11 source scan. This module
//! deliberately contains no test module at all.

use crate::state::AppState;
use axum::Router;

/// Build the application router with `state` threaded through every
/// handler.
///
/// `/api/governance/lineage` is registered as its own static route
/// alongside `/api/governance/{kind}`. Axum matches static segments before
/// captures (unlike a naive first-match router), so a request for
/// `/api/governance/lineage` always reaches [`governance::lineage`], never
/// [`governance::get`] with `kind = "lineage"` — verified by
/// `governance_lineage_route_does_not_fall_through_to_kind_dispatch` in
/// `main.rs`.
///
/// No `#[must_use]` here: `axum::Router` is already `#[must_use]`, and
/// repeating the attribute without a message trips
/// `clippy::double_must_use`.
/// `POST /api/pipelines/runnable/{id}/compile` (BLD-1 part 1 / D8), the one
/// statement the orchestrator runs for a pipeline, compiled from its stored
/// definition and rewritten as its author.
///
/// Its own function for the same reason [`pipelines_router`] is: so the
/// route can be added without pushing that function over
/// `clippy::too_many_lines`. It merges straight back in, through
/// [`authored_pipelines_router`], and carries no middleware or state of
/// its own.
pub(crate) fn pipeline_compile_router() -> Router<AppState> {
    // A single orchestrator-only door, kept beside its authored-pipeline siblings instead of in the person-facing pipeline router.
    Router::new()
        .route(
            "/api/pipelines/runnable/{id}/compile",
            axum::routing::post(super::authored_pipelines::compile_pipeline),
        )
        // BLD-17 D5: the same door's pre-publish question. Same caller
        // narrowing (one helper, `runnable_pipeline_as_author`) and the same
        // `pipeline:read` floor as `compile`.
        .route(
            "/api/pipelines/runnable/{id}/publish-check",
            axum::routing::post(super::pipeline_publish::publish_check),
        )
}

/// The authored-pipeline (orchestrator-only) routes: the definitions the
/// job factory loads, and the rewrite it asks for before it runs one.
///
/// `pipelines_router` merges this rather than growing another four lines:
/// every route here is orchestrator-only in the handler as well as in
/// [`crate::policy`], and keeping them together makes that pairing the
/// thing a reader sees first.
pub(crate) fn routes() -> Router<AppState> {
    // The orchestrator-only doors stay in one router so they are mounted before the generic pipeline {id} routes at the merge site.
    pipeline_compile_router()
        .route(
            "/api/pipelines/runnable",
            axum::routing::get(super::authored_pipelines::runnable),
        )
        // BLD-24 D4b (`LH-EXTRA-16`): slim live trigger metadata + batched
        // trigger tick telemetry for `authored_dependency_sensor` &
        // `authored_chain_sensor` (both orchestrator-only).
        .route(
            "/api/pipelines/runnable/triggers",
            axum::routing::get(super::authored_pipelines::runnable_triggers),
        )
        .route(
            "/api/pipelines/runnable/trigger-checks",
            axum::routing::post(super::authored_pipelines::record_trigger_checks),
        )
        .route(
            "/api/pipelines/{id}/schedule-ticks",
            axum::routing::get(super::authored_pipelines::schedule_ticks),
        )
        // BLD-14: the chain-step write is orchestrator-only here as well as
        // in `POLICY_TABLE`, so it sits with `runnable` and `compile`.
        .merge(crate::routes::pipeline_chain_routes::routes())
}

/// BLD-2 (plan D6/D8): the target lag's own two routes, merged into the
/// pipeline sub-router. They sit together because they are one feature's
/// two doors — the orchestrator asks [`super::authored_pipelines::lag_check`] and
/// a user sets the target through
/// [`super::authored_pipelines::set_target_lag`] — and splitting them from
/// [`pipelines_router`] is also what keeps that function under
/// `clippy::too_many_lines`.
///
/// `lag-check` is under `/runnable/` because only the orchestrator may ask
/// (the same gate as `runnable` itself), not because it lists anything.
/// `target-lag` is its own route rather than a field on
/// `PUT /api/pipelines/{id}`: clearing the lag (`AC8`) is a value that
/// route's "absent means unchanged" body cannot express.
pub(crate) fn target_lag_routes() -> Router<AppState> {
    // The lag doors are one feature: the runnable ones are orchestrator-only, the {id} one is a person's setting.
    Router::new()
        .route(
            "/api/pipelines/runnable/lag-checks",
            axum::routing::post(super::authored_pipelines::lag_checks),
        )
        .route(
            "/api/pipelines/runnable/{id}/lag-check",
            axum::routing::post(super::authored_pipelines::lag_check),
        )
        .route(
            "/api/pipelines/{id}/target-lag",
            axum::routing::put(super::authored_pipelines::set_target_lag),
        )
}
