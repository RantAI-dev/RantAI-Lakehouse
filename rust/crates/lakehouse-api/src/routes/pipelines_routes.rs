//! The `pipelines` sub-router, extracted from `routes/pipelines.rs` so every
//! `.route(` registration is visible to the SEC-11 source scan. This module
//! deliberately contains no test module at all.

use crate::state::AppState;
use axum::Router;

/// The `/api/pipelines/*` sub-router (Task 2.5), split out of [`router`]
/// purely to keep that function under `clippy::too_many_lines` — it merges
/// straight back in, with no separate middleware/state of its own.
#[allow(
    clippy::too_many_lines,
    reason = "the pipelines surface stays in one registration block so static doors precede /api/pipelines/{id}"
)]
pub(crate) fn routes() -> Router<AppState> {
    // The whole pipeline surface is one block; static doors are merged ahead of {id} doors so matchit never confuses them.
    Router::new()
        .route(
            "/api/pipelines",
            axum::routing::get(super::pipelines::list).post(super::pipelines::create),
        )
        .route(
            "/api/pipelines/generate",
            axum::routing::post(super::pipelines::generate),
        )
        // BLD-1 part 1 / D16: the preview of one input or step of a definition
        // that is not saved yet. Static, like `generate`, so it is never read
        // as `/api/pipelines/{id}`.
        .merge(crate::routes::pipeline_preview_routes::routes())
        // Static, so it is matched ahead of `/api/pipelines/{id}`.
        .merge(crate::routes::authored_pipelines_routes::routes())
        .route(
            "/api/pipelines/{id}",
            axum::routing::get(super::pipelines::detail)
                .put(super::authored_pipelines::update)
                .delete(super::authored_pipelines::delete),
        )
        .route(
            "/api/pipelines/{id}/source",
            axum::routing::get(super::pipelines::source),
        )
        // BLD-2: target-lag routes live in `target_lag_routes`.
        .merge(crate::routes::authored_pipelines_routes::target_lag_routes())
        .route(
            "/api/pipelines/{id}/runs",
            axum::routing::get(super::pipelines::runs),
        )
        // BLD-14 review R5: beside `runs`, not in the orchestrator-only router.
        .merge(chain_read_routes())
        // Plan R4 2b: static `{id}/versions` comes BEFORE
        // `{id}/versions/{version}/restore` (which would match `{version}/restore`).
        .route(
            "/api/pipelines/{id}/versions",
            axum::routing::get(super::pipelines::list_versions),
        )
        .route(
            "/api/pipelines/{id}/versions/{version}",
            axum::routing::get(super::pipelines::get_version),
        )
        .route(
            "/api/pipelines/{id}/versions/{version}/restore",
            axum::routing::post(super::authored_pipelines::restore_version),
        )
        // Plan 1c (R2, day-1): the runs × steps matrix endpoint is
        // STATIC under `{id}/runs/steps`. axum's `matchit` router
        // resolves static segments ahead of path parameters regardless
        // of registration order — so the literal path here reaches
        // `runs_step_matrix`, and a path with an actual `runId`
        // reaches `run_steps` below. Registration order is a
        // readability aid, not a correctness requirement
        // (PR #57 review F1.10). The two paths' routing is pinned by
        // `tests/pipeline_routing.rs::both_paths_resolve_to_their_own_handler`.
        .route(
            "/api/pipelines/{id}/runs/steps",
            axum::routing::get(super::pipelines::runs_step_matrix),
        )
        .route(
            "/api/pipelines/{id}/runs/{runId}/steps",
            axum::routing::get(super::pipelines::run_steps),
        )
        .route(
            "/api/pipelines/{id}/runs/{runId}/logs",
            axum::routing::get(super::pipelines::run_logs),
        )
        .route(
            "/api/pipelines/{id}/trigger",
            axum::routing::post(super::pipelines::trigger),
        )
        // R4 plan 2c: read-side companion to `/trigger`. Registered
        // BEFORE `/api/pipelines/{id}` only matters for static sub-paths
        // (already covered above) — `{id}/config-schema` is registered
        // here next to `/trigger` since they share the `id` namespace
        // and route handlers share `path = {id}`.
        .route(
            "/api/pipelines/{id}/config-schema",
            axum::routing::get(super::pipelines::config_schema),
        )
        .route(
            "/api/pipelines/{id}/status",
            axum::routing::post(super::pipelines::set_status_route),
        )
        .route(
            "/api/pipelines/{id}/pause",
            axum::routing::post(super::pipelines::pause),
        )
        .route(
            "/api/pipelines/{id}/resume",
            axum::routing::post(super::pipelines::resume),
        )
        .route(
            "/api/pipelines/runs/{runId}/cancel",
            axum::routing::post(super::pipelines::cancel_run),
        )
        .route(
            "/api/pipelines/runs/{runId}/retry",
            axum::routing::post(super::pipelines::retry_run),
        )
        // The assignment route for pipeline
        // rows `0042_tenant_provisioning.sql` leaves `tenant_id = NULL`.
        .route(
            "/api/pipelines/{id}/tenant",
            axum::routing::put(super::pipelines::assign_pipeline_tenant),
        )
        // BLD-1 / D2: assign the user a pipeline reads as. A distinct
        // route for the same reason as `/tenant` — who a row reads as is a
        // governance decision, not a field on an unrelated update body.
        .route(
            "/api/pipelines/{id}/run-as",
            axum::routing::put(super::pipelines::assign_pipeline_run_as),
        )
        // Dagster `run_failure_sensor` posts here once per failed run;
        // see `dagster/dispar_orchestrate/pipeline_events.py`. Handler
        // enforces service-identity (the route is gated by `pipeline:write`
        // first, then the handler refuses a non-service `pipeline:write`
        // holder, mirroring `authored_pipelines::runnable`).
        .route(
            "/api/pipelines/events/run-failed",
            axum::routing::post(super::pipelines::run_failed_event),
        )
        // Plan 1f: Dagster `run_status_sensor(SUCCESS)` posts here once
        // per successful run. Same posture as the run-failed route — the
        // handler enforces a service identity on top of the `pipeline:write`
        // gate. Computes the run's `slow`/`volume_drop` outcomes and hands
        // each to its per-kind evaluator: `evaluate_pipeline_slow` /
        // `evaluate_pipeline_volume_drop`.
        .route(
            "/api/pipelines/events/run-finished",
            axum::routing::post(super::pipelines::run_finished_event),
        )
        // Plan 1f: per-pipeline SLA. `GET` returns 404 when no SLA is
        // configured (so the UI can distinguish "no SLA yet" from a
        // degraded backend); `PUT` upserts and writes a `pipeline.sla_set`
        // audit event. The route validates the body (positive thresholds
        // only) — the database CHECK is defense in depth.
        .route(
            "/api/pipelines/{id}/sla",
            axum::routing::get(super::pipelines::get_sla).put(super::pipelines::put_sla),
        )
        // Plan 1f: volume history (last 30 runs + their row counts and the
        // `drop` decision per run). Same 30-run window as `/runs`.
        .route(
            "/api/pipelines/{id}/volume",
            axum::routing::get(super::pipelines::volume),
        )
}

/// BLD-14 review R5: the page's reason-read is merged into
/// [`pipelines_router`] beside `runs`, not into the orchestrator-only
/// [`authored_pipelines_router`] next to `compile`/`lag-check`.
pub(crate) fn chain_read_routes() -> Router<AppState> {
    // The page-facing chain read merges beside runs, not with the orchestrator-only chain write.
    Router::new().route(
        "/api/pipelines/{id}/reupload-chain",
        axum::routing::get(super::pipelines::reupload_chain),
    )
}
