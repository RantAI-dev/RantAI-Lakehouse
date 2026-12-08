//! Compile-time entries for the `pipelines` block of `super::POLICY_TABLE`.
//! Joined in original order by `super::joined`.

use super::Policy;

#[rustfmt::skip]
pub(crate) const PIPELINES_ENTRIES: [(&str, &str, Policy); 41] = [
    // ── Pipelines: seeded Data Engineer permission `pipeline:*`. ─────────
    ("GET",  "/api/pipelines",                        Policy::RequiresPermission("pipeline:read")),
    ("POST", "/api/pipelines",                        Policy::RequiresPermission("pipeline:write")),
    ("POST", "/api/pipelines/generate",               Policy::RequiresPermission("pipeline:write")),
    // BLD-1 part 1 / D16: the first rows of one input or step of a definition
    // that is not saved yet. `pipeline:write`, because it is the editor's own
    // preview and not a read of a stored pipeline; nothing is stored, and the
    // statement runs as the CALLER (decision 13), never as a pipeline's author.
    ("POST", "/api/pipelines/preview",                Policy::RequiresPermission("pipeline:write")),
    // BLD-16 / J6: the SQL of one form step of a definition that is not
    // saved yet, over names, before the access rewrite. `pipeline:write`
    // for the same reason as the preview above: it is part of authoring and
    // not a read of a stored pipeline; nothing is stored, nothing is read
    // from `ClickHouse`.
    ("POST", "/api/pipelines/step-sql",              Policy::RequiresPermission("pipeline:write")),
    ("GET",  "/api/pipelines/{id}",                    Policy::RequiresPermission("pipeline:read")),
    ("PUT",  "/api/pipelines/{id}",                    Policy::RequiresPermission("pipeline:write")),
    ("PUT",  "/api/pipelines/{id}/target-lag",         Policy::RequiresPermission("pipeline:write")),
    ("DELETE", "/api/pipelines/{id}",                  Policy::RequiresPermission("pipeline:write")),
    ("GET",  "/api/pipelines/{id}/schedule-ticks",     Policy::RequiresPermission("pipeline:read")),
    // Every tenant's authored definitions, for the orchestrator's job
    // factory. `pipeline:read` is the floor; the handler also refuses
    // anyone but a service identity (routes::authored_pipelines).
    ("GET",  "/api/pipelines/runnable",                Policy::RequiresPermission("pipeline:read")),
    // BLD-24 D4b (`LH-EXTRA-16`): slim trigger metadata for all `status = 'ready'`
    // authored pipelines, fetched live on each tick by `authored_dependency_sensor`
    // and `authored_chain_sensor`. Same `pipeline:read` floor and handler-side
    // orchestrator-only refusal as `runnable`.
    ("GET",  "/api/pipelines/runnable/triggers",       Policy::RequiresPermission("pipeline:read")),
    // BLD-24 D4b (`LH-EXTRA-16`): batched per-pipeline trigger tick telemetry
    // posted by `authored_dependency_sensor` and `authored_chain_sensor` for
    // `GET /api/pipelines/{id}/schedule-ticks`. Same `pipeline:read` floor and
    // handler-side orchestrator-only refusal as `lag-checks`.
    ("POST", "/api/pipelines/runnable/trigger-checks", Policy::RequiresPermission("pipeline:read")),
    // BLD-24 D4a (`LH-BLD-1-12`): the consolidated `authored_lag_sensor`
    // batch decision-maker. Same `pipeline:read` floor and handler-side
    // orchestrator-only refusal as `lag-check` below.
    ("POST", "/api/pipelines/runnable/lag-checks",     Policy::RequiresPermission("pipeline:read")),
    // BLD-2: the target-lag sensor's one decision-maker (plan D5). Same
    // floor as `runnable`, and the same handler-side refusal: only the
    // orchestrator's service identity (or a Platform Admin) may ask
    // whether a pipeline is behind its target. `pipeline:read` rather
    // than `pipeline:write` because a check READS state and asks for a
    // run the orchestrator launches itself — it does not mutate the
    // pipeline, which is what the `pipeline:write` routes are for.
    ("POST", "/api/pipelines/runnable/{id}/lag-check", Policy::RequiresPermission("pipeline:read")),
    // BLD-1 / D3: the orchestrator posts a pipeline's `SELECT` here and
    // gets back the rewrite that pipeline's AUTHOR is allowed to run.
    // Same floor as `runnable` above (`pipeline:read`), and the same
    // handler-level narrowing to a service identity or a Platform Admin --
    // this route reveals how a governed table rewrites for any pipeline in
    // any tenant, so it cannot be reachable by someone who merely holds
    // `pipeline:read`.
    ("POST", "/api/pipelines/runnable/{id}/compile",   Policy::RequiresPermission("pipeline:read")),
    // BLD-17 D5: the orchestrator's check before a run's staged rows are made
    // live. Same floor and the same handler-level narrowing as `compile`
    // above: it reads the staging table's columns and runs the blocking rules'
    // SQL, so `pipeline:read` alone must not reach it.
    ("POST", "/api/pipelines/runnable/{id}/publish-check", Policy::RequiresPermission("pipeline:read")),
    // BLD-14 D8: the chain sensor posts one outcome per re-upload and
    // pipeline. Same floor as `lag-check`/`compile` above (`pipeline:read`),
    // with the same handler-side refusal: only the orchestrator's service
    // identity (or a Platform Admin) may record a step.
    ("POST", "/api/pipelines/runnable/{id}/chain-step", Policy::RequiresPermission("pipeline:read")),
    ("GET",  "/api/pipelines/{id}/source",             Policy::RequiresPermission("pipeline:read")),
    ("GET",  "/api/pipelines/{id}/runs",              Policy::RequiresPermission("pipeline:read")),
    // BLD-14 D8: the pipeline page reads the chain's newest outcome. Same
    // read floor as `runs`, with the same `in_scope` gate in the handler:
    // another tenant's id is a 404, not an empty answer.
    ("GET",  "/api/pipelines/{id}/reupload-chain",    Policy::RequiresPermission("pipeline:read")),
    // Plan 1c (R2, day-1): runs × steps matrix for the recovery UI.
    // `pipeline:read` matches `{id}/runs` and `{runId}/steps` — the
    // matrix is "runs for this pipeline" + "steps for each run"
    // composed into one round trip. axum's `matchit` router
    // resolves static segments ahead of path parameters regardless
    // of registration order (PR #57 review F1.10), so the literal
    // `runs/steps` path reaches the matrix handler and a path with
    // a real `runId` reaches the per-run handler — the route
    // registration order in `routes::pipelines_router` is a
    // readability aid, not a correctness requirement, and the
    // matrix-vs-`run_steps` resolution is pinned by
    // `tests/pipeline_routing.rs::both_paths_resolve_to_their_own_handler`.
    ("GET",  "/api/pipelines/{id}/runs/steps",        Policy::RequiresPermission("pipeline:read")),
    ("GET",  "/api/pipelines/{id}/runs/{runId}/steps", Policy::RequiresPermission("pipeline:read")),
    ("GET",  "/api/pipelines/{id}/runs/{runId}/logs",  Policy::RequiresPermission("pipeline:read")),
    ("POST", "/api/pipelines/{id}/trigger",           Policy::RequiresPermission("pipeline:write")),
    // R4 plan 2c: read-side companion to trigger. The handler refuses
    // unknown ids and returns `{ defaultConfig: null, defaultConfigYaml:
    // <yaml>, hasConfig: true }` for any job in Dagster — `pipeline:read`
    // matches `list_pipelines`/`list_pipeline_runs`, the only other
    // places a model can read pipeline state.
    ("GET",  "/api/pipelines/{id}/config-schema",      Policy::RequiresPermission("pipeline:read")),
    ("POST", "/api/pipelines/{id}/status",            Policy::RequiresPermission("pipeline:write")),
    ("POST", "/api/pipelines/{id}/pause",             Policy::RequiresPermission("pipeline:write")),
    ("POST", "/api/pipelines/{id}/resume",            Policy::RequiresPermission("pipeline:write")),
    ("POST", "/api/pipelines/runs/{runId}/cancel",    Policy::RequiresPermission("pipeline:write")),
    ("POST", "/api/pipelines/runs/{runId}/retry",     Policy::RequiresPermission("pipeline:write")),
    // Same posture as the connector tenant-assignment route below —
    // `identity:write`, not `pipeline:write`: this is a governance
    // decision about who may see the row, not a pipeline-operation grant.
    ("PUT",  "/api/pipelines/{id}/tenant",            Policy::RequiresPermission("identity:write")),
    // BLD-1 / D2: same posture as the line above — assigning the user a
    // pipeline reads as decides whose permissions every future run of that
    // row is governed by, which is a governance decision rather than a
    // pipeline-operation grant, so `identity:write` (Platform Admin's
    // `*:*`; no seeded role holds it by name) rather than `pipeline:write`.
    ("PUT",  "/api/pipelines/{id}/run-as",            Policy::RequiresPermission("identity:write")),
    // Dagster `run_failure_sensor` posts to this; the handler then
    // refuses non-service `pipeline:write` holders, mirroring
    // `authored_pipelines::runnable` (a `pipeline:write` user is still
    // not the orchestrator).
    ("POST", "/api/pipelines/events/run-failed",     Policy::RequiresPermission("pipeline:write")),
    // Same posture as the run-failed route above: the
    // `run_status_sensor(SUCCESS)` posts here, and the handler
    // refuses a non-service `pipeline:write` holder. Plan 1f.
    ("POST", "/api/pipelines/events/run-finished",   Policy::RequiresPermission("pipeline:write")),
    // Plan 1f: per-pipeline SLA. `pipeline:write` is the floor — a
    // `pipeline:read` holder can see the row's existence via the runs
    // route but cannot list or set the SLA thresholds themselves.
    ("GET",  "/api/pipelines/{id}/sla",               Policy::RequiresPermission("pipeline:write")),
    ("PUT",  "/api/pipelines/{id}/sla",               Policy::RequiresPermission("pipeline:write")),
    // Plan R4 2b: definition version history. List/get take the same
    // floor as the runs and source routes (`pipeline:read`); restore
    // takes `pipeline:write` because it mutates the row.
    ("GET",  "/api/pipelines/{id}/versions",         Policy::RequiresPermission("pipeline:read")),
    ("GET",  "/api/pipelines/{id}/versions/{version}", Policy::RequiresPermission("pipeline:read")),
    ("POST", "/api/pipelines/{id}/versions/{version}/restore", Policy::RequiresPermission("pipeline:write")),
    // Volume history: the same authorization posture as `/runs` (which
    // is `pipeline:read`); a pipeline-write holder can already set the
    // SLA, so reading the resulting row counts is `pipeline:read`.
    ("GET",  "/api/pipelines/{id}/volume",            Policy::RequiresPermission("pipeline:read")),
];
