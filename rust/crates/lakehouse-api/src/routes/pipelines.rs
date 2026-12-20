//! `GET /api/pipelines`, `GET /api/pipelines/{id}/runs`,
//! `POST /api/pipelines/{id}/trigger` — `Dagster` jobs surfaced as console
//! pipelines.
//!
//! Ports `src/app/api/pipelines/route.ts`,
//! `src/app/api/pipelines/[id]/runs/route.ts`, and
//! `src/app/api/pipelines/[id]/trigger/route.ts`.
//!
//! # Target lag: read here, decided elsewhere
//!
//! This module serialises a pipeline's target lag (`targetLag`, plan D2)
//! and attaches the `lag` measurement the console shows (plan D8), but it
//! decides nothing about it: every "is it fresh enough, run or wait"
//! question is answered once, in [`crate::pipeline_lag`], from the
//! orchestrator's lag-check route. The list therefore reads the state
//! table once for every lag pipeline it is returning instead of asking
//! per pipeline, and the list payload and the detail payload cannot drift
//! apart over what "behind" means, because neither of them is what
//! decides it.

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Json, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use lakehouse_alerts::SilenceSource;
use lakehouse_auth::{Principal, PrincipalId};
use lakehouse_core::ApiError;
use lakehouse_dagster::{
    ConfigValidationOutcome, DgClient, DgError, DgJob, DgRun, ReexecutionStrategy, ScheduleOutcome,
    iso_from_unix_seconds, map_run_status,
};
use lakehouse_notify::EmailSender;
use lakehouse_store::audit::NewAuditEvent;
use lakehouse_store::pipelines::{self, CreatePipelineInput};
use lakehouse_store::{PgPool, StoreError};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::audit_coverage;
use crate::error::{ApiRejection, ApiResult};
use crate::json::ApiJson;
use crate::routes::alerts::ApiSilenceSource;
use crate::routes::authored_pipelines;
use crate::routes::load_alerts;
use crate::routes::support::{extract_json_object, upstream_message};
use crate::state::AppState;

use crate::tenant::TENANT_OWNER;

/// `GET /api/pipelines` — every `Dagster` job, enriched with its most
/// recent run and (first) schedule, unioned with every Postgres-authored
/// pipeline definition (`createPipeline`/`generatePipelineFromPrompt`,
/// Task 2.5) so an authored pipeline is visible immediately rather than
/// vanishing the way an authored governance rule did before the Task 2.3
/// gap fix — see `0007_pipelines.sql`'s header comment.
///
/// # Tenant scoping — authored pipelines only
///
/// `tenant_scope::resolve` decides the authored half only. `Ok(None)` (the
/// caller belongs to zero tenants) means no authored pipeline is listed at
/// all — the store is never queried, fail closed, never "unscoped, show
/// everything." `Some(tenant_id)` filters the authored half
/// (`pipelines::list_pipelines`) to that tenant via a bound
/// `WHERE tenant_id = $1`. A zero-tenant caller still goes through the
/// `Dagster`-job gate below: an earlier version returned `{"pipelines": []}`
/// before that gate ran, so a `"*:*"` operator with no tenant membership
/// lost the whole job list the gate says it may always see.
///
/// # The `Dagster`-job half is a shared surface, gated like the catalog
///
/// A `Dagster` code location is one per deployment and nothing in this
/// schema maps a job to a tenant — migration `0042` adds `tenant_id` to
/// `connector` and `pipeline_definition` only. Filtering the authored
/// half and leaving the jobs visible to every tenant with only a
/// disclosure comment would repeat the same leak the shared catalog's
/// gate exists to close, so this route runs through that same gate
/// (`routes::catalog::catalog_tenant_refusal`): a `"*:*"`
/// principal and a single-tenant deployment are never refused, a member of
/// `CATALOG_TENANT_ID` is never refused once that is set, and everyone else
/// gets the authored half plus an explicit
/// `"dagsterJobs": {"supported": false, "reason": …}` rather than a shorter
/// list that looks complete.
pub async fn list(
    State(state): State<AppState>,
    principal: Option<Extension<Principal>>,
    headers: HeaderMap,
) -> Response {
    if let Err(err) = crate::routes::support::require_full_install(&state) {
        return crate::error::ApiRejection(err).into_response();
    }

    let Some(Extension(principal)) = principal else {
        return ApiRejection(ApiError::unauthorized()).into_response();
    };
    let tenant_id = match crate::tenant_scope::resolve(&principal, &headers) {
        Ok(tenant_id) => tenant_id,
        Err(err) => return ApiRejection(err).into_response(),
    };
    let dagster_jobs_refused =
        match crate::routes::catalog::catalog_tenant_refusal(&state, &principal, &headers).await {
            Ok(refusal) => refusal,
            Err(err) => return ApiRejection(err).into_response(),
        };
    // A Platform Admin with no tenant sees every tenant's authored
    // pipelines, the same rule that already shows them the shared Dagster
    // jobs (`catalog::is_unrestricted`). Without it the admin, who has no
    // tenant, saw no authored pipeline on this list at all.
    let all_tenants = tenant_id.is_none() && crate::routes::catalog::is_unrestricted(&principal);
    match list_body(
        &state.dagster,
        state.pg.as_deref(),
        tenant_id,
        all_tenants,
        dagster_jobs_refused,
    )
    .await
    {
        Ok(body) => (StatusCode::OK, ApiJson(body)).into_response(),
        // `catch (e) { return NextResponse.json({ pipelines: [], error:
        // String(e) }, { status: 503 }); }` in `pipelines/route.ts`.
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            ApiJson(json!({ "pipelines": [], "error": upstream_message(err) })),
        )
            .into_response(),
    }
}

#[derive(Debug, thiserror::Error)]
enum ListError {
    #[error("{0}")]
    Dagster(#[from] DgError),
    #[error("{0}")]
    Store(#[from] lakehouse_store::StoreError),
}

async fn list_body(
    dagster: &DgClient,
    pg: Option<&PgPool>,
    tenant_id: Option<Uuid>,
    all_tenants: bool,
    dagster_jobs_refused: Option<&'static str>,
) -> Result<Value, ListError> {
    // The `Dagster` half is a SHARED, un-tenanted resource — a code
    // location is one per deployment and no table maps a job to a tenant
    // (migration 0042 adds `tenant_id` to `connector` and
    // `pipeline_definition` only). So it is gated by exactly the rule the
    // shared catalog is gated by (`routes::catalog::catalog_tenant_refusal`):
    // refused for a tenant-scoped
    // caller unless an operator has named the owning tenant. When refused,
    // the jobs are not fetched at all — not fetched and filtered out, so a
    // refusal costs no `Dagster` round trip — and the response says so
    // instead of silently returning a shorter list that looks complete.
    let mut pipelines: Vec<Value> = Vec::new();
    if dagster_jobs_refused.is_none() {
        let (jobs, runs) =
            tokio::try_join!(dagster.list_jobs_with_schedules(), dagster.list_runs(100))?;
        // Plan 1f: the "late" / "slaOk" cells need an SLA row per job.
        // SLAs are fetched in one batched query (`list_pipeline_slas`,
        // ANY($1) on the primary key) rather than N round trips — a list
        // page can hold 100+ jobs and a sequential walk would balloon
        // the request. `now_seconds` is read once for the whole response
        // so every row in a single `GET` agrees on the clock. A
        // Postgres-less deployment skips the fetch entirely and the row
        // reports `late: null` / `slaOk: null` — the same honest-null
        // posture as every other measured-but-unknown field on this row.
        let sla_jobs: Vec<&DgJob> = jobs
            .iter()
            // An authored pipeline's `authored__<id>` job is listed once, as
            // its own `pl-` row below, never a second time as a Dagster job.
            .filter(|j| !j.name.starts_with("authored__"))
            .collect();
        let sla_map = match pg {
            Some(pool) => {
                let names: Vec<&str> = sla_jobs.iter().map(|j| j.name.as_str()).collect();
                pipelines::list_pipeline_slas(pool, &names)
                    .await
                    .unwrap_or_default()
            }
            None => std::collections::HashMap::new(),
        };
        let now_seconds = now_unix_seconds();
        pipelines = sla_jobs
            .into_iter()
            .map(|j| {
                let last = last_run_for(&runs, &j.name);
                let last_success_seconds = last_success_for(&runs, &j.name)
                    .and_then(|r| r.start_time)
                    .filter(|t| *t != 0.0);
                let sla = sla_map.get(&j.name);
                dagster_pipeline_row(j, last, last_success_seconds, sla, now_seconds)
            })
            .collect();
    }
    // No tenant means no authored pipeline, not every tenant's: the store
    // is not queried at all, unless the caller is a tenantless Platform
    // Admin (`all_tenants`, decided in `list`).
    if let Some(pg) = pg.filter(|_| tenant_id.is_some() || all_tenants) {
        let filter = pipelines::PipelineFilter {
            tenant_id,
            all_tenants,
        };
        let authored = pipelines::list_pipelines(pg, &filter).await?;
        // BLD-2 plan D8: `targetLag` rides on the serialized row; `lag` is
        // added here because it is a MEASUREMENT the check writes, and one
        // read of many pipelines' state is one query (`AC5` makes it
        // visible on the list too, not only on the page). Both store reads
        // propagate: a swallowed failure would report every lag pipeline as
        // "no check has run", which is a different and wrong claim.
        let lag_ids: Vec<&str> = authored
            .iter()
            .filter(|p| p.target_lag.is_some())
            .map(|p| p.id.as_str())
            .collect();
        let lag_states = pipelines::list_lag_states(pg, &lag_ids).await?;
        let no_readers = crate::pipeline_lag::downstream_without_readers(pg, &authored).await?;
        // BLD-2 review R5 SHOULD-FIX 1: the whole list's chain walks share
        // ONE connection and the stop answers come from the `lag_states`
        // map above — a per-row walk plus a per-upstream state read used
        // to multiply the round trips by rows.
        let upstream_stops =
            crate::pipeline_lag::upstream_stops_for_list(pg, &authored, &lag_states).await?;
        let now = time::OffsetDateTime::now_utc();
        for p in &authored {
            let upstream_stop = upstream_stops
                .get(&p.id)
                .and_then(std::option::Option::as_ref);
            if let Some(val) = authored_pipeline_row(
                p,
                lag_states.get(&p.id),
                now,
                no_readers.contains(&p.id),
                upstream_stop,
            ) {
                pipelines.push(val);
            }
        }
    }
    match dagster_jobs_refused {
        None => Ok(json!({ "pipelines": pipelines })),
        Some(reason) => Ok(json!({
            "pipelines": pipelines,
            "dagsterJobs": { "supported": false, "reason": reason },
        })),
    }
}

/// Build one `Dagster`-job row for `GET /api/pipelines`. `Dagster`'s job/run
/// API carries no per-job lineage and no freshness measurement (`WS2`
/// derives that from Iceberg snapshot timestamps) — `source`, `target`, and
/// `freshnessLagSeconds` are therefore reported as `null` rather than a
/// stamped-on default that every job would share (`WS1` finding J16).
/// `slaOk` is computed from the pipeline's `pipeline_sla` row plus the
/// last successful run, NOT from `WS5`'s `dataset_sla` (which is keyed by
/// warehouse *table* and cannot honestly summarize a single job that may
/// write many tables). Plan 1f wires these together — both `late` and
/// `slaOk` are `null` when no SLA has been configured. `lastRunAt` is
/// `null` when the job has never run instead of an empty string standing
/// in for "never ran". `nextRunAt` (WS4 item G2) is computed server-side
/// from the job's first schedule's cron expression; `null` for a manual
/// job or an uncomputable cron — never a guess.
fn dagster_pipeline_row(
    j: &DgJob,
    last: Option<&DgRun>,
    last_success_seconds: Option<f64>,
    sla: Option<&pipelines::PipelineSla>,
    now_seconds: Option<f64>,
) -> Value {
    let late_value =
        sla.and_then(|s| late(now_seconds, last_success_seconds, s.late_after_seconds));
    // `overDuration` for the most recent run (only meaningful when the run
    // has both a `startTime` and `endTime`). `None` when there is no SLA,
    // no last run, or the last run is still going — see [`over_duration`].
    let last_over = last.and_then(|r| {
        over_duration(
            duration_seconds(r.start_time, r.end_time),
            sla?.max_duration_seconds,
        )
    });
    let sla_ok = match (late_value, last_over) {
        (None, None) => None,
        (late, over) => Some(!late.unwrap_or(false) && !over.unwrap_or(false)),
    };
    json!({
        "id": j.name,
        "name": j.name,
        "kind": "batch",
        "status": last.map_or("unknown", |r| map_run_status(&r.status)),
        "owner": TENANT_OWNER.as_str(),
        "source": Value::Null,
        "target": Value::Null,
        "schedule": schedule_label(j),
        "lastRunAt": last
            .and_then(|r| r.start_time)
            .map_or(Value::Null, |t| Value::String(iso_from_unix_seconds(t))),
        "nextRunAt": next_run_at_json(j),
        "slaOk": sla_ok.map_or(Value::Null, Value::Bool),
        "late": late_value.map_or(Value::Null, Value::Bool),
        "freshnessLagSeconds": Value::Null,
        "targetLag": Value::Null,
        "lag": Value::Null,
    })
}

/// Build one authored-pipeline row for `GET /api/pipelines`.
///
/// `BLD-25` (QA `LH-BLD-15-02`): computes `nextRunAt` using the same cron
/// helper [`dagster_pipeline_row`] uses whenever the pipeline is `ready`, not
/// paused, not target-lag driven, and has a valid 5-field cron schedule;
/// reports `null` otherwise.
///
/// `BLD-2` review R4 BLOCKER 1 (a) / decision R16 + R5 decision R18: the
/// `lag` object comes from the same chain the lag check walks, and the walk
/// stops where the check's own upstream evaluation stops — first open request,
/// deepest first — not from `dependsOn` alone. A pipeline with no target lag
/// is never shown a `lag` object, and its chain was not walked either, so it
/// has no entry in `upstream_stops` at all.
fn authored_pipeline_row(
    p: &pipelines::Pipeline,
    lag_state: Option<&pipelines::PipelineLagState>,
    now: OffsetDateTime,
    no_readers: bool,
    upstream_stop: Option<&crate::pipeline_lag::UpstreamStop>,
) -> Option<Value> {
    let mut val = serde_json::to_value(p).ok()?;
    if let Value::Object(obj) = &mut val {
        obj.insert(
            "nextRunAt".to_owned(),
            authored_next_run_at(p, now).map_or(Value::Null, Value::String),
        );
        obj.insert(
            "lag".to_owned(),
            crate::pipeline_lag::lag_json(
                p.target_lag,
                lag_state,
                now,
                no_readers,
                i32::from(p.max_retries),
                upstream_stop,
            ),
        );
    }
    Some(val)
}

/// Format the next UTC fire time strictly after `now` for `cron_expr` via
/// [`crate::next_run::next_run_at`], or `None` when the expression is not a
/// computable cron schedule. Shared by `Dagster` job rows
/// ([`next_run_at_json`]) and authored pipelines ([`authored_next_run_at`]).
#[allow(
    clippy::cast_precision_loss,
    reason = "a cron next-occurrence Unix timestamp (seconds since epoch) fits exactly in f64 \
              until year 285 million; iso_from_unix_seconds takes f64 for parity with Dagster's \
              own run timestamps"
)]
fn next_run_iso_from_cron(cron_expr: &str, now: OffsetDateTime) -> Option<String> {
    crate::next_run::next_run_at(cron_expr, now)
        .map(|t| iso_from_unix_seconds(t.unix_timestamp() as f64))
}

/// `nextRunAt` for an authored pipeline (`BLD-25`, QA `LH-BLD-15-02`):
/// computed from its 5-field cron `schedule` via [`next_run_iso_from_cron`]
/// only when the pipeline is `ready` (neither `draft` nor `paused`) and has
/// no `target_lag` (a target lag replaces the cron schedule while set,
/// matching `dagster/dispar_orchestrate/authored_factory.py::build_authored_schedule`).
/// Returns `None` otherwise — never a guess for a paused, draft, manual or
/// lag-driven pipeline.
fn authored_next_run_at(pipeline: &pipelines::Pipeline, now: OffsetDateTime) -> Option<String> {
    if pipeline.status != "ready" || pipeline.target_lag.is_some() {
        return None;
    }
    if pipeline.schedule.split_whitespace().count() != 5 {
        return None;
    }
    next_run_iso_from_cron(&pipeline.schedule, now)
}

/// `nextRunAt` for a `Dagster` job (WS4 item G2): the next fire time of its
/// FIRST schedule (same "only the first schedule" rule [`schedule_label`]
/// already follows), computed server-side via [`next_run_iso_from_cron`].
/// `null` for a job with no schedule, or whose cron expression `next_run_at`
/// cannot compute a next occurrence from — never a fabricated guess.
fn next_run_at_json(job: &DgJob) -> Value {
    job.schedules
        .first()
        .and_then(|s| next_run_iso_from_cron(&s.cron_schedule, OffsetDateTime::now_utc()))
        .map_or(Value::Null, Value::String)
}

/// The run with the largest `startTime` for `job_name`, matching the
/// TypeScript's `lastByJob` reduction (`r.startTime ?? 0 > prev.startTime ??
/// 0`, keeping the first row on a tie since `>` is strict).
fn last_run_for<'a>(runs: &'a [DgRun], job_name: &str) -> Option<&'a DgRun> {
    let mut best: Option<&DgRun> = None;
    for r in runs {
        if r.job_name != job_name {
            continue;
        }
        let start = r.start_time.unwrap_or(0.0);
        match best {
            None => best = Some(r),
            Some(prev) if start > prev.start_time.unwrap_or(0.0) => best = Some(r),
            Some(_) => {}
        }
    }
    best
}

/// The most recent SUCCESS run for `job_name`, or `None` if no such run
/// has been recorded. Used by the SLA "late" decision: a pipeline whose
/// only runs are failures / in-progress has no `lastSuccessAt` and is
/// reported as `late: true` when a threshold exists (see [`late`]).
/// Same strict-`>`/first-row-on-tie reduction as [`last_run_for`].
fn last_success_for<'a>(runs: &'a [DgRun], job_name: &str) -> Option<&'a DgRun> {
    let mut best: Option<&'a DgRun> = None;
    for r in runs {
        if r.job_name != job_name || r.status != "SUCCESS" {
            continue;
        }
        let start = r.start_time.unwrap_or(0.0);
        match best {
            None => best = Some(r),
            Some(prev) if start > prev.start_time.unwrap_or(0.0) => best = Some(r),
            Some(_) => {}
        }
    }
    best
}

/// `sched ? cron: ${sched.cronSchedule} (${sched.scheduleState.status}) :
/// "manual"` — only the first schedule is used.
fn schedule_label(job: &DgJob) -> String {
    job.schedules.first().map_or_else(
        || "manual".to_owned(),
        |s| format!("cron: {} ({})", s.cron_schedule, s.schedule_state.status),
    )
}

/// `GET /api/pipelines/{id}/runs` — up to 30 recent runs of one job.
///
/// An unreachable orchestrator answers 200 with an empty list and
/// `unavailable` set, not 503: "there are no runs" and "nobody could be
/// asked" are different answers, and the page that shows them should be
/// able to say which one it got.
///
/// F2.1 (PR #59 review): the route applies [`crate::routes::
/// authored_pipelines::in_scope`] to `pl-` ids before reaching for the
/// orchestrator — an out-of-scope id cannot have a job in Dagster, so
/// returning an empty list would leak the existence of a row in another
/// tenant. Dagster-native ids are un-tenanted (no DB row to check) and
/// proceed as before.
pub async fn runs(
    State(state): State<AppState>,
    principal: Option<Extension<Principal>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(err) = crate::routes::support::require_full_install(&state) {
        return crate::error::ApiRejection(err).into_response();
    }

    // The auth middleware populates `Extension<Principal>` on every
    // `/api/*` request; this is `Some(_)` for a normal HTTP caller. Tool
    // calls bypass the middleware and pass `None`; the helper fails
    // closed (`Restricted(None)` sees nothing) and the route returns
    // the standard 404. The `Option<Extension<Principal>>` shape matches
    // `trigger` / `pause` / `resume` / `cancel_run` for the same reason.
    let Some(Extension(principal)) = principal else {
        return ApiRejection(ApiError::unauthorized()).into_response();
    };
    if let Err(rejection) =
        crate::routes::authored_pipelines::in_scope(state.pg.as_deref(), &principal, &headers, &id)
            .await
    {
        return ApiRejection(rejection.0).into_response();
    }
    let body = runs_body(&state, &id).await;
    (StatusCode::OK, ApiJson(body)).into_response()
}

/// `GET /api/pipelines/{id}/reupload-chain` — the newest chain outcome the
/// page shows as one sentence (BLD-14 D8). It is a page read like [`runs`],
/// so it lives here rather than in the orchestrator-only authored router.
///
/// BLD-14 review R5: the per-tenant gate runs first, exactly as [`runs`]
/// does; an id in another tenant and an unknown id are the same 404.
///
/// # Errors
///
/// 404 for an unknown id or one outside the caller's tenant; 503 with no
/// database; 500 on a store failure.
pub async fn reupload_chain(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    authored_pipelines::in_scope(state.pg.as_deref(), &principal, &headers, &id).await?;
    let pool = pool(&state)?;
    let last = lakehouse_store::pipeline_chain::latest_chain_step(pool, &id).await?;
    Ok(ApiJson(json!({ "last": last })))
}

async fn runs_body(state: &AppState, id: &str) -> Value {
    // An authored pipeline's runs belong to its `authored__<id>` job; the
    // `pl-` id itself names no job, so asking for it always found none.
    let job = if id.starts_with("pl-") {
        authored_pipelines::job_name(id)
    } else {
        id.to_owned()
    };
    // Plan 1f: each run's `overDuration` is computed against the
    // pipeline's `pipeline_sla.max_duration_seconds`. A pool-less
    // deployment (no Postgres) reports `overDuration: null` for every run
    // rather than 200 with `overDuration: false` lying about a SLA that
    // does not exist.
    let max_duration = match state.pg.as_deref() {
        Some(pool) => match pipelines::get_pipeline_sla(pool, id).await {
            Ok(Some(sla)) => sla.max_duration_seconds,
            // No row, or an error reading the SLA: the runs route must
            // keep working (a degraded but truthful answer, per WS5's
            // "failed-to-measure is not measured-as-zero" rule). `null`
            // per run is the honest answer; the route does not 503.
            Ok(None) | Err(_) => None,
        },
        None => None,
    };
    match state.dagster.list_runs_for_job(&job, 30).await {
        Ok(runs) => json!({
            "runs": runs
                .iter()
                .map(|r| run_to_json(r, id, max_duration))
                .collect::<Vec<_>>(),
            "unavailable": Value::Null,
        }),
        Err(err) => {
            tracing::warn!(%err, "pipeline runs: orchestrator unreachable");
            json!({ "runs": [], "unavailable": upstream_message(err) })
        }
    }
}

/// `GET /api/pipelines/{id}/sla` — read a pipeline's `pipeline_sla` row,
/// or 404 when none has been configured (plan 1f).
///
/// Returning `404` here (not an empty envelope) lets the UI distinguish
/// "this pipeline has no SLA yet" from "the SLA cell is unset because the
/// backend is degraded" — the latter goes through the failed-`Ok(None)`
/// path in [`runs_body`] instead.
pub async fn get_sla(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    // F2.1 (PR #59 review): tenant scope check on `pl-` ids. A SLA row
    // is per-pipeline, and revealing "this pipeline has no SLA
    // configured" vs "this SLA exists" is itself a row-existence leak.
    crate::routes::authored_pipelines::in_scope(state.pg.as_deref(), &principal, &headers, &id)
        .await?;
    let pool = pool(&state)?;
    let sla = pipelines::get_pipeline_sla(pool, &id)
        .await
        .map_err(ApiError::from)?;
    match sla {
        Some(sla) => Ok(ApiJson(json!({
            "pipelineId": sla.pipeline_id,
            "maxDurationSeconds": sla.max_duration_seconds,
            "lateAfterSeconds": sla.late_after_seconds,
            "updatedBy": sla.updated_by.to_string(),
            "updatedAt": sla.updated_at,
        }))),
        None => Err(ApiError::NotFound(format!("no SLA configured for {id}")).into()),
    }
}

/// `PUT /api/pipelines/{id}/sla` — upsert a pipeline's `pipeline_sla`
/// row. Both thresholds are optional: `null` clears the column. A zero or
/// negative threshold is rejected at the API boundary (and again at the
/// database CHECK — defense in depth, see `0050_pipeline_sla.sql`).
///
/// The route writes a `pipeline.sla_set` audit event with the principal's
/// own id so the audit trail records "who set what SLA when" — best-effort,
/// a failed audit write does not turn a successful upsert into an error
/// response.
pub async fn put_sla(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    let req: PutSlaBody = parse_body(&body)?;
    if let Some(max) = req.max_duration_seconds
        && max <= 0
    {
        return Err(ApiError::BadRequest(
            "maxDurationSeconds must be positive when set".to_owned(),
        )
        .into());
    }
    if let Some(late) = req.late_after_seconds
        && late <= 0
    {
        return Err(
            ApiError::BadRequest("lateAfterSeconds must be positive when set".to_owned()).into(),
        );
    }
    // F2.1 (PR #59 review): refuse `id` values that are neither an
    // in-scope `pl-` row nor a Dagster job the orchestrator knows
    // about. The pre-fix route accepted any string and silently
    // upserted a `pipeline_sla` row for it (the `pipeline_sla.pipeline_id`
    // column has no FK to `pipeline_definition`, so a typo wrote a
    // phantom row). For `pl-` ids the scope check below is the same
    // one the read side now applies, so the read and write sides agree
    // on "this id exists in the caller's tenant". A non-`pl-` id must
    // match a Dagster job the orchestrator reports (the same list
    // `dagster_detail` uses to 404 unknown jobs).
    if id.starts_with("pl-") {
        crate::routes::authored_pipelines::in_scope(state.pg.as_deref(), &principal, &headers, &id)
            .await?;
    } else {
        match state.dagster.list_jobs_with_schedules().await {
            Ok(jobs) if jobs.iter().any(|j| j.name == id) => {}
            _ => {
                return Err(ApiError::BadRequest(format!(
                    "{id:?} is neither a known pipeline nor a Dagster job"
                ))
                .into());
            }
        }
    }
    let actor = principal.id.uuid();
    let pool = pool(&state)?;
    let sla = pipelines::upsert_pipeline_sla(
        pool,
        &id,
        req.max_duration_seconds,
        req.late_after_seconds,
        actor,
    )
    .await
    .map_err(ApiError::from)?;
    // Best-effort audit: a failed audit write is logged, not propagated.
    // Same posture as `routes::pipelines::trigger`/
    // `routes::connectors::create` and the rest of this file.
    record_pipeline_audit(&state, &principal, "pipeline.sla_set", &id, Value::Null).await;
    Ok(ApiJson(json!({
        "pipelineId": sla.pipeline_id,
        "maxDurationSeconds": sla.max_duration_seconds,
        "lateAfterSeconds": sla.late_after_seconds,
        "updatedBy": sla.updated_by.to_string(),
        "updatedAt": sla.updated_at,
    })))
}

/// `PUT /api/pipelines/{id}/sla` body. Both fields nullable so an empty
/// body is a valid "clear everything" request.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PutSlaBody {
    #[serde(default)]
    pub max_duration_seconds: Option<i32>,
    #[serde(default)]
    pub late_after_seconds: Option<i32>,
}

/// `GET /api/pipelines/{id}/volume` — up to 30 recent runs together with
/// their row counts and the `pipeline_volume_drop` alert outcome per run
/// (plan 1f). Same 30-run window as `/runs`; the volume-drop rule needs at
/// least 5 prior completed runs to make a claim, so 30 gives the most
/// recent run up to 25 samples of history.
///
/// Reviewer fix #3: response shape is `{ runs, medianRows, unavailable }` —
/// `medianRows` is the median of every completed run that reported rows
/// (the same median the drop rule uses — see [`median`]); `unavailable`
/// is a classified non-upstream string when the orchestrator is
/// unreachable, mirroring [`runs_body`]'s degraded branch (so the UI
/// can show "no runs right now, but here's why" rather than confusing
/// it with a hard 503).
pub async fn volume(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(err) = crate::routes::support::require_full_install(&state) {
        return crate::error::ApiRejection(err).into_response();
    }

    // F2.1 (PR #59 review): scope check before asking the orchestrator for
    // a `pl-` id's runs. See `runs` for the rationale — Dagster-native ids
    // are un-tenanted and proceed.
    if let Err(rejection) =
        crate::routes::authored_pipelines::in_scope(state.pg.as_deref(), &principal, &headers, &id)
            .await
    {
        return ApiRejection(rejection.0).into_response();
    }
    let job = if id.starts_with("pl-") {
        authored_pipelines::job_name(&id)
    } else {
        id.clone()
    };
    let body = match state
        .dagster
        .list_runs_for_job_with_materializations(&job, 30)
        .await
    {
        Ok(runs) => volume_body(&runs),
        Err(err) => {
            // AGENTS.md rule 4: never leak upstream detail into a
            // response body. `upstream_message` is `Display`, not the original
            // error's own message — it is the routing layer's fixed
            // string (`routes::support::upstream_message`).
            tracing::warn!(%err, "pipeline volume: orchestrator unreachable");
            json!({
                "runs": [],
                "medianRows": Value::Null,
                "unavailable": upstream_message(err),
            })
        }
    };
    (StatusCode::OK, ApiJson(body)).into_response()
}

/// Build the volume-route body from the dagster fetch's rows. Kept
/// pure for testability (reviewer fix #3's shape test) and shared
/// between the success and the (degenerate) empty-history paths.
fn volume_body(runs: &[lakehouse_dagster::DgRunWithRows]) -> Value {
    // The volume-drop rule compares the *previous* completed runs (in
    // their original time order — older first, so the most recent run's
    // history is everything before it) against the current row count.
    // `DgRunWithRows` arrives most-recent-first from `Dagster`, so reverse
    // for history and skip non-completed runs (a `FAILURE` row with no
    // rows is not part of the median — see the [`drop`] helper).
    let mut history: Vec<i64> = Vec::with_capacity(runs.len());
    let mut entries: Vec<Value> = Vec::with_capacity(runs.len());
    let mut rows_for_median: Vec<i64> = Vec::with_capacity(runs.len());
    for run in runs.iter().rev() {
        let status = run.run.status.as_str();
        let completed = matches!(status, "SUCCESS" | "FAILURE");
        let drop_value = if completed {
            drop(run.rows, &history)
        } else {
            None
        };
        entries.push(json!({
            "runId": run.run.run_id,
            "status": status,
            "startedAt": run.run.start_time.map_or(Value::Null, |t| Value::String(iso_from_unix_seconds(t))),
            "rows": run.rows.map_or(Value::Null, |n| Value::Number(n.into())),
            "drop": drop_value.map_or(Value::Null, Value::Bool),
        }));
        if completed && let Some(rows) = run.rows {
            history.push(rows);
            rows_for_median.push(rows);
        }
    }
    entries.reverse();
    // Plan 1f: `medianRows` is the median of every completed run that
    // reported rows — the same median [`drop`] uses (reviewer fix #3).
    // `None` when no completed run reported rows: the page cannot draw
    // a median line over an empty set, and an honest `null` keeps the
    // chart from inventing a baseline.
    let median_rows = median(&rows_for_median).map_or(Value::Null, |n| Value::Number(n.into()));
    json!({
        "runs": entries,
        "medianRows": median_rows,
        "unavailable": Value::Null,
    })
}

/// `GET /api/pipelines/{id}` — full detail: op graph, config, schedule, and
/// (for an authored pipeline) its stored definition. Dispatches on the
/// `pl-` id prefix exactly like [`pause`]/[`resume`] (WS4 item C1, grand
/// plan §6, closes WS1 T2's "graph tab has nothing real to show").
pub async fn detail(
    State(state): State<AppState>,
    principal: Option<Extension<Principal>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(err) = crate::routes::support::require_full_install(&state) {
        return crate::error::ApiRejection(err).into_response();
    }

    // The auth middleware populates `Extension<Principal>` on every
    // `/api/*` request, so this is `Some(_)` for a normal HTTP caller.
    // Tool calls bypass the middleware and pass `None`; the helper then
    // fails closed (Restricted(None) sees nothing) and the route
    // returns the standard 404. The `Option<Extension<Principal>>` shape
    // matches the same `trigger` / `pause` / `resume` handlers take,
    // all of which the AI tool wrappers already call directly.
    let Some(Extension(principal)) = principal else {
        return ApiRejection(ApiError::unauthorized()).into_response();
    };
    // F2.1 (PR #59 review): scope check before reaching for the row or
    // the orchestrator. `authored_detail` would otherwise load the row
    // (and its `depends_on` + downstream list), leaking the existence
    // of a pipeline in another tenant.
    if let Err(rejection) =
        crate::routes::authored_pipelines::in_scope(state.pg.as_deref(), &principal, &headers, &id)
            .await
    {
        return ApiRejection(rejection.0).into_response();
    }
    if id.starts_with("pl-") {
        return authored_detail(&state, &id, &principal, &headers).await;
    }
    dagster_detail(&state, &id).await
}

/// `GET /api/pipelines/{id}/versions` — list metadata for the definition
/// versions of an authored pipeline (Plan R4 2b). Newest-first, no
/// snapshot column — the list endpoint must scale to a thousand
/// versions without shipping every prior payload each time the UI
/// re-fetches. 404 for non-`pl-` ids, the same posture as `delete` and
/// `update` (`authored_pipelines`): a wrong prefix is "no such
/// pipeline", not "wrong format".
pub async fn list_versions(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<ApiJson<Vec<pipelines::PipelineVersionMeta>>> {
    crate::routes::support::require_full_install(&state)?;

    if !id.starts_with("pl-") {
        return Err(ApiError::NotFound(format!("Pipeline {id} not found")).into());
    }
    // F2.1 (PR #59 review): tenant scope check on top of the prefix
    // check. Same body the existing 404 produces, so a caller cannot
    // tell whether an out-of-scope id exists in another tenant or has
    // simply never been authored.
    crate::routes::authored_pipelines::in_scope(state.pg.as_deref(), &principal, &headers, &id)
        .await?;
    // F2.10 (PR #59 review): use the shared `pool()` helper instead of
    // a hand-rolled `state.pg.as_deref()` + `Internal("requires
    // Postgres")` pair. The helper classifies "no pool" as 503
    // (`Unavailable`), the right status for a deployment / config
    // problem a caller can retry once `DATABASE_URL` is fixed; the
    // hand-rolled `Internal` was a 500 with a string no caller can act
    // on, and not consistent with how every other route in this file
    // (and `routes::identity`, `routes::governance`) reports the same
    // outage.
    let pool = pool(&state)?;
    let versions = pipelines::list_definition_versions(pool, &id)
        .await
        .map_err(ApiError::from)?;
    Ok(ApiJson(versions))
}

/// `GET /api/pipelines/{id}/versions/{version}` — the editable state
/// captured at one version. The restore route rebuilds an
/// `UpdatePipelineInput` from this payload, so the field names here
/// are the `UpdatePipelineInput` snake/camel wire shape (already true
/// because [`pipelines::PipelineDefinitionSnapshot`] serializes with
/// `rename_all = "camelCase"`). 404 for both an unknown version and a
/// non-`pl-` id.
pub async fn get_version(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path((id, version)): Path<(String, i32)>,
) -> ApiResult<ApiJson<pipelines::PipelineDefinitionSnapshot>> {
    crate::routes::support::require_full_install(&state)?;

    if !id.starts_with("pl-") {
        return Err(ApiError::NotFound(format!("Pipeline {id} not found")).into());
    }
    // F2.1 (PR #59 review): tenant scope check before the store read.
    crate::routes::authored_pipelines::in_scope(state.pg.as_deref(), &principal, &headers, &id)
        .await?;
    // F2.10 (PR #59 review): use the shared `pool()` helper (same
    // reasoning as `list_versions` above — 503 / `Unavailable`, no
    // hand-rolled 500).
    let pool = pool(&state)?;
    let snapshot = pipelines::get_definition_version(pool, &id, version)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::NotFound(format!("Pipeline {id} version {version} not found")))?;
    Ok(ApiJson(snapshot))
}

async fn dagster_detail(state: &AppState, job_name: &str) -> Response {
    // `jobs`/`runs` are fetched (and the "does this job even exist" 404
    // decided) BEFORE `job_graph` is awaited — NOT joined together with it
    // via a single `tokio::try_join!` (the plan sketch's shape). `job_graph`
    // itself reports an unknown job as `DgError::Server("job ... not
    // found")` (`lakehouse_dagster::DgClient::job_graph`), which under a
    // combined join would race with the jobs-list lookup and could surface
    // as a fabricated 503 ("service unavailable") for what is really a 404
    // ("this pipeline does not exist") — an unavailable-vs-not-found
    // conflation this module's own honesty rule (never report an outage
    // for a resource that simply isn't there) forbids.
    let (jobs, runs) = match tokio::try_join!(
        state.dagster.list_jobs_with_schedules(),
        state.dagster.list_runs(100),
    ) {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                ApiJson(json!({ "error": upstream_message(err) })),
            )
                .into_response();
        }
    };
    let Some(job) = jobs.iter().find(|j| j.name == job_name) else {
        return (
            StatusCode::NOT_FOUND,
            ApiJson(json!({ "error": format!("Pipeline {job_name} not found") })),
        )
            .into_response();
    };
    let graph = match state.dagster.job_graph(job_name).await {
        Ok(g) => g,
        Err(err) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                ApiJson(json!({ "error": upstream_message(err) })),
            )
                .into_response();
        }
    };
    let last = last_run_for(&runs, job_name);
    let last_success_seconds = last_success_for(&runs, job_name)
        .and_then(|r| r.start_time)
        .filter(|t| *t != 0.0);
    let sla = match pool(state) {
        Ok(pg) => pipelines::get_pipeline_sla(pg, job_name)
            .await
            .unwrap_or(None),
        Err(_) => None,
    };
    let mut body = dagster_pipeline_row(
        job,
        last,
        last_success_seconds,
        sla.as_ref(),
        now_unix_seconds(),
    );
    // `dagster_pipeline_row` always returns a `json!({ ... })` object
    // literal (never an array/scalar) — `if let`, not `.expect()`, so this
    // module stays panic-free even if that invariant is ever violated: a
    // future refactor of `dagster_pipeline_row` that broke it would simply
    // fail to attach `engine`/`graph`/`config`/`definition` rather than
    // crash the request.
    if let Value::Object(obj) = &mut body {
        obj.insert("engine".to_owned(), json!("dagster"));
        // `Dagster`'s job/run API carries no free-text description of its
        // own (same "no lineage, no free-text field" gap
        // `dagster_pipeline_row`'s doc comment already notes for
        // `source`/`target`) — `null`, not the op graph's own docstrings,
        // which are per-op, not per-job.
        obj.insert("description".to_owned(), Value::Null);
        obj.insert(
            "graph".to_owned(),
            json!({
                "ops": graph.ops.iter().map(graph_op_to_json).collect::<Vec<_>>(),
                "edges": graph.edges.iter().map(|e| json!({ "from": e.from, "to": e.to })).collect::<Vec<_>>(),
            }),
        );
        // No stored/authored config exists for a `Dagster`-native job —
        // `[]`, never fabricated.
        obj.insert("config".to_owned(), json!([]));
        obj.insert("definition".to_owned(), Value::Null);
        // Plan 1f: the detail page surfaces the SLA envelope alongside
        // the row. `null` for both cells when no SLA has been configured
        // is the honest "this pipeline has no SLA yet" answer, not a
        // fake row with `0`s.
        obj.insert(
            "sla".to_owned(),
            match sla.as_ref() {
                Some(s) => json!({
                    "pipelineId": s.pipeline_id,
                    "maxDurationSeconds": s.max_duration_seconds,
                    "lateAfterSeconds": s.late_after_seconds,
                    "updatedBy": s.updated_by.to_string(),
                    "updatedAt": s.updated_at,
                }),
                None => Value::Null,
            },
        );
    }
    (StatusCode::OK, ApiJson(body)).into_response()
}

fn graph_op_to_json(op: &lakehouse_dagster::GraphOp) -> Value {
    json!({
        "name": op.name,
        "description": op.description,
        "sourceRef": op.source_ref,
        "commit": op.commit,
        "sql": op.sql,
        // Declared by the op's own code (`op_metadata.source_metadata`),
        // drawn by the console's flowchart on either side of the op.
        "reads": op.reads,
        "writes": op.writes,
    })
}

/// The `pl-` half of [`detail`]: an authored pipeline has no `Dagster` job
/// graph until Phase E's `authored_factory.py` builds one from its stored
/// definition — `"graph": null` here is the honest answer until then,
/// exactly like WS1's T2 empty state, never a fabricated single-op stand-in.
async fn authored_detail(
    state: &AppState,
    id: &str,
    principal: &Principal,
    headers: &HeaderMap,
) -> Response {
    let pool = match pool(state) {
        Ok(pool) => pool,
        Err(err) => return crate::error::ApiRejection(err).into_response(),
    };
    let pipeline = match pipelines::get_pipeline(pool, id).await {
        Ok(Some(p)) => p,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                ApiJson(json!({ "error": format!("Pipeline {id} not found") })),
            )
                .into_response();
        }
        Err(err) => return crate::error::ApiRejection(err.into()).into_response(),
    };
    let definition = match pipelines::get_definition(pool, id).await {
        Ok(def) => def,
        Err(err) => return crate::error::ApiRejection(err.into()).into_response(),
    };
    // F2.2 (PR #59 review): scope both the upstream and the downstream
    // by the caller's tenant before they are built. The detail route
    // already gated on `in_scope` for the row itself, but the
    // surrounding arrays can still leak cross-tenant ids without a
    // second filter. The scope resolution re-uses `principal` and
    // `headers` so the rule stays in lockstep with the gate.
    let scope = match authored_pipelines::resolve_caller_scope(principal, headers) {
        Ok(s) => s,
        Err(err) => return err.into_response(),
    };
    // `Pipeline` (`lakehouse_store::pipelines::Pipeline`) is a plain
    // `#[derive(Serialize)]` struct of `String`/`Option`/`bool` fields, so
    // this serialization cannot fail in practice — but `if let`, not
    // `.expect()`, keeps this route panic-free even if that ever changes:
    // a serialization failure here degrades to an empty envelope rather
    // than a crashed request.
    // The job the orchestrator built for this pipeline, when it has one:
    // its graph is what the flowchart and the run steps refer to.
    let job = authored_pipelines::job_name(id);
    let graph = if pipeline.status == "draft" {
        None
    } else {
        state.dagster.job_graph(&job).await.ok()
    };
    // R3 plan 2a: surface the dependency graph on the detail payload.
    // Upstream is `id, name, lastSuccessAt` for every entry in
    // `pipeline.depends_on` — the freshness field is what the user looks
    // at to read the dependency sensor's skip reason ("upstream X has not
    // had a successful run since this pipeline's last start"). Downstream
    // is every authored pipeline whose `depends_on` contains this id.
    // Dagster-native jobs are not in this DB, so downstream is scoped to
    // authored pipelines; Dagster jobs that happen to be triggered by an
    // authored pipeline are visible via that pipeline's upstream list,
    // not here.
    let upstream = match detail_upstream(state, pool, &pipeline.depends_on, scope).await {
        Ok(u) => u,
        Err(err) => {
            tracing::warn!(error = %err.0, "authored_detail: upstream lookup failed");
            return err.into_response();
        }
    };
    let downstream = match detail_downstream(pool, id, scope).await {
        Ok(d) => d,
        Err(err) => {
            tracing::warn!(error = %err.0, "authored_detail: downstream lookup failed");
            return err.into_response();
        }
    };
    let mut body = serde_json::to_value(&pipeline).unwrap_or_else(|_| json!({}));
    if let Value::Object(obj) = &mut body {
        obj.insert("engine".to_owned(), json!("authored"));
        obj.insert(
            "nextRunAt".to_owned(),
            authored_next_run_at(&pipeline, OffsetDateTime::now_utc())
                .map_or(Value::Null, Value::String),
        );
        // `description` is the author's own text, already in `body`; it
        // used to be overwritten with null here.
        obj.entry("description").or_insert(Value::Null);
        obj.insert(
            "orchestratorJob".to_owned(),
            if graph.is_some() {
                json!(job)
            } else {
                Value::Null
            },
        );
        obj.insert(
            "graph".to_owned(),
            graph.map_or(Value::Null, |g| {
                json!({
                    "ops": g.ops.iter().map(graph_op_to_json).collect::<Vec<_>>(),
                    "edges": g.edges,
                })
            }),
        );
        obj.insert("config".to_owned(), json!([]));
        obj.insert(
            "definition".to_owned(),
            definition.map_or(Value::Null, |d| {
                serde_json::to_value(d).unwrap_or(Value::Null)
            }),
        );
        obj.insert("upstream".to_owned(), json!(upstream));
        obj.insert("downstream".to_owned(), json!(downstream));
        // BLD-2 plan D8: the Freshness panel's `lag` object.
        let lag = match detail_lag(pool, &pipeline).await {
            Ok(lag) => lag,
            Err(err) => {
                tracing::warn!(%err, pipeline_id = %id, "authored_detail: target lag lookup failed");
                return ApiRejection(err.into()).into_response();
            }
        };
        obj.insert("lag".to_owned(), lag);
        // BLD-1 / D2: the author this pipeline reads as, by NAME. The
        // console shows "Reads as: <name>", and it cannot get that from
        // `GET /api/identity/users` -- that route is `identity:read`, which
        // no ordinary role holds, and the people who operate pipelines are
        // Data Engineers, not Platform Admins. Null when no author is
        // recorded, which is the state in which the pipeline does not run.
        obj.insert(
            "runAsName".to_owned(),
            detail_run_as_name(pool, pipeline.run_as).await,
        );
    }
    (StatusCode::OK, ApiJson(body)).into_response()
}

/// Resolve the display name for `pipeline.run_as`, degrading to `Value::Null`
/// on lookup errors so optional author decoration never turns a readable
/// pipeline into a `500`.
async fn detail_run_as_name(pool: &PgPool, run_as: Option<uuid::Uuid>) -> Value {
    let Some(run_as) = run_as else {
        return Value::Null;
    };
    match lakehouse_store::identity::display_name(pool, run_as).await {
        Ok(name) => name.map_or(Value::Null, Value::String),
        Err(err) => {
            tracing::warn!(%err, %run_as, "authored_detail: author name lookup failed");
            Value::Null
        }
    }
}

/// BLD-2 plan D8: the `lag` object for one pipeline's detail payload —
/// what its target is, how far behind it is, and why. Two store reads
/// when the pipeline has a target lag (and none when it has none, which is
/// the common case).
///
/// Both reads fail loudly: a swallowed error would answer "no check has
/// run" for a pipeline that is in fact being checked every 30 seconds,
/// which is a different and wrong claim (`BLD-2-AC5`).
async fn detail_lag(pool: &PgPool, pipeline: &pipelines::Pipeline) -> Result<Value, StoreError> {
    if pipeline.target_lag.is_none() {
        return Ok(crate::pipeline_lag::lag_json(
            None,
            None,
            time::OffsetDateTime::now_utc(),
            false,
            0,
            None,
        ));
    }
    let state = pipelines::get_lag_state(pool, &pipeline.id).await?;
    let no_readers =
        crate::pipeline_lag::downstream_without_readers(pool, std::slice::from_ref(pipeline))
            .await?;
    // BLD-2 review R4 BLOCKER 1 (a) / decision R16 + SHOULD-FIX 3:
    // the answer comes from the SAME chain the check walks (not
    // `dependsOn` alone) and the read propagates with `?` — the old code
    // refused decision R16's answer: it walked `dependsOn` and swallowed
    // every store error with `if let Ok(...)`, so a failing read silently
    // answered "nothing is blocking this pipeline".
    let upstream_stop = crate::pipeline_lag::upstream_stop_of(pool, pipeline).await?;
    Ok(crate::pipeline_lag::lag_json(
        pipeline.target_lag,
        state.as_ref(),
        time::OffsetDateTime::now_utc(),
        no_readers.contains(&pipeline.id),
        i32::from(pipeline.max_retries),
        upstream_stop.as_ref(),
    ))
}

/// Build the `upstream` array for `authored_detail`: one entry per id
/// in `depends_on`, each with its display name and the timestamp of the
/// most recent `SUCCESS` run, or `null` when there has never been one.
/// Dagster-native upstreams and authored upstreams go through the same
/// `list_runs_for_job` path; authored ids are first mapped through
/// `authored_pipelines::job_name` because the orchestrator's `runsOrError`
/// filter matches on `pipelineName`, which is the safe name the factory
/// gives the job. R3 plan 2a.
///
/// F2.2 (PR #59 review): `pl-` ids whose row's `tenant_id` does not
/// match `scope` are dropped before the lookup. A cross-tenant
/// upstream must not appear on the detail response — the existence
/// leak is the bug. Dagster-native upstreams (no `pl-` prefix) are
/// always kept: they are un-tenanted by design.
async fn detail_upstream(
    state: &AppState,
    pool: &PgPool,
    depends_on: &[String],
    scope: authored_pipelines::CallerScope,
) -> Result<Value, ApiRejection> {
    // Fetch the tenant_id for every `pl-` dep in one query, so the
    // scope filter is a single roundtrip regardless of how many
    // upstreams the row has.
    let pl_deps: Vec<String> = depends_on
        .iter()
        .filter(|d| d.starts_with("pl-"))
        .cloned()
        .collect();
    let tenant_ids: std::collections::HashMap<String, Option<uuid::Uuid>> = if pl_deps.is_empty() {
        std::collections::HashMap::new()
    } else {
        let rows: Vec<(String, Option<uuid::Uuid>)> =
            sqlx::query_as("SELECT id, tenant_id FROM pipeline_definition WHERE id = ANY($1)")
                .bind(&pl_deps)
                .fetch_all(pool)
                .await
                .map_err(lakehouse_store::StoreError::from)?;
        rows.into_iter().collect()
    };
    let mut upstream = Vec::with_capacity(depends_on.len());
    for dep in depends_on {
        if dep.starts_with("pl-") {
            // Drop ids the caller cannot see. A row absent from
            // `tenant_ids` is unknown — same no-existence-oracle rule
            // as the per-id 404: never shown on detail.
            let row_tenant = match tenant_ids.get(dep) {
                Some(t) => *t,
                None => continue,
            };
            if !authored_pipelines::matches_scope(scope, row_tenant) {
                continue;
            }
        }
        let (display_name, job_lookup_name) = if dep.starts_with("pl-") {
            // `get_pipeline` on an unknown id returns `Ok(None)`; we
            // emit `name = null` rather than 500ing the whole detail
            // route — a missing upstream is a configuration drift (an
            // id renamed out from under `depends_on`) and the user
            // needs to see the rest of the page to diagnose it. (The
            // scope filter above already dropped unknown ids, so this
            // branch only fires when the row exists but a concurrent
            // delete won the race.)
            let display = match pipelines::get_pipeline(pool, dep).await? {
                Some(p) => p.name,
                None => String::new(),
            };
            (display, authored_pipelines::job_name(dep))
        } else {
            (dep.clone(), dep.clone())
        };
        // `list_runs_for_job(limit=50)` is what `runs.rs` already uses
        // for the per-pipeline runs list — the smallest bound where a
        // skipped upstream (no runs in the last 30 days) reliably
        // returns the most recent SUCCESS instead of paging the full
        // history. The sensor itself uses `limit=1`; the detail view
        // wants more context than that.
        let last_success_at = match state.dagster.list_runs_for_job(&job_lookup_name, 50).await {
            Ok(runs) => runs
                .iter()
                .find(|r| r.status == "SUCCESS")
                .and_then(|r| r.end_time),
            Err(err) => {
                tracing::warn!(%err, job=%job_lookup_name, "upstream runs lookup failed");
                // Orchestrator unreachable is a degraded-but-not-fatal
                // condition here; surface `null` and let the page render
                // with the freshness field missing rather than 500 the
                // whole detail page.
                None
            }
        };
        upstream.push(json!({
            "id": dep,
            "name": display_name,
            "lastSuccessAt": last_success_at,
        }));
    }
    Ok(json!(upstream))
}

/// Build the `downstream` array for `authored_detail`: every authored
/// pipeline whose `depends_on` contains `this_id`, with its display
/// name. R3 plan 2a.
///
/// F2.2 (PR #59 review): a downstream in another tenant is not
/// listed. A cross-tenant downstream leak would tell the caller
/// "tenant B has a pipeline that depends on me", which is the
/// existence oracle F2.2 fixes.
async fn detail_downstream(
    pool: &PgPool,
    this_id: &str,
    scope: authored_pipelines::CallerScope,
) -> Result<Value, ApiRejection> {
    let rows = authored_pipelines::collect_authored_depends_on_with_tenants(pool, None).await?;
    let mut downstream = Vec::new();
    for (id, deps, tenant_id) in rows {
        if !deps.iter().any(|d| d == this_id) {
            continue;
        }
        if !authored_pipelines::matches_scope(scope, tenant_id) {
            continue;
        }
        // Same `display_name` rule as upstream: empty when the row has
        // been deleted between `collect_authored_depends_on` and
        // `get_pipeline` (drift, not 500). Authored pipelines are the
        // only kind that can appear here — Dagster jobs' dependency
        // relationships live in code, not in the DB.
        let display_name = match pipelines::get_pipeline(pool, &id).await? {
            Some(p) => p.name,
            None => String::new(),
        };
        downstream.push(json!({
            "id": id,
            "name": display_name,
        }));
    }
    Ok(json!(downstream))
}

/// `GET /api/pipelines/{id}/source?op=<sourceRef>` — read-only op source
/// text (WS4 item C2, grand plan §6's path-traversal risk item). `id` is
/// accepted but not otherwise used to scope the lookup — the allowlist is
/// global to the one code location this API image ships alongside
/// (`crate::state::AppState::pipeline_source_allowlist`); it is kept in
/// the path for contract symmetry with the other three new routes and
/// because a future multi-code-location deployment would need it.
///
/// For an authored `pl-…` id, the orchestrator actually has the job under
/// the `authored__<id>` name (the factory in
/// `dagster/dispar_orchestrate/authored_factory.py` builds one job per
/// `pl-…` row and replaces every non-alnum/underscore character with `_`),
/// so the `Dagster` `job_graph` call is dialed with that mapped form, not
/// the raw path id. A Dagster-native id (anything else that does not start
/// with `pl-`) is passed through verbatim.
///
/// # Tenant scope (F2.1)
///
/// An out-of-scope `pl-…` id is refused with 404 and the standard
/// `"Pipeline <id> not found"` body — the same no-existence-oracle posture
/// every other per-id route applies (see
/// [`authored_pipelines::in_scope`]). A Dagster-native id is un-tenanted
/// (the orchestrator is the source of truth, not Postgres) and is not
/// subject to the per-id scope rule.
///
/// # Security
///
/// `op` is CALLER-SUPPLIED, hostile input. It is never concatenated into a
/// filesystem path: `crate::pipeline_source::read_source` resolves the
/// file half through a pre-built [`crate::pipeline_source::SourceAllowlist`]
/// (an exact-key `HashMap` lookup), so a `..`, absolute path, symlink
/// escape, or encoded variant simply never matches a key and is refused
/// before any `std::fs` call touches it. `commit` provenance is checked
/// against a FRESH `job_graph` call's own `commit` metadata — NEVER from a
/// `commit` query parameter (which would be exactly as caller-controllable
/// as `op` itself, and so exactly as untrustworthy).
///
/// # Errors
///
/// 400 if `op` is missing; 404 if `id` starts with `pl-` and the caller's
/// scope does not admit it (same body as an unknown id); 409 if `op` does
/// not name any real op in the job's current graph (its `commit` is then
/// unknowable — see below — never silently 404'd, since "op unknown" and
/// "commit unverifiable" would otherwise be indistinguishable to a caller)
/// or if a real op's own `commit` metadata does not match this image's
/// `GIT_SHA` (`crate::pipeline_source::check_commit`); 404 if the commit
/// check passes but `sourceRef` is still not in the allowlist or its
/// function is not found within it; 503 if the `Dagster` `job_graph`
/// lookup itself fails.
pub async fn source(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(params): Query<SourceQuery>,
) -> Response {
    if let Err(err) = crate::routes::support::require_full_install(&state) {
        return crate::error::ApiRejection(err).into_response();
    }

    // F2.1 (PR #59 review): scope check on `pl-` ids before dialing
    // `Dagster`. A Dagster-native id is un-tenanted by design and
    // passes through unchanged. The `404` body matches the standard
    // unknown-id body, so the caller cannot tell whether an
    // out-of-scope id exists in another tenant or simply has never
    // been authored.
    if let Err(rejection) =
        authored_pipelines::in_scope(state.pg.as_deref(), &principal, &headers, &id).await
    {
        return ApiRejection(rejection.0).into_response();
    }
    let Some(op_ref) = params.op else {
        return (
            StatusCode::BAD_REQUEST,
            ApiJson(json!({ "error": "missing ?op=" })),
        )
            .into_response();
    };
    // The Dagster factory wraps every authored `pl-…` job under
    // `authored__<safe_id>` (see [`authored_pipelines::job_name`]); a
    // Dagster-native job name (anything not starting with `pl-`) is
    // dialed as-is.
    let job_name = if id.starts_with("pl-") {
        authored_pipelines::job_name(&id)
    } else {
        id.clone()
    };
    let graph = match state.dagster.job_graph(&job_name).await {
        Ok(g) => g,
        Err(err) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                ApiJson(json!({ "error": upstream_message(err) })),
            )
                .into_response();
        }
    };
    let op_commit = graph
        .ops
        .iter()
        .find(|o| o.source_ref.as_deref() == Some(op_ref.as_str()))
        .and_then(|o| o.commit.as_deref());
    if let Err(err) = crate::pipeline_source::check_commit(op_commit, &state.config.git_sha) {
        return (
            StatusCode::CONFLICT,
            ApiJson(json!({ "error": err.to_string() })),
        )
            .into_response();
    }
    match crate::pipeline_source::read_source(&state.pipeline_source_allowlist, &op_ref) {
        Ok(text) => (
            StatusCode::OK,
            ApiJson(json!({
                "sourceRef": op_ref,
                "commit": state.config.git_sha,
                "language": "python",
                "text": text,
            })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::NOT_FOUND,
            ApiJson(json!({ "error": "source not available for this build" })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct SourceQuery {
    op: Option<String>,
}

/// `GET /api/pipelines/{id}/runs/{runId}/steps` — per-step status and row
/// counts for one run (WS4 item C3, closes WS1 T3 for real
/// materializations). `id` is accepted for URL symmetry with the other
/// run-scoped routes but not used to filter — a `runId` already uniquely
/// identifies a run in `Dagster`.
///
/// # Errors
///
/// 503 if the `Dagster` `run_steps` lookup fails. An unknown `runId`
/// itself is not a distinct error case here —
/// [`lakehouse_dagster::DgClient::run_steps`] reports it as an empty
/// `Vec` (its own doc comment: "nothing to show", not "an error"), so this
/// route responds `200 { "steps": [] }`, never a fabricated 404 for a run
/// this client cannot actually tell apart from "no steps recorded yet".
pub async fn run_steps(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path((_id, run_id)): Path<(String, String)>,
) -> Response {
    if let Err(err) = crate::routes::support::require_full_install(&state) {
        return crate::error::ApiRejection(err).into_response();
    }

    // F2.1 (PR #59 review): the path's `id` is unused (the
    // orchestrator's `runSteps` keys on `runId` alone), so the scope
    // check has to come from the run's `pipelineName`. An
    // `authored__<id>` name maps back to `pl-<id>` and goes through
    // `in_scope`; a `Dagster`-native name is un-tenanted and proceeds.
    if let Err(rejection) =
        enforce_run_id_pipeline_scope(&state, &principal, &headers, &run_id).await
    {
        return rejection;
    }
    match state.dagster.run_steps(&run_id).await {
        Ok(steps) => (
            StatusCode::OK,
            ApiJson(json!({ "steps": steps.iter().map(step_to_json).collect::<Vec<_>>() })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            ApiJson(json!({ "error": upstream_message(err) })),
        )
            .into_response(),
    }
}

fn step_to_json(s: &lakehouse_dagster::RunStep) -> Value {
    json!({
        "stepKey": s.step_key,
        // Reuses the existing `map_run_status` rather than sending
        // Dagster's raw step-status vocabulary — the TS contract (Phase F)
        // types this field EntityStatus, matching every other status the
        // API already sends, so the frontend needs no second, Dagster-
        // specific status mapper of its own. A step status
        // `map_run_status` doesn't recognize (e.g. "SKIPPED", which it
        // never returns since it was written for RUN-level statuses)
        // falls through to its existing "unknown" catch-all -- honest,
        // not a fabricated guess at which EntityStatus it should be.
        "status": map_run_status(&s.status),
        "startMs": s.start_ms,
        "endMs": s.end_ms,
        "materializations": s.materializations.iter().map(|m| json!({
            "assetKey": m.asset_key, "rows": m.rows,
        })).collect::<Vec<_>>(),
        // Plan 1c: every retry attempt is its own attempt record on the
        // Dagster side; the count of records is the count of attempts.
        // 0 means "never even started" — a step without an `attempts`
        // entry, which can happen for a queued step before the daemon
        // touches it. The TS contract types this as a non-null number;
        // we never send `null`, so the UI does not need an "unknown"
        // branch.
        "attempts": s.attempts,
    })
}

/// Plan 1c (R2, day-1): `GET /api/pipelines/{id}/runs/steps` — a runs ×
/// steps matrix for the recovery UI: every recent run of the pipeline,
/// each row carrying the status and duration of every step `Dagster`
/// reports for that run. One GraphQL round trip (`runsOrError` with a
/// nested `stepStats` projection), so a console page that today makes
/// one `list_runs_for_job` + N `run_steps` round trips collapses to a
/// single request.
///
/// Same `pl-` vs dagster id dispatch as [`runs`]: an authored
/// pipeline's runs belong to the `authored__<id>` job.
///
/// When `Dagster` is unreachable, the route returns an EMPTY matrix
/// with an `"unavailable"` field rather than a 503 — the recovery page
/// already shows "orchestrator unreachable" for the same shape (see
/// [`runs_body`]); a fabricated list of runs would silently lose the
/// signal that something is wrong.
pub async fn runs_step_matrix(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(err) = crate::routes::support::require_full_install(&state) {
        return crate::error::ApiRejection(err).into_response();
    }

    // F2.1 (PR #59 review): scope check before the orchestrator lookup.
    // See `runs` for the rationale.
    if let Err(rejection) =
        crate::routes::authored_pipelines::in_scope(state.pg.as_deref(), &principal, &headers, &id)
            .await
    {
        return ApiRejection(rejection.0).into_response();
    }
    let job = if id.starts_with("pl-") {
        authored_pipelines::job_name(&id)
    } else {
        id.clone()
    };
    match state.dagster.list_runs_with_steps_for_job(&job, 30).await {
        Ok(runs) => (
            StatusCode::OK,
            ApiJson(json!({
                "runs": runs.iter().map(run_with_steps_to_json).collect::<Vec<_>>(),
                "unavailable": Value::Null,
            })),
        )
            .into_response(),
        Err(err) => {
            // F2.7: the upstream GraphQL `errors[].message` text is
            // already logged inside `DgClient::list_runs_with_steps_for_job`
            // via `tracing::warn!`; the route body's `unavailable`
            // field is the FIXED text — `js_error(err)` would have
            // surfaced Dagster's own message ("Error: …"), which the
            // route deliberately does not return.
            tracing::warn!(%err, "pipeline runs/steps: orchestrator unreachable");
            (
                StatusCode::OK,
                ApiJson(json!({
                    "runs": [],
                    "unavailable": "Error: orchestrator error",
                })),
            )
                .into_response()
        }
    }
}

fn run_with_steps_to_json(r: &lakehouse_dagster::RunWithSteps) -> Value {
    json!({
        "id": r.run_id,
        "status": map_run_status(&r.status),
        // A timestamp `Dagster` did not observe is a fabricated
        // measurement (WS4 item G1); `startTime` is `None` until the
        // run has actually started, and the field stays `null` rather
        // than defaulting to `now()` or the request time.
        "startedAt": r.start_time.map_or(Value::Null, |t| {
            Value::String(iso_from_unix_seconds(t))
        }),
        "steps": r.steps.iter().map(|s| json!({
            "stepKey": s.step_key,
            "status": map_run_status(&s.status),
            "durationMs": s.duration_ms,
        })).collect::<Vec<_>>(),
    })
}

/// Hard cap on log lines a single `GET .../logs` request may return,
/// REGARDLESS of what the caller's `?limit=` asks for (WS4 item C4, grand
/// plan §6's "log streaming must not leak" risk item). `Dagster` op logs
/// can echo arbitrarily large payloads (a misbehaving op printing a full
/// row), and an unbounded page size would let one request pull an entire
/// run's log history into a single response.
pub(crate) const MAX_LOG_LINES_PER_PAGE: u32 = 500;

/// `GET /api/pipelines/{id}/runs/{runId}/logs?cursor=&limit=` — a bounded,
/// monotonic page of log lines (WS4 item C4). `limit` is clamped to
/// [`MAX_LOG_LINES_PER_PAGE`] regardless of what the caller requests. The
/// cursor itself is `Dagster`'s own opaque `logsForRun` cursor, passed
/// straight through as `afterCursor` on the next call — never
/// re-interpreted or re-encoded here — so paging strictly forward through
/// it can neither skip an event (each page starts exactly where the last
/// one's `cursor` left off) nor duplicate one (an already-returned event
/// is never re-included by `Dagster`'s own cursor semantics) under
/// repeated polling.
///
/// # Who can read these logs
///
/// Op log MESSAGE TEXT is passed through verbatim — an op that logs a
/// value it shouldn't (a connection string on error, a row's contents)
/// makes that value visible to anyone this route's
/// `Policy::RequiresPermission("pipeline:read")` gate admits. Verified
/// against `rust/migrations/0002_seed_identity.sql`, `pipeline:read` is
/// granted only to the seeded Data Engineer role (`pipeline:*`) and
/// Platform Admin (`*:*`) — never to a viewer/analyst-shaped role, and the
/// `dagster-orchestrator` service identity itself holds `pipeline:run`
/// (used to trigger/list), not `pipeline:read`, so a `Dagster`-side
/// credential cannot read its own run logs back through this route. This
/// is an operator-scoped surface today, not a general one — **if a future
/// role grant widens `pipeline:read`, it widens run-log visibility by the
/// same amount**, which is not automatically revisited by this route.
///
/// # Errors
///
/// 404 if `run_id` names a run `Dagster` reports as not found
/// (`RunNotFoundError`); 503 if the `Dagster` `run_logs` call fails for
/// any other reason, via [`upstream_message`], same as every other `Dagster`-
/// backed route in this module — `upstream_message` wraps `DgError`'s own
/// `Display` (a client-generated summary already truncated/shaped by
/// `lakehouse_dagster`, never a raw HTTP response body or stack trace),
/// not a fresh classification step of its own; a transport-level failure
/// is the fixed string `"fetch failed"` (`DgError::Transport`'s own doc
/// comment), while a typed `Dagster` GraphQL failure's `message` field
/// passes through — the same posture every other route here already
/// takes for a `Dagster` failure.
pub async fn run_logs(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path((_id, run_id)): Path<(String, String)>,
    Query(params): Query<LogsQuery>,
) -> Response {
    if let Err(err) = crate::routes::support::require_full_install(&state) {
        return crate::error::ApiRejection(err).into_response();
    }

    // F2.1 (PR #59 review): scope check from the run's `pipelineName`;
    // see `run_steps` for the rationale.
    if let Err(rejection) =
        enforce_run_id_pipeline_scope(&state, &principal, &headers, &run_id).await
    {
        return rejection;
    }
    let limit = params.limit.unwrap_or(200).min(MAX_LOG_LINES_PER_PAGE);
    match state
        .dagster
        .run_logs(&run_id, params.cursor.as_deref(), limit)
        .await
    {
        Ok(page) => (
            StatusCode::OK,
            ApiJson(json!({
                "lines": page.lines.iter().map(|l| json!({
                    "ts": l.ts, "level": l.level, "stepKey": l.step_key, "message": l.message,
                })).collect::<Vec<_>>(),
                "cursor": page.cursor,
            })),
        )
            .into_response(),
        // `DgError::Server` here carries `Dagster`'s own `message` field,
        // not its `__typename` -- `lakehouse_dagster::DgClient::run_logs`
        // returns the message text verbatim for any non-`EventConnection`
        // response (`RunNotFoundError`, `PythonError`), so this route
        // cannot switch on the typename directly. Live-verified against
        // this repository's own Dagster 1.13.20 stack (a `logsForRun`
        // query against a bogus `runId`): `RunNotFoundError.message` is
        // literally `"Pipeline run <id> could not be found."` -- matched
        // on that real, observed substring, NOT the plan sketch's
        // `.contains("NotFound")` (which never appears in the message
        // text itself, only in the typename `DgError::Server` discards).
        Err(DgError::Server(msg)) if msg.contains("could not be found") => (
            StatusCode::NOT_FOUND,
            ApiJson(json!({ "error": format!("run {run_id} not found") })),
        )
            .into_response(),
        // Never forward the raw Dagster error body -- `upstream_message` classifies
        // it the same way every other Dagster-backed route in this file
        // does.
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            ApiJson(json!({ "error": upstream_message(err) })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct LogsQuery {
    pub(crate) cursor: Option<String>,
    pub(crate) limit: Option<u32>,
}

fn run_to_json(r: &DgRun, pipeline_id: &str, max_duration_seconds: Option<i32>) -> Value {
    let dur = duration_seconds(r.start_time, r.end_time);
    json!({
        "id": r.run_id,
        "pipelineId": pipeline_id,
        "status": map_run_status(&r.status),
        "startedAt": r.start_time.map_or_else(String::new, iso_from_unix_seconds),
        "endedAt": r.end_time.map(iso_from_unix_seconds),
        // WS1 task 1.2: Dagster's run record carries no row counts. WS4
        // reads them from step materializations; until then null says "not
        // measured" rather than 0 claiming "measured none". Row counts
        // aside, `costUnits` used to carry the run's duration in seconds
        // under a currency-sounding name, which the console then formatted
        // as currency-like units — an honest `durationSeconds` replaces it.
        "processed": Value::Null,
        "accepted": Value::Null,
        "rejected": Value::Null,
        "retried": Value::Null,
        "costUnits": Value::Null,
        "durationSeconds": dur,
        // Plan 1f: per-run duration SLA outcome. `null` when no SLA is
        // configured (`maxDurationSeconds = None`) or the run is still
        // going — the same honest-null posture [`run_to_json`] takes for
        // every other measured-but-unknown field here.
        "overDuration": over_duration(dur, max_duration_seconds)
            .map_or(Value::Null, Value::Bool),
        // When the run was created. The gap to `startedAt` is queue and
        // launch time, which the console shows apart from run time.
        "queuedAt": r.creation_time.map(iso_from_unix_seconds),
        "parentRunId": r.parent_run_id,
        "rootRunId": r.root_run_id,
        "trigger": run_trigger(r),
    })
}

/// What launched a run, read from the tags `Dagster` itself writes. A run
/// with none of them was launched by hand or through the API, which is
/// what `"manual"` means here; it does not claim a particular person.
fn run_trigger(r: &DgRun) -> Value {
    let tag = |key: &str| {
        r.tags
            .iter()
            .find(|t| t.key == key)
            .map(|t| t.value.clone())
    };
    if let Some(name) = tag("dagster/schedule_name") {
        json!({ "kind": "schedule", "name": name })
    } else if let Some(trigger) =
        tag("lakehouse/trigger").filter(|v| matches!(v.as_str(), "lag" | "dependency" | "chain"))
    {
        // BLD-24 D4a/D4b: the three consolidated sensors (`authored_lag_sensor`,
        // `authored_dependency_sensor`, `authored_chain_sensor`) stamp
        // `lakehouse/trigger = "lag" | "dependency" | "chain"` so run trigger
        // labels stay explicit independent of per-pipeline sensor names.
        json!({ "kind": "sensor", "name": trigger })
    } else if let Some(name) = tag("dagster/sensor_name") {
        let normalized = if name == authored_pipelines::AUTHORED_LAG_SENSOR_NAME
            || (name.starts_with("authored__") && name.ends_with("_lag"))
        {
            "lag".to_owned()
        } else if name == authored_pipelines::AUTHORED_DEPENDENCY_SENSOR_NAME
            || (name.starts_with("authored__") && name.ends_with("_after"))
        {
            "dependency".to_owned()
        } else if name == authored_pipelines::AUTHORED_CHAIN_SENSOR_NAME
            || (name.starts_with("authored__") && name.ends_with("_chain"))
        {
            "chain".to_owned()
        } else {
            name
        };
        json!({ "kind": "sensor", "name": normalized })
    } else if let Some(name) = tag("dagster/backfill") {
        json!({ "kind": "backfill", "name": name })
    } else if r.parent_run_id.is_some() {
        json!({ "kind": "retry", "name": Value::Null })
    } else {
        json!({ "kind": "manual", "name": Value::Null })
    }
}

/// How long a finished run took, in seconds. `None` while it is still
/// running, or when the orchestrator reported no timestamps.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "run durations here are small, non-negative second counts"
)]
fn duration_seconds(start: Option<f64>, end: Option<f64>) -> Option<i64> {
    match (start, end) {
        (Some(s), Some(e)) if s != 0.0 && e != 0.0 => Some((e - s).round() as i64),
        _ => None,
    }
}

/// `Dagster`'s `startTime` (unix seconds) as an `OffsetDateTime` (BLD-11 F1,
/// D1). A missing or out-of-range time writes no `last_run_at` — never a
/// fabricated `now`. The fractional second is dropped, the same conversion
/// `pipeline_lag::settle_request` applies to this field when it records a
/// consumed run's start.
#[allow(
    clippy::cast_possible_truncation,
    reason = "Dagster run start times are unix seconds; the fractional part is dropped on purpose, matching pipeline_lag::settle_request"
)]
fn run_started_at(start: Option<f64>) -> Option<OffsetDateTime> {
    start.and_then(|seconds| OffsetDateTime::from_unix_timestamp(seconds as i64).ok())
}

/// Record a confirmed run's start as the pipeline's `last_run_at` (BLD-11 F1,
/// D1, D2). A store failure is reported through `upstream_error` and
/// deliberately does not fail the run event: alerts are the event's job, the
/// timestamp is a by-product. A missing `start_time` writes nothing.
async fn note_last_run(pool: &PgPool, pipeline_id: &str, start: Option<f64>) {
    let Some(started_at) = run_started_at(start) else {
        return;
    };
    if let Err(err) = pipelines::record_last_run(pool, pipeline_id, started_at).await {
        // BLD-11 F1: a timestamp by-product must never fail a run event that
        // has already confirmed the run with Dagster; log it with a reference.
        let _ = crate::upstream_error::store(&crate::upstream_error::STORE, &err);
    }
}

/// Pipeline SLA "late" decision (plan 1f). Re-exported from
/// `lakehouse_alerts::late` so the runs/detail routes and the alerts
/// crate's `evaluate_pipeline_late` share one implementation. The
/// strict-`>` boundary is the same rule the alerts crate enforces,
/// mutation-tested by `late_is_false_when_gap_is_exactly_the_threshold`
/// in `lakehouse_alerts::tests::sla_helpers`.
fn late(
    now_seconds: Option<f64>,
    last_success_seconds: Option<f64>,
    late_after_seconds: Option<i32>,
) -> Option<bool> {
    lakehouse_alerts::late(now_seconds, last_success_seconds, late_after_seconds)
}

/// Per-run "over its duration SLA" decision (plan 1f).
///
/// * `max_duration_seconds = None` — no duration SLA: returns `None`, never
///   `false`. The runs route reports `overDuration: null` per run in this
///   case.
/// * `duration_seconds = None` — the run is still going (no `endTime` from
///   `Dagster`): returns `None`. A still-running run is not "over" yet.
/// * Both present — returns `Some(duration > max_duration_seconds)`.
///   STRICT inequality, matching [`late`].
fn over_duration(duration_seconds: Option<i64>, max_duration_seconds: Option<i32>) -> Option<bool> {
    let max = max_duration_seconds?;
    let dur = duration_seconds?;
    Some(dur > i64::from(max))
}

/// Row-volume "drop" decision (plan 1f).
///
/// * `current_rows = None` — null rows: returns `None`. A run with no
///   measured rows is not a "drop"; it is a measurement gap.
/// * `prior_rows.len() < MIN_SAMPLES` (5) — not enough history: returns
///   `None`. "Not enough history" is honest, never silently `false` (the
///   test `drop_is_null_when_history_is_below_min_samples` pins this).
/// * `prior_rows.len() >= MIN_SAMPLES` — returns
///   `Some(current < 0.5 × median(prior_rows))` with STRICT inequality:
///   exactly half the median is **not** a drop.
fn drop(current_rows: Option<i64>, prior_rows: &[i64]) -> Option<bool> {
    // Floor for "enough history" — pinned by the spec and by the test
    // `drop_is_null_when_history_is_below_min_samples`. Lowering to 4
    // makes that test fail.
    const MIN_SAMPLES: usize = 5;
    let current = current_rows?;
    if prior_rows.len() < MIN_SAMPLES {
        return None;
    }
    // Unreachable past the MIN_SAMPLES guard (a 5+ element slice always
    // has a median), but `None` is the correct answer for an empty
    // history anyway — the rule cannot decide, so propagate rather than
    // assert.
    let med = median(prior_rows)?;
    // Compare in f64 — truncating the THRESHOLD to i64 would change the
    // boundary (median 41, current 20: a drop at 20.5, not at 20).
    #[allow(
        clippy::cast_precision_loss,
        reason = "row counts are far below f64's exact range"
    )]
    Some((current as f64) < half_median(med))
}

/// Median of a non-empty `i64` slice, matching the same upper-of-middle
/// convention the `drop` rule uses (`sorted[n/2]` for even-length inputs).
/// Plan 1f's volume route surfaces this as `medianRows` for the
/// console's chart, so it has to be the same function (not "the same
/// arithmetic done twice and trusted to stay in sync"). `None` for an
/// empty slice — there is no median of nothing.
fn median(rows: &[i64]) -> Option<i64> {
    let mut sorted: Vec<i64> = rows.to_vec();
    sorted.sort_unstable();
    sorted.get(sorted.len() / 2).copied()
}

/// Half the median — the threshold the drop rule compares against.
/// Hoisted so `drop` and the volume route's documented half-median
/// threshold share the exact same arithmetic. `i64 → f64` cast is
/// exact for every row count a warehouse would ever emit (the half
/// comparison needs the float so an exact-half row is NOT a drop).
#[allow(clippy::cast_precision_loss, reason = "row counts fit in f64")]
fn half_median(median: i64) -> f64 {
    (median as f64) * 0.5
}

/// The `NewAuditEvent` [`trigger`]/[`create`]/[`pause`]/[`resume`] each
/// write on success — a pure, unit-tested helper (WS5 item D4), mirroring
/// `routes::connectors::connector_audit_event`'s pattern:
/// `resource_kind: "pipeline"` paired with the pipeline/job's own id is
/// this task's own choice (T16's fixed scope covers query history,
/// approvals, and connector detail only — not these two sites, per the
/// Phase D preamble). `outcome` is always `"executed"`: every call site
/// below only calls this on ITS OWN success path, so there is no failure
/// outcome for this helper to encode.
///
/// `args` is the structured side-channel for action-specific data the
/// generic `resource_kind`/`resource_id`/`run_id`/`approval_id`/
/// `session_id` columns do not already capture. R4 plan 2c uses it for
/// [`trigger`]: the TOP-LEVEL keys of the run config (NEVER the values)
/// land in `args["configKeys"]` so a future reader can answer "this
/// launch supplied a `connector_id` field" without the column carrying
/// the payload. Other call sites pass `Value::Null`.
///
/// `principal_kind` comes from [`Principal::kind_for_audit`], never
/// [`Principal::provider`] — same CHECK this crate's other audit sites
/// satisfy.
fn pipeline_audit_event(
    principal: &Principal,
    action: &str,
    pipeline_id: &str,
    args: Value,
) -> NewAuditEvent {
    NewAuditEvent {
        principal_id: Some(principal.id.uuid().to_string()),
        principal_kind: Some(principal.kind_for_audit().to_owned()),
        actor_label: Some(principal.display_name.clone()),
        action: action.to_owned(),
        resource_kind: Some("pipeline".to_owned()),
        resource_id: Some(pipeline_id.to_owned()),
        args: Some(args),
        outcome: "executed".to_owned(),
        detail: None,
        run_id: None,
        approval_id: None,
        session_id: None,
    }
}

/// Best-effort `pipeline_audit_event` insert: a failed audit write never
/// turns an already-succeeded pipeline action into an error response, and is
/// logged and counted by [`audit_coverage::record_best_effort`].
pub(super) async fn record_pipeline_audit(
    state: &AppState,
    principal: &Principal,
    action: &str,
    id: &str,
    args: Value,
) {
    let event = pipeline_audit_event(principal, action, id, args);
    audit_coverage::record_best_effort(state, event).await;
}

/// F2.5 (PR #59 review): cap on the serialized size of `runConfig`.
/// Dagster accepts arbitrarily large run configs (and would happily
/// proxy them through `launchRun`), so we cap here before validation,
/// both for safety (a 10 MB body might deserialize but explode on
/// Dagster's side as a run-config schema round-trip) and for honest
/// cost accounting (`configKeys` audit + Dagster's own schema
/// evaluation have no use for a body this large). 64 KiB covers every
/// ad-hoc run-config we have shipped in production (the largest,
/// `ingest_job`'s `connector_id`-only, is 47 bytes) with three orders
/// of magnitude of headroom. Exceeding it is a 413 — distinct from
/// the 400 for a non-object or wrong-path payload, so the response
/// status tells the client whether to retry with a smaller body or
/// fix the payload's structure.
const RUN_CONFIG_MAX_BYTES: usize = 64 * 1024;

/// F2.5 (PR #59 review): allowlist of `ops.<op>.config.<key>` paths
/// each Dagster job MAY receive via `POST /api/pipelines/{id}/trigger`.
/// A job NOT in this table can be triggered without `runConfig`
/// (Dagster applies its default), but a `runConfig` body for it is a
/// 400 — same posture as an unknown top-level key for an allowlisted
/// job.
///
/// **Production allowlist is empty** — every Dagster job's `runConfig`
/// is refused from this route (the source of truth lives in
/// `dagster/dispar_orchestrate/`):
///   - `ingest_job` and `agent_run_job` HAVE config schemas, but their
///     per-run inputs (`connector_id`, `employee_id`) are supplied by
///     dedicated routes (`POST /api/connectors/{id}/ingest/run` gated
///     on `connector:manage`; `POST /api/agents/employees/{id}/run`
///     gated on `agent:manage`). They are refused by NAME below via
///     `REFUSED_RUN_CONFIG_HINT` — absence from this table would mean
///     "no runConfig is allowed at all," not "redirect to a dedicated
///     route."
///   - Authored (`pl-…`) pipelines take no `runConfig` at all: their
///     `transform_grammar` config is validated client-side by the
///     form and never reaches Dagster as `runConfig`. F2.5 step 3.
///   - CRON jobs (no Dagster config) are refused by absence — they
///     have no `config_schema` to gate.
///
/// Each entry is `(job_name, &[ops.<op>.config.<key> paths])` — each
/// path is the FULL dot-joined chain of object keys from the config
/// root down to one leaf value, not a prefix. Any subset of the
/// listed paths is allowed; every other leaf path at any depth is a
/// 400 naming that leaf (the top-level-key prefix check only decides
/// whether a whole top-level branch may exist at all — see
/// [`check_run_config_allowlist`]).
///
/// The `silver_rebuild` fixture entry exists only under `#[cfg(test)]`
/// (see below) so the allow path is exercised end-to-end in
/// `trigger_with_run_config_for_allowlisted_job_launches`. It is
/// compiled out of release builds per AGENTS.md "never fabricate" —
/// no production code path targets `silver_rebuild`.
#[cfg(not(test))]
const ALLOWED_RUN_CONFIG: &[(&str, &[&str])] = &[];
/// Test-fixture-only entry — see the [`ALLOWED_RUN_CONFIG`] doc above
/// for the production posture (the production arm is literally `&[]`).
#[cfg(test)]
const ALLOWED_RUN_CONFIG: &[(&str, &[&str])] = &[
    // (job_name, &[full leaf paths ops.<op>.config.<key> allowed])
    (
        "silver_rebuild",
        &["ops.silver_rebuild_op.config.target_table"],
    ),
];

/// F2.5 (PR #59 review): jobs whose runConfig references a resource
/// the caller needs another permission for (e.g. `ingest_job` names a
/// `connector_id` that the op fetches under the service identity).
/// Triggering these here would let a `pipeline:write` holder start an
/// ingest for an arbitrary connector without ever holding
/// `connector:manage` — the bug PR #59 identifies. The dedicated
/// routes below name the actual endpoint the caller must use; the
/// 400 body is the same shape so the client renders a meaningful
/// "use the other route" message instead of the opaque
/// `RunConfigValidationInvalid` Dagster would return.
///
/// `agent_run_job` is also here even though it is invoked through
/// `routes::agents::run_employee`, not this route. A `pipeline:write`
/// holder calling `/api/pipelines/agent_run_job/trigger` would
/// otherwise fall through to `launch_run_with_config` with no
/// `runConfig`; gating on a refusal here is defense in depth, since
/// the dedicated agent-run route is the only intended entry point
/// and `agent:manage` (a stricter permission than `pipeline:write`)
/// is required to call it.
///
/// This table is the single source of truth — both for the
/// "is this job refused" check and for the message the 400 body
/// returns. `agent_run_job`'s corresponding Dagster-side ref is
/// `routes/agents.rs::run_employee` (policy `RequiresAuth`,
/// effective human gate `agent:manage`, accepts no runConfig —
/// verified, recorded for the PR body).
const REFUSED_RUN_CONFIG_HINT: &[(&str, &str)] = &[
    (
        "ingest_job",
        "use POST /api/connectors/{id}/ingest/run (gated on connector:manage)",
    ),
    (
        "agent_run_job",
        "use POST /api/agents/employees/{id}/run (gated on agent:manage)",
    ),
];

/// `POST /api/pipelines/{id}/trigger` — launch a new run of job `id`.
///
/// This mutates live infrastructure (starts a real `Dagster`/`ClickHouse`
/// pipeline run) and is therefore exercised only via the
/// `pipeline-trigger-bad-id` corpus entry, which targets a job name that
/// does not exist so `Dagster` rejects the launch instead of starting one.
///
/// `principal` is `Option<Extension<Principal>>`, not a bare
/// `Extension<Principal>`, even though the mounted route always supplies
/// one (`pipeline:write`, `crate::policy::POLICY_TABLE`):
/// `routes::ai::tools::pipelines::trigger_pipeline` calls this handler
/// directly, bypassing that middleware, for the copilot's own
/// `trigger_pipeline` tool — same shape as `routes::connectors::create`
/// (WS5 item D3).
///
/// # F2.5 (PR #59 review) — bounded run config
///
/// A `runConfig` body must be a JSON object (a YAML string, array or
/// number is a 400 — Dagster's `RunConfigData` scalar accepts YAML
/// strings, so without this check the route would silently hand a
/// non-object to the orchestrator), must fit under
/// [`RUN_CONFIG_MAX_BYTES`] (64 KiB; overshoot is a 413), and must
/// match an entry in [`ALLOWED_RUN_CONFIG`] (a job not in that table
/// is refused; a job in the table is checked leaf by leaf against its
/// allowed paths and a violation names the offending leaf path — an
/// unknown top-level key names the key itself).
/// [`ingest_job`] / [`agent_run_job`] (see [`REFUSED_RUN_CONFIG_JOBS`])
/// are refused by name with a 400 that names the dedicated route the
/// caller must use — see [`REFUSED_RUN_CONFIG_HINT`].
/// An authored (`pl-…`) pipeline refuses any runConfig at all.
///
/// # F2.6 (PR #59 review) — validation runs against the RESOLVED job name
///
/// The job name is resolved FIRST (`pl-…` → `authored__<safe_id>`,
/// other → id verbatim), then `validate_run_config` is called against
/// it. A `NotFound` (Dagster's `PipelineNotFoundError`) is no longer a
/// fall-through to `launch_run`: the route returns 503
/// ("orchestrator refused the launch"), since launching a job whose
/// name Dagster does not know would silently run a job whose name we
/// could not validate the config against. AGENTS.md principle 3: fail
/// closed.
///
/// # Errors
///
/// Returns a 401 [`Response`] (not a propagated [`ApiError`] — this
/// handler predates `ApiResult` and stays bare-`Response`-returning, like
/// [`pause`]/[`resume`]) if no principal is present.
///
/// A launch that meets a job `Dagster` has not loaded yet answers `503`
/// with `code: orchestrator_job_not_loaded` (`PR #105 CI fix`; see
/// `routes::connectors::ingest_run` for the contract); any other launch
/// failure is the generic `422`.
pub async fn trigger(
    State(state): State<AppState>,
    principal: Option<Extension<Principal>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<TriggerBody>>,
) -> Response {
    if let Err(err) = crate::routes::support::require_full_install(&state) {
        return crate::error::ApiRejection(err).into_response();
    }

    let Some(Extension(principal)) = principal else {
        return ApiRejection(ApiError::unauthorized()).into_response();
    };
    // F2.1 (PR #59 review): tenant scope check before validation or
    // launch. A `pl-` id out of scope cannot have a job in Dagster, so
    // validation would 400 and launch would 422, but only AFTER the
    // orchestrator has been told about a job it shouldn't know the
    // caller can see.
    if let Err(rejection) =
        crate::routes::authored_pipelines::in_scope(state.pg.as_deref(), &principal, &headers, &id)
            .await
    {
        return ApiRejection(rejection.0).into_response();
    }
    // `Option<Json<T>>` distinguishes "no body" (`Ok(None)`) from "valid
    // body" (`Ok(Some(_))`) without 400-ing on the missing `Content-Type`
    // header the existing curl corpus entry uses — axum 0.8's
    // `Option<Json<T>>` extractor (`axum-0.8.9/src/json.rs:116`) drops the
    // header requirement and yields `None` for an empty body, the same
    // behavior the existing `routes::connectors::test_connection` call
    // site relies on.
    let (run_config, full_refresh) = body.map_or((None, false), |Json(b)| {
        (b.run_config, b.full_refresh.unwrap_or(false))
    });
    // F2.5: when the caller sent a run_config, check its shape FIRST
    // (object, size, `pl-` refusal, REFUSED hint) before we ever talk
    // to Dagster. These are refusals the route can resolve locally
    // without contact with the orchestrator — a non-object or oversized
    // body is a 400/413; a `pl-…` id or a job in
    // [`REFUSED_RUN_CONFIG_HINT`] is a 400 naming the dedicated route.
    // The ALLOWLIST check is NOT here — see the comment on
    // [`check_run_config_shape`] for why it runs after validation.
    if let Some(cfg) = run_config.as_ref()
        && let Err(response) = check_run_config_shape(&id, cfg)
    {
        return *response;
    }
    // F2.6 (PR #59 review): resolve the job name BEFORE validation.
    // Before F2.6, `validate_run_config(&id, cfg)` was called with the
    // raw `pl-…` id; Dagster answered `PipelineNotFoundError`, the
    // route fell through, and `launch_run` tried (and succeeded) to
    // launch a job whose name Dagster didn't know. Resolving first
    // means the names below resolve against the `authored__<safe_id>`
    // job Dagster actually exposes — and `NotFound` from validation
    // is now an honest "this resolved job name is not loaded" 503.
    let job = if id.starts_with("pl-") {
        match authored_launch_target(&state, &id).await {
            Ok(job) => job,
            Err(response) => return response,
        }
    } else {
        id.clone()
    };
    // R4 plan 2c + F2.6: validate the run_config against the RESOLVED
    // job name. `Valid` proceeds to launch; everything else is a 503
    // (fail closed) — except `Invalid`, which carries the structured
    // 400 the route's contract already defines. See
    // [`ConfigValidationOutcome::CannotValidate`] for why the old
    // fall-through on `NotFound` was a bug.
    if let Some(cfg) = run_config.as_ref()
        && let Some(response) = validate_run_config_response(&state, &job, cfg).await
    {
        return response;
    }
    // F2.5: the ALLOWLIST check runs AFTER `Valid`, not before. The
    // route refused an unknown job (e.g. `not_a_job`) with a 400 "no
    // runConfig is allowed for this job" before F2.6 — the check
    // ran first and answered locally, so `validate_run_config` was
    // never called and the route never saw the orchestrator's
    // `NotFound`. After F2.6 the allowlist check is the LAST gate
    // before `launch_run` — Dagster has confirmed the config is
    // valid against the resolved job's schema, and now the route
    // decides whether THIS caller is allowed to send THIS shape to
    // that job. A `not_a_job` now reaches Dagster, gets `NotFound`,
    // and returns the 503 above; an allowlisted job with an unknown
    // top-level key still 400s, and a job NOT in the allowlist
    // still 400s with the same "no runConfig is allowed" body.
    if let Some(cfg) = run_config.as_ref()
        && let Err(response) = check_run_config_allowlist(&id, cfg)
    {
        return *response;
    }
    // `configKeys` for the audit column are the TOP-LEVEL keys of the
    // supplied config — never the values. The audit column carries a
    // structured side-channel for action-specific data (see
    // [`pipeline_audit_event`]); "the run supplied a `connector_id`
    // field" is what a future reader needs to answer, not the actual id
    // value.
    let config_keys: Vec<String> = run_config.as_ref().map(top_level_keys).unwrap_or_default();
    // BLD-12: `fullRefresh` is an internal request to the op's config
    // schema, not caller-controlled `runConfig` — it bypasses the caller
    // allowlist above by construction and is merged into any caller config
    // that already passed it. The op name is the one
    // `authored_factory._op_for_pipeline` registers (`authored_<safe id>`,
    // ONE underscore; the JOB is `authored__<safe id>`). Both sides use the
    // same `_dagster_safe_name` rule — see `authored_pipelines::op_name`.
    let launch_config = if full_refresh {
        full_refresh_config(&id, run_config.clone())
    } else {
        run_config.clone()
    };
    let launch = match launch_config.as_ref() {
        Some(cfg) => state.dagster.launch_run_with_config(&job, cfg).await,
        None => state.dagster.launch_run(&job).await,
    };
    match launch {
        Ok(outcome) => {
            // F2.7: Dagster's `message` / `errors[].message` text was
            // previously embedded in the 422 body here. `LaunchOutcome`
            // now carries a typed `LaunchFailure` instead of upstream
            // text (see `lakehouse_dagster::launch_outcome_from`), and
            // the body is the FIXED message below. The upstream detail
            // is logged at the dagster crate boundary.
            if let Some(failure) = outcome.failure {
                // `PR #105 CI fix` (SEC-11): a job the orchestrator has not
                // loaded yet is a 503 with the stable `orchestrator_job_not_loaded`
                // code, decided from Dagster's typed result, so the gates
                // retry on the code and not on Dagster's text. Everything
                // else keeps main's 404 / 422 split below.
                if outcome.job_not_loaded {
                    return ApiRejection(crate::upstream_error::job_not_loaded(&failure.as_str()))
                        .into_response();
                }
                let status = match failure {
                    lakehouse_dagster::LaunchFailure::NotFound => StatusCode::NOT_FOUND,
                    lakehouse_dagster::LaunchFailure::Refused => StatusCode::UNPROCESSABLE_ENTITY,
                };
                return (
                    status,
                    ApiJson(json!({ "error": "orchestrator refused the launch" })),
                )
                    .into_response();
            }
            let audit_args = if config_keys.is_empty() {
                Value::Null
            } else {
                json!({ "configKeys": config_keys })
            };
            record_pipeline_audit(&state, &principal, "pipeline.trigger", &id, audit_args).await;
            let body = json!({
                "id": outcome.run_id,
                "pipelineId": id,
                "status": map_run_status("STARTED"),
                "startedAt": now_iso(),
                // Same as run_to_json: see the note there.
                "processed": Value::Null,
                "accepted": Value::Null,
                "rejected": Value::Null,
                "retried": Value::Null,
                // A just-launched run's cost is not yet knowable.
                "costUnits": Value::Null,
            });
            (StatusCode::OK, ApiJson(body)).into_response()
        }
        // `catch (e) { return NextResponse.json({ error: String(e) }, {
        // status: 503 }); }` in `[id]/trigger/route.ts`.
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            ApiJson(json!({ "error": upstream_message(err) })),
        )
            .into_response(),
    }
}

/// F2.5 (PR #59 review): the route-side shape-and-refusal check on
/// `runConfig` BEFORE `validate_run_config` is called. Three layers,
/// in order:
///
/// 1. The body MUST be a JSON object — string, array, number, bool
///    and null are all refused with 400. Dagster's `RunConfigData`
///    scalar accepts a YAML string, so without this check the route
///    would forward a non-object config Dagster interprets differently
///    from the JSON-object contract this endpoint advertises.
/// 2. The serialized size MUST be `<= RUN_CONFIG_MAX_BYTES` (64 KiB).
///    Larger bodies are a 413 — distinct from the 400 above so a
///    client can tell "shrink the body" from "fix the body."
/// 3. Refusals the route can resolve locally without talking to
///    Dagster — authored (`pl-…`) ids refuse a `runConfig` outright
///    (their transforms are validated by the form, never reaching
///    Dagster as `runConfig`); jobs in [`REFUSED_RUN_CONFIG_HINT`]
///    (e.g. `ingest_job` / `agent_run_job`) refuse with a 400 that
///    names the dedicated route the caller must use. These are
///    checked BEFORE `validate_run_config` so a job whose config
///    names a resource the caller lacks permission for (`connector
///    :manage` for ingest, `agent:manage` for the LLM-loop run)
///    never reaches Dagster at all.
///
/// The allowlist check itself is a separate step,
/// [`check_run_config_allowlist`], called AFTER `validate_run_config`
/// returns `Valid` — F2.6: validation must run against the RESOLVED
/// job name and a `NotFound` from validation is a 503, NOT a fall-
/// through to `launch_run`. Putting the allowlist check after
/// validation means the route never refuses an unknown job with a
/// "no runConfig is allowed for this job" 400; the route refuses it
/// with the orchestrator's own "we could not validate this config
/// against a job we don't know" 503. AGENTS.md principle 3, fail
/// closed.
///
/// F2.6 (PR #59 review): translate a [`ConfigValidationOutcome`] into
/// the route layer's response. Split out from [`trigger`] so the route
/// stays under `clippy::too_many_lines` without changing behavior —
/// `None` means "validated, proceed to launch" and `Some(response)` is
/// the refusal body the route returns verbatim.
///
/// `Invalid` keeps the structured 400 body the contract defines;
/// `NotFound` (`PipelineNotFoundError` against the RESOLVED job name)
/// and `CannotValidate` (`InvalidSubsetError` / `PythonError` / unknown
/// `__typename`) BOTH refuse the launch — neither outcome means
/// "Dagster verified the config," so a launch on either would run a
/// job whose config we could not match against the schema. The 503
/// body is a fixed string (AGENTS.md principle 4 — upstream detail is
/// logged at the dagster crate boundary, never carried into a
/// response); the structured 400 path is reserved for the `Invalid`
/// variant only.
async fn validate_run_config_response(
    state: &AppState,
    job: &str,
    cfg: &Value,
) -> Option<Response> {
    match state.dagster.validate_run_config(job, cfg).await {
        Ok(ConfigValidationOutcome::Valid) => None,
        Ok(ConfigValidationOutcome::Invalid { errors }) => Some(
            (
                StatusCode::BAD_REQUEST,
                ApiJson(build_config_error_body(errors)),
            )
                .into_response(),
        ),
        Ok(ConfigValidationOutcome::NotFound | ConfigValidationOutcome::CannotValidate) => Some(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                ApiJson(json!({
                    "error": "orchestrator refused the launch: could not validate run config"
                })),
            )
                .into_response(),
        ),
        Err(err) => Some(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                ApiJson(json!({ "error": upstream_message(err) })),
            )
                .into_response(),
        ),
    }
}

/// Returns `Ok(())` when the config passes, `Err(response)` with the
/// ready-to-return [`Response`] otherwise. Lives as a free function so
/// the in-file tests can call it without going through the route
/// extraction (the route still drives it through [`trigger`]).
fn check_run_config_shape(id: &str, cfg: &Value) -> Result<(), Box<Response>> {
    // (1) Must be an object.
    if !cfg.is_object() {
        return Err(Box::new(bad_request_run_config(
            "runConfig must be a JSON object",
        )));
    }
    // (2) Size cap (serialized). `serde_json::to_vec` round-trips the
    //     Value the body parser already built; a failure here is a
    //     Value the body produced that is not serializable, which is
    //     the route layer's defense to err on the safe side (413) so
    //     the orchestrator is never asked about it.
    let serialized_len = serde_json::to_vec(cfg).map_or(usize::MAX, |v| v.len());
    if serialized_len > RUN_CONFIG_MAX_BYTES {
        return Err(Box::new(payload_too_large_run_config()));
    }
    // (3a) Authored pipelines take no runConfig at all.
    if id.starts_with("pl-") {
        return Err(Box::new(bad_request_run_config(
            "authored pipelines take no runConfig",
        )));
    }
    // (3b) Refused-by-name jobs: name the dedicated route in the body.
    //      These are the ones whose config names a resource the caller
    //      needs another permission for; refuse BEFORE talking to
    //      Dagster so the orchestrator never sees them.
    if let Some((_, hint)) = REFUSED_RUN_CONFIG_HINT.iter().find(|(name, _)| *name == id) {
        return Err(Box::new(bad_request_run_config(hint)));
    }
    Ok(())
}

/// Dot-joined leaf paths of a `runConfig` value: the chain of object
/// keys from the root down to each terminal value. Scalars and ARRAYS
/// are terminals — the allowlist gates WHICH keys a caller may set,
/// while the value under an allowed key is `validate_run_config`'s
/// job — and an empty object is its own leaf, so a keyless subtree
/// cannot smuggle a non-allowlisted path past the check. The empty
/// root prefix (`{}`) contributes no leaf: there is no key to
/// allowlist.
fn collect_run_config_leaf_paths(value: &Value, prefix: &str, out: &mut Vec<String>) {
    match value {
        Value::Object(map) if map.is_empty() => {
            if !prefix.is_empty() {
                out.push(prefix.to_owned());
            }
        }
        Value::Object(map) => {
            for (key, child) in map {
                let child_path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                collect_run_config_leaf_paths(child, &child_path, out);
            }
        }
        _ => {
            if !prefix.is_empty() {
                out.push(prefix.to_owned());
            }
        }
    }
}

/// F2.5 (PR #59 review): the allowlist half of the runConfig shape
/// check, called AFTER `validate_run_config` returns `Valid` (see
/// [`check_run_config_shape`] for the rationale). Two gates, in order:
///
/// - A job in [`ALLOWED_RUN_CONFIG`]: first every top-level key must
///   prefix-match at least one allowlisted path (an unknown
///   top-level key names the key in the 400 body), then EVERY leaf
///   path — the dot-joined chain of object keys down to each terminal
///   value — must exactly equal an allowlisted path; a violation
///   names the offending leaf path. The pre-fix comparison stopped at
///   the top-level prefix, so `{"ops":{"<op>":{"config":{"anyKey":…}}}}`
///   passed as long as ONE `ops.<op>…` path was allowlisted.
/// - A job NOT in either table: refused with a 400 — "no runConfig
///   is allowed for this job," same posture as the wrong-path refusal
///   above.
fn check_run_config_allowlist(id: &str, cfg: &Value) -> Result<(), Box<Response>> {
    match ALLOWED_RUN_CONFIG
        .iter()
        .find(|(name, _)| *name == id)
        .map(|(_, paths)| *paths)
    {
        None => Err(Box::new(bad_request_run_config(
            "no runConfig is allowed for this job",
        ))),
        Some(allowed_paths) => {
            // The route calls [`check_run_config_shape`] first, so `cfg`
            // is always an object here; the `let … else` (AGENTS.md —
            // no `expect` outside tests) keeps a caller that skips the
            // shape check failing closed with the SAME 400 text
            // [`check_run_config_shape`] uses, never a panic.
            let Some(obj) = cfg.as_object() else {
                return Err(Box::new(bad_request_run_config(
                    "runConfig must be a JSON object",
                )));
            };
            // Gate 1: a top-level key with no allowlisted path under
            // it is refused by name — this is what pins the whole
            // `resources` / `execution` / `loggers` branches, and it
            // keeps the historical `unknown top-level key …` body the
            // existing test asserts.
            for top_key in obj.keys() {
                if !allowed_paths
                    .iter()
                    .any(|p| p.starts_with(&format!("{top_key}.")))
                {
                    return Err(Box::new(bad_request_run_config(&format!(
                        "unknown top-level key {top_key:?} in runConfig"
                    ))));
                }
            }
            // Gate 2: every leaf path must be exactly one of the
            // allowlisted full paths — the top-level prefix alone is
            // not enough (F2.5 path-depth finding).
            let mut leaves = Vec::new();
            collect_run_config_leaf_paths(cfg, "", &mut leaves);
            for leaf in &leaves {
                if !allowed_paths.contains(&leaf.as_str()) {
                    return Err(Box::new(bad_request_run_config(&format!(
                        "unknown runConfig path {leaf:?} not allowed for this job"
                    ))));
                }
            }
            Ok(())
        }
    }
}

/// 400 body for `runConfig` shape refusals. A single fixed-shape
/// envelope so every shape-refusal client renders the same way:
/// `{"error": "<human message>", "path": null}`. The `path` field is
/// always `Value::Null` here — an unknown top-level key or a
/// disallowed leaf path is named inside `error` instead (verified
/// against this function's body: no arm ever sets `path`). The error
/// text never carries a payload VALUE — it is built only from the
/// route's constants and the caller's key/path, AGENTS.md principle 4.
fn bad_request_run_config(message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        ApiJson(json!({
            "error": message,
            "path": Value::Null,
        })),
    )
        .into_response()
}

/// 413 body for `runConfig` oversize — distinct status from the 400
/// above so a client can distinguish "shrink the body" from "fix
/// the body."
fn payload_too_large_run_config() -> Response {
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        ApiJson(json!({
            "error": format!(
                "runConfig exceeds {} bytes",
                RUN_CONFIG_MAX_BYTES
            ),
            "path": Value::Null,
        })),
    )
        .into_response()
}

/// Body for `POST /api/pipelines/{id}/trigger` (R4 plan 2c). The whole
/// type is optional (the route's `Option<Json<TriggerBody>>` accepts an
/// empty body); `runConfig` is itself optional, so a caller may send
/// `{ "runConfig": null }` or omit the field entirely — both mean "use
/// Dagster's defaults for this job".
///
/// `runConfig` is the raw JSON object Dagster's `RunConfigData` scalar
/// expects (NOT a YAML string — see [`DgClient::validate_run_config`]).
#[derive(Debug, Default, Deserialize)]
pub(super) struct TriggerBody {
    #[serde(default, rename = "runConfig")]
    pub run_config: Option<Value>,
    /// BLD-12: ask an authored pipeline's op for a full atomic rebuild
    /// instead of its configured incremental materialization. Only ever
    /// used for a `pl-…` id; a Dagster-native job ignores it.
    #[serde(default, rename = "fullRefresh")]
    pub full_refresh: Option<bool>,
}

/// Top-level keys of a JSON object, or empty for non-objects (null,
/// array, string, ...). Used to populate the `configKeys` audit field
/// without forwarding the values themselves — see [`trigger`]'s
/// `record_pipeline_audit` call.
/// BLD-12: the launch config a `fullRefresh` ask produces. An authored
/// `pl-…` id gets the op config `authored_factory` reads; any other id is
/// left unchanged (a Dagster-native job has no such op). A caller config that
/// passed the allowlist is merged rather than replaced, so the existing
/// pass-through contract still holds.
fn full_refresh_config(id: &str, caller_config: Option<Value>) -> Option<Value> {
    if !id.starts_with("pl-") {
        return caller_config;
    }
    let mut cfg = caller_config.unwrap_or_else(|| json!({}));
    let op_name = authored_pipelines::op_name(id);
    if let Some(ops) = cfg
        .as_object_mut()
        .map(|object| object.entry("ops".to_owned()).or_insert_with(|| json!({})))
        .and_then(Value::as_object_mut)
    {
        ops.insert(op_name, json!({ "config": { "full_refresh": true } }));
    }
    Some(cfg)
}

fn top_level_keys(value: &Value) -> Vec<String> {
    let Some(obj) = value.as_object() else {
        return Vec::new();
    };
    obj.keys().cloned().collect()
}

/// 400 body shape for a `RunConfigValidationInvalid` from
/// [`trigger`]. Built ONLY from the structured `path` array and the
/// enum `reason` (one of `RUNTIME_TYPE_MISMATCH`,
/// `MISSING_REQUIRED_FIELD`, `MISSING_REQUIRED_FIELDS`,
/// `FIELD_NOT_DEFINED`, `FIELDS_NOT_DEFINED`, `SELECTOR_FIELD_ERROR`)
/// — `Dagster`'s own `message` / `stack` / `value_rep` / `field` /
/// `fields` strings are deliberately NOT carried (see
/// [`DgClient::validate_run_config`]'s doc comment and AGENTS.md
/// principle 4). This is the regression check from the plan: passing
/// `message` through in the body MUST fail the sentinel test, so the
/// route cannot silently accept a future re-introduction.
fn build_config_error_body(errors: Vec<lakehouse_dagster::ConfigValidationError>) -> Value {
    // F2.7: `reason` is the typed `ConfigValidationReason` enum;
    // `as_body_str()` returns the closed-set wire string OR the FIXED
    // `"invalid"` for `Other(_)` (any reason Dagster returned that this
    // crate did not classify). The raw wire string in `Other(_)` MUST
    // never reach the response body — that was the leak path
    // `build_config_error_body` previously had via `e.reason: String`
    // (`build_config_error_body` mirrors `e.reason` straight through to
    // the JSON body).
    let entries: Vec<Value> = errors
        .into_iter()
        .map(|e| {
            json!({
                "path": e.path,
                "reason": e.reason.as_body_str(),
            })
        })
        .collect();
    json!({ "errors": entries })
}

/// `GET /api/pipelines/{id}/config-schema` (R4 plan 2c) — the read-side
/// companion to [`trigger`]. Returns the job's default config so a
/// console form / copilot tool can pre-fill a config editor before the
/// user clicks "Run".
///
/// Response shape:
/// ```json
/// {
///   "pipelineId": "<id>",
///   "hasConfig": true,
///   "defaultConfig": null,
///   "defaultConfigYaml": "<yaml-string>"
/// }
/// ```
/// `defaultConfig` is intentionally `null` rather than a parsed JSON
/// object: `Dagster` emits the default as a YAML string, the workspace
/// has no YAML parser dep (a deliberate non-decision — see
/// [`DgClient::run_config_schema`]'s doc comment), and a JSON Schema
/// editor does not need the pre-filled values to begin with.
/// `defaultConfigYaml` carries the raw string for callers that want it.
///
/// The `pl-…` namespace (authored pipelines) returns `hasConfig: false`
/// without contacting Dagster — `authored_factory.py`'s default is
/// "config is whatever the user supplied at submit time, validated
/// client-side by the form" (R4 plan 2c, see `docs/plans/pipelines/
/// day-1/r4-governance.md`). A non-`pl-` id is looked up in the
/// orchestrator; an unknown id is a 404 (matching the `pipeline.runnable`
/// route's posture for jobs Dagster doesn't know about — a 503 would
/// be honest about "Dagster rejected this job name", but the existing
/// `pipeline.runnable` body says "no, this id is not a job" so the
/// behaviour is consistent across reads).
///
/// # Errors
///
/// Returns a 401 [`Response`] (same posture as [`trigger`]/[`pause`]/
/// [`resume`]) if no principal is present. Returns a 503 with
/// `upstream_message(err)` (matching [`source`]'s posture) if the GraphQL call
/// fails for any other reason.
pub async fn config_schema(
    State(state): State<AppState>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<String>,
) -> Response {
    if let Err(err) = crate::routes::support::require_full_install(&state) {
        return crate::error::ApiRejection(err).into_response();
    }

    let Some(Extension(_principal)) = principal else {
        return ApiRejection(ApiError::unauthorized()).into_response();
    };
    if id.starts_with("pl-") {
        // Authored pipelines: no Dagster-side config schema (the
        // console is the source of truth for the form). Returning
        // `hasConfig: false` keeps the route honest about the
        // namespace; the orchestrator only loads an `authored__<id>`
        // job for `ready`/`paused` pipelines, and even then the
        // `runConfig` is fully editor-driven.
        return (
            StatusCode::OK,
            ApiJson(json!({
                "pipelineId": id,
                "hasConfig": false,
                "defaultConfig": Value::Null,
                "defaultConfigYaml": Value::Null,
            })),
        )
            .into_response();
    }
    let schema = match state.dagster.run_config_schema(&id).await {
        Ok(Some(schema)) => schema,
        Ok(None) => {
            return ApiRejection(ApiError::NotFound(format!("Pipeline {id} not found")))
                .into_response();
        }
        Err(err) => {
            // F2.7: Dagster's `message` text is logged at the
            // `DgClient::run_config_schema` boundary via `tracing::warn!`,
            // and the dagster-side `DgError::Server` carries the FIXED
            // text "orchestrator schema lookup failed". The route body
            // is therefore the same fixed text; `js_error(err)` would
            // have surfaced whatever string the orchestrator's error path
            // produced.
            tracing::warn!(%err, "pipeline config-schema: orchestrator unreachable");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                ApiJson(json!({ "error": "orchestrator schema lookup failed" })),
            )
                .into_response();
        }
    };
    (
        StatusCode::OK,
        ApiJson(json!({
            "pipelineId": id,
            "hasConfig": true,
            "defaultConfig": Value::Null,
            "defaultConfigYaml": schema.root_default_yaml,
        })),
    )
        .into_response()
}

/// `POST /api/pipelines/events/run-failed` — Dagster's `run_failure_sensor`
/// (see `dagster/dispar_orchestrate/pipeline_events.py`) calls this once
/// per failed run. The handler-side checks the `policy` table's
/// `pipeline:write` gate could not: a `pipeline:write`-holding user is not
/// an orchestrator. Only a service identity (the orchestrator's own) and a
/// Platform Admin are admitted — the same posture as
/// [`authored_pipelines::runnable`].
///
/// # Dedupe
///
/// Before evaluating rules, this calls
/// [`pipelines::record_pipeline_run_event`]; a `false` return means the
/// `(run_id, kind="failure")` pair was already recorded and this call is a
/// sensor retry, so the response is `{"matched": 0}` and no rule fires
/// again. A `true` return goes through to the alert evaluator.
///
/// # Failures that aren't failures
///
/// A body whose run reports a non-`FAILURE` `Dagster` status is rejected
/// with 409 — the sensor should not be sending non-failed runs here, and
/// silently treating them as failures would skew alerting. A body whose
/// `jobName` does not map to a known pipeline is treated as "an unknown
/// orchestrator job," not an error: `{"matched": 0}`.
pub async fn run_failed_event(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    // The policy table gates this route on `pipeline:write`. A user with
    // that permission is still not the orchestrator — only a service
    // identity is allowed to deliver its events. Mirrors
    // `authored_pipelines::runnable`.
    if !matches!(principal.id, PrincipalId::Service(_))
        && !crate::routes::catalog::is_unrestricted(&principal)
    {
        return Err(ApiError::PermissionDenied(
            "only the orchestrator's service identity reports pipeline-run failures".to_owned(),
        )
        .into());
    }
    let req: RunFailedBody = parse_body(&body)?;
    let pool = pool(&state)?;
    // `SRC-7` F1: connector runs and upload loads are not authored
    // pipelines; they have their own mapping and alert kinds.
    if load_alerts::is_connector_job(&req.job_name) {
        return Ok(ApiJson(
            load_alerts::connector_run_event(&state, pool, &req, load_alerts::Outcome::Failure)
                .await?,
        ));
    }
    if load_alerts::is_upload_job(&req.job_name) {
        return Ok(ApiJson(
            load_alerts::upload_run_failed(&state, pool, &req).await?,
        ));
    }
    // Reverse the `authored_pipelines::job_name` mapping to find the
    // pipeline id behind `jobName`. The store owns the only authoritative
    // list of runnable pipelines, so we ask it and match by `job_name`
    // (a transformation, never a query parameter).
    let Some(pipeline_id) = job_name_to_pipeline_id(pool, &req.job_name).await? else {
        return Ok(ApiJson(json!({
            "matched": 0,
            "reason": "unknown jobName; no runnable pipeline owns it",
        })));
    };
    // A `run_failure_sensor` MUST only call this on a failed run. If
    // `Dagster` says otherwise the sensor is misconfigured, and a silent
    // pass would alias "not failed" into "alert fired."
    let status = state
        .dagster
        .pipeline_run_status(&req.run_id)
        .await
        .map_err(|err| ApiError::Unavailable(upstream_message(err)))?;
    let Some(info) = status else {
        return Err(ApiError::NotFound(format!("run {} not found in Dagster", req.run_id)).into());
    };
    if info.status != "FAILURE" {
        return Err(ApiError::Conflict(format!(
            "run {} is in Dagster status '{}', not FAILURE; refusing to alert",
            req.run_id, info.status
        ))
        .into());
    }
    // BLD-11 F1 (D1, D2): the failure is confirmed, so record its start as
    // the pipeline's last run. Before the dedupe return on purpose — a sensor
    // retry still carries the same start, and the monotonic write is a no-op.
    note_last_run(pool, &pipeline_id, info.start_time).await;
    let failed_step_keys: Vec<String> = info
        .steps
        .iter()
        .filter(|s| s.status == "FAILURE")
        .map(|s| s.key.clone())
        .collect();
    // Dedupe: a sensor retry sees `false` and the handler short-circuits
    // before any rule evaluation. The mutation check in
    // `lakehouse-store/tests/pipelines.rs`
    // (`record_pipeline_run_event_inserts_once_then_dedupes`) is the
    // canonical proof that `false` means "already alerted on this run."
    let first_seen =
        pipelines::record_pipeline_run_event(pool, &req.run_id, &pipeline_id, "failure").await?;
    if !first_seen {
        return Ok(ApiJson(json!({
            "matched": 0,
            "reason": "run already alerted; sensor retry ignored",
        })));
    }
    // SEC-10: the sender checks every webhook target and never follows a redirect.
    let http = state.webhook_sender();
    let email = EmailSender::new(crate::runtime_settings::email(&state).await.smtp());
    let silence_source: Option<Box<dyn SilenceSource>> = state
        .pg
        .as_deref()
        .map(|pg| Box::new(ApiSilenceSource { pg }) as Box<dyn SilenceSource>);
    // SRC-71 / LH-SRC-7-09: the full address when the deployment has one.
    let console_base = crate::runtime_settings::console_base(&state).await;
    let matched = lakehouse_alerts::evaluate_pipeline_failure(
        &state.clickhouse,
        &http,
        &email,
        &pipeline_id,
        &req.run_id,
        &failed_step_keys,
        silence_source.as_deref().map(|s| s as &dyn SilenceSource),
        console_base.as_deref(),
    )
    .await
    .map_err(|err| ApiError::Unavailable(upstream_message(err)))?;
    Ok(ApiJson(json!({ "matched": matched })))
}

/// Reverse of [`authored_pipelines::job_name`]: given the `Dagster` job
/// name (e.g. `"authored__pl_orders"`), find the pipeline id (`"pl-orders"`)
/// that owns it. `None` when no runnable pipeline produces that job —
/// `evaluate_pipeline_failure` is not the place to invent a match, so the
/// caller answers `{matched: 0, reason: ...}`.
async fn job_name_to_pipeline_id(
    pool: &PgPool,
    job_name: &str,
) -> Result<Option<String>, ApiError> {
    let page = pipelines::list_runnable_pipelines(pool)
        .await
        // F2.7: previously `err.to_string()` was embedded in
        // `ApiError::Unavailable`, which leaks the upstream Postgres
        // error text into the 503 body. `StoreError::Display` is the
        // classified string `"database error"` (see `StoreError`'s
        // own `Display` impl), so the fixed text is enough here —
        // `?` via the existing `From<StoreError> for ApiError`
        // conversion would classify Database/Migration to 500
        // (`Internal`) instead of the existing 503 (`Unavailable`),
        // which would be a behavior change for a route whose
        // documented contract is a 503.
        .map_err(|_err| ApiError::Unavailable("database error".to_owned()))?;
    Ok(page
        .pipelines
        .into_iter()
        .find(|p| authored_pipelines::job_name(&p.id) == job_name)
        .map(|p| p.id))
}

/// The `POST /api/pipelines/events/run-failed` body. The sensor posts
/// `{"runId": "...", "jobName": "authored__<id>"}`; both fields are
/// required — `runId` for the dedupe and `jobName` for the
/// pipeline-id reverse lookup.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunFailedBody {
    pub run_id: String,
    pub job_name: String,
}

/// The `pipeline_volume_drop` decision for the run that just finished —
/// the Dagster half of [`run_finished_event`], extracted so the handler
/// stays under the 100-line lint. Pulls the same 30-run window the
/// volume route uses in one query, then walks oldest-first building the
/// history up to the current run.
///
/// # Errors
///
/// Returns `ApiError::Unavailable` (a classified, fixed string) when the
/// `Dagster` call fails — never an upstream detail.
async fn volume_drop_for_run(
    state: &AppState,
    pipeline_id: &str,
    run_id: &str,
) -> Result<Option<bool>, ApiError> {
    let job = authored_pipelines::job_name(pipeline_id);
    let runs_with_rows = state
        .dagster
        .list_runs_for_job_with_materializations(&job, 30)
        .await
        .map_err(|err| ApiError::Unavailable(upstream_message(err)))?;
    let mut history: Vec<i64> = Vec::with_capacity(runs_with_rows.len());
    let mut current_rows: Option<i64> = None;
    let mut found_current = false;
    // Walk oldest-first (Dagster returns most-recent first).
    for run in runs_with_rows.iter().rev() {
        if run.run.run_id == run_id {
            current_rows = run.rows;
            found_current = true;
            break;
        }
        if matches!(run.run.status.as_str(), "SUCCESS" | "FAILURE")
            && let Some(rows) = run.rows
        {
            history.push(rows);
        }
    }
    // The current run not appearing in Dagster's recent 30 (it is older
    // than the window, or the orchestrator's filter dropped it) means we
    // cannot honestly compute a drop — report `None` rather than
    // silently `false`. [`drop`] answers the question when the row is
    // present.
    Ok(if found_current {
        drop(current_rows, &history)
    } else {
        None
    })
}

/// `POST /api/pipelines/events/run-finished` — Dagster's `run_status_sensor`
/// for `SUCCESS` calls this once per successful run (plan 1f). It fires
/// the `pipeline_slow` and `pipeline_volume_drop` alerts for the run.
/// Same posture as [`run_failed_event`]: the policy gate cannot tell that
/// the caller is the orchestrator, so the handler enforces a service
/// identity; the run's `pipeline_run_event` rows dedupe sensor retries.
pub async fn run_finished_event(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    if !matches!(principal.id, PrincipalId::Service(_))
        && !crate::routes::catalog::is_unrestricted(&principal)
    {
        return Err(ApiError::PermissionDenied(
            "only the orchestrator's service identity reports pipeline-run finishes".to_owned(),
        )
        .into());
    }
    // ADR 0015: a finished run may have changed a table's columns; look, whatever job it was.
    crate::routes::schema_versions::spawn_pass(&state);
    // AI-16: a run that loaded a new table is the moment its description is
    // missing; the pass skips tables that already have one.
    crate::routes::ai::semantic::spawn_pass(&state);
    let req: RunFailedBody = parse_body(&body)?;
    let pool = pool(&state)?;
    // `SRC-7` F1: a finished connector run clears its failure streak and
    // may deliver `connector_success`. An upload's success needs no alert.
    if load_alerts::is_connector_job(&req.job_name) {
        return Ok(ApiJson(
            super::quality_load::connector_success(&state, pool, &req).await?,
        ));
    }
    // DATA-14 (F4): an upload's success needs no alert, but its table was just
    // loaded (followed up in the background); the answer stays "unknown jobName".
    super::quality_load::spawn_upload(&state, &req);
    let Some(pipeline_id) = job_name_to_pipeline_id(pool, &req.job_name).await? else {
        return Ok(ApiJson(json!({
            "matched": 0,
            "reason": "unknown jobName; no runnable pipeline owns it",
        })));
    };
    // Mirror `run_failed_event`'s posture: a SUCCESS sensor MUST only
    // call this on a successful run. A `STARTED`/`FAILURE`/missing run
    // is either a sensor misconfiguration (refuse with 409) or a race
    // (the run may not exist yet — 404). Treating a non-SUCCESS as a
    // finished run would skew the slow/volume-drop rate.
    let status = state
        .dagster
        .pipeline_run_status(&req.run_id)
        .await
        .map_err(|err| ApiError::Unavailable(upstream_message(err)))?;
    let Some(info) = status else {
        return Err(ApiError::NotFound(format!("run {} not found in Dagster", req.run_id)).into());
    };
    if info.status != "SUCCESS" {
        return Err(ApiError::Conflict(format!(
            "run {} is in Dagster status '{}', not SUCCESS; refusing to evaluate slow/volume_drop",
            req.run_id, info.status
        ))
        .into());
    }
    // BLD-11 F1 (D1, D2): the success is confirmed, so record its start as
    // the pipeline's last run. The write is monotonic and never fails this
    // event — see `note_last_run`.
    note_last_run(pool, &pipeline_id, info.start_time).await;
    // DATA-13 (F2): the run is confirmed SUCCESS, so the SQL it ran becomes
    // the pipeline's column lineage. A failed run was refused above and
    // writes nothing.
    super::lineage::columns::record_pipeline_run(&state, pool, &pipeline_id).await;
    // DATA-14 (F4): the same confirmed success starts the on-load checks of
    // the pipeline's target table, in the background; nothing here can fail
    // this event.
    super::quality_load::spawn_pipeline(&state, &req.run_id, &pipeline_id);
    // Plan 1f: compute the two per-run outcomes from the run's own data
    // and the pipeline's `pipeline_sla` row, then hand them to the
    // evaluator. `slow` is `None` when no duration SLA is configured
    // (the alert rule cannot decide); `volume_drop` is `None` for the
    // same honest-null reasons [`drop`] takes.
    let run_duration = duration_seconds(info.start_time, info.end_time);
    let sla = pipelines::get_pipeline_sla(pool, &pipeline_id)
        .await
        .unwrap_or(None);
    let slow = over_duration(
        run_duration,
        sla.as_ref().and_then(|s| s.max_duration_seconds),
    );
    let volume_drop = if sla.is_some() {
        volume_drop_for_run(&state, &pipeline_id, &req.run_id).await?
    } else {
        // No SLA at all — the alert rule cannot decide.
        None
    };
    let silence_source: Option<Box<dyn SilenceSource>> = state
        .pg
        .as_deref()
        .map(|pg| Box::new(ApiSilenceSource { pg }) as Box<dyn SilenceSource>);
    let matched = deliver_finished_alerts(
        &state,
        &pipeline_id,
        &req.run_id,
        (slow, volume_drop),
        silence_source.as_deref().map(|s| s as &dyn SilenceSource),
    )
    .await?;
    Ok(ApiJson(json!({ "matched": matched })))
}

/// The `pipeline_slow` and `pipeline_volume_drop` deliveries of a finished run, split out
/// of [`run_finished_event`] (`SRC-71`: the base-URL lines pushed it over `too_many_lines`).
/// `verdicts` is `(slow, volume_drop)`. Returns the number of matched rules.
async fn deliver_finished_alerts(
    state: &AppState,
    pipeline_id: &str,
    run_id: &str,
    verdicts: (Option<bool>, Option<bool>),
    silence: Option<&dyn SilenceSource>,
) -> ApiResult<usize> {
    let (slow, volume_drop) = verdicts;
    let pool = pool(state)?;
    // SEC-10: the sender checks every webhook target and never follows a redirect.
    let http = state.webhook_sender();
    let email = EmailSender::new(crate::runtime_settings::email(state).await.smtp());
    // Reviewer fix #1: per-kind dedupe through `pipeline_run_event`,
    // matching the `run_failed_event` posture for kind `"failure"`.
    // Each kind is independently deduped — a run can be both slow AND
    // a volume drop, firing both once each. `slow == Some(false)` and
    // `volume_drop == None` (cannot decide) are short-circuited: no
    // dedupe row, no delivery. `slow == Some(true)` and
    // `volume_drop == Some(true)` each go through their own
    // `record_pipeline_run_event` BEFORE delivery; a `false` return
    // means the same `(run_id, kind)` pair was already inserted (a
    // sensor retry) and that kind is skipped for this call.
    // SRC-71 / LH-SRC-7-09: the full address when the deployment has one.
    let console_base = crate::runtime_settings::console_base(state).await;
    let mut matched = 0_usize;
    if slow == Some(true) {
        let first_seen =
            pipelines::record_pipeline_run_event(pool, run_id, pipeline_id, "slow").await?;
        if first_seen {
            matched += lakehouse_alerts::evaluate_pipeline_slow(
                &state.clickhouse,
                &http,
                &email,
                pipeline_id,
                run_id,
                true,
                silence,
                console_base.as_deref(),
            )
            .await
            .map_err(|err| ApiError::Unavailable(upstream_message(err)))?;
        }
    }
    if volume_drop == Some(true) {
        let first_seen =
            pipelines::record_pipeline_run_event(pool, run_id, pipeline_id, "volume_drop").await?;
        if first_seen {
            matched += lakehouse_alerts::evaluate_pipeline_volume_drop(
                &state.clickhouse,
                &http,
                &email,
                pipeline_id,
                run_id,
                true,
                silence,
                console_base.as_deref(),
            )
            .await
            .map_err(|err| ApiError::Unavailable(upstream_message(err)))?;
        }
    }
    Ok(matched)
}

/// BLD-11 D9 (F6): a bound on how long `Run now` waits for the orchestrator
/// to finish loading a just-marked-ready job. Ten two-second looks (20 s)
/// bound a request a person is waiting on — this is NOT a measured reload
/// time; the handoff reports the real first-Run-now time on the compose
/// stack. The first attempt IS that fresh look after the reload, not an
/// extra one before the ten attempts (BLD-11 review R3).
const LAUNCH_JOB_WAIT_ATTEMPTS: u32 = 10;
const LAUNCH_JOB_WAIT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
/// BLD-11 review R3: a hard wall-clock bound on the whole wait. Sleeps alone
/// are not a bound — an untimed `list_jobs` that stalls can run the request
/// into the route deadline and answer a 408 instead of the try-again 409.
const LAUNCH_JOB_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// BLD-34(c): the fixed sentence a `Run now` gets when the orchestrator has
/// not loaded a just-ready pipeline's job yet. The operator action (check
/// that `PIPELINE_RUN_TOKEN` is set for both the API and the Dagster code
/// location) stays in the log and operator docs, never in the caller's
/// response.
const LAUNCH_JOB_NOT_LOADED: &str =
    "the orchestrator is still loading this pipeline; try again in a minute";

/// Look for a loaded job up to `attempts` times, `interval` apart (BLD-11
/// D9). A job that appears on a later look is found; exhausting the looks
/// returns `false` so the caller can refuse with the try-again 409.
// BLD-11 review R2: this helper and its constants sit above
// `authored_launch_target`'s doc block so that doc stays attached to the
// function it describes, not to the first item that followed it.
async fn wait_for_job(
    state: &AppState,
    id: &str,
    attempts: u32,
    interval: std::time::Duration,
) -> bool {
    for attempt in 0..attempts {
        if authored_pipelines::job_is_loaded(state, id).await {
            return true;
        }
        if attempt + 1 < attempts {
            tokio::time::sleep(interval).await;
        }
    }
    false
}

/// BLD-11 review R3: put a wall-clock deadline around the bounded looks so
/// that a stalled `job_is_loaded` call cannot turn the try-again 409 into the
/// route's generic 408. A timed-out wait is the same "job not loaded" answer.
async fn wait_for_job_within(
    state: &AppState,
    id: &str,
    attempts: u32,
    interval: std::time::Duration,
    budget: std::time::Duration,
) -> bool {
    tokio::time::timeout(budget, wait_for_job(state, id, attempts, interval))
        .await
        .unwrap_or(false)
}

/// The job to launch for authored pipeline `id`, or the response that
/// explains why there is none. A draft is refused (409) before the
/// orchestrator is asked. A ready pipeline whose job the orchestrator has
/// not loaded (marked ready while it was down, say) gets one reload; if
/// the job is still missing, 409 says so rather than a launch error that
/// reads like a bad job name.
// `result_large_err` now reports `async fn`s too (clippy 1.98,
// rust-clippy#17130). The `Err` here is a ready `Response` the route returns
// verbatim, so boxing it would change this helper's contract and every call
// site for an allocation only on the error path (REL-9, decision D2).
#[allow(
    clippy::result_large_err,
    reason = "the Err is a ready Response the route returns verbatim; boxing it would change every call site for no gain on the success path"
)]
async fn authored_launch_target(state: &AppState, id: &str) -> Result<String, Response> {
    let pool = pool(state).map_err(|err| ApiRejection(err).into_response())?;
    let pipeline = pipelines::get_pipeline(pool, id)
        .await
        .map_err(|err| ApiRejection(err.into()).into_response())?
        .ok_or_else(|| {
            ApiRejection(ApiError::NotFound(format!("Pipeline {id} not found"))).into_response()
        })?;
    if pipeline.status == "draft" {
        return Err(ApiRejection(ApiError::Conflict(
            "this pipeline is a draft: mark it ready before running it".to_owned(),
        ))
        .into_response());
    }
    if !authored_pipelines::job_is_loaded(state, id).await {
        let deadline = tokio::time::Instant::now() + LAUNCH_JOB_WAIT_TIMEOUT;
        if let Err(err) = state
            .orchestrator_reloader
            .reload_and_wait(LAUNCH_JOB_WAIT_TIMEOUT)
            .await
        {
            tracing::warn!(
                %err,
                pipeline_id = id,
                "authored launch: coalesced orchestrator reload did not finish before deadline"
            );
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        // BLD-11 D9 (F6) / review R3 / BLD-23: a job the reload has not loaded
        // yet is often there a moment later. Share the 20 s wall-clock budget
        // across the coalesced reload and bounded looks before answering 409,
        // so the first Run now after Mark ready is not refused by a race and a
        // stalled Dagster cannot turn the 409 into the route deadline's 408.
        if !wait_for_job_within(
            state,
            id,
            LAUNCH_JOB_WAIT_ATTEMPTS,
            LAUNCH_JOB_WAIT_INTERVAL,
            remaining,
        )
        .await
        {
            // BLD-34(c): the operator detail names the env var in the log and
            // docs; the caller gets the fixed sentence about the orchestrator
            // still loading the pipeline.
            tracing::warn!(
                pipeline_id = id,
                "authored launch: job still not loaded after reload; operator: check that \
                 PIPELINE_RUN_TOKEN is set for both the API and the Dagster code location"
            );
            return Err(
                ApiRejection(ApiError::Conflict(LAUNCH_JOB_NOT_LOADED.to_owned())).into_response(),
            );
        }
    }
    Ok(authored_pipelines::job_name(id))
}

/// `new Date().toISOString()` at the moment a run is launched.
fn now_iso() -> String {
    #[allow(
        clippy::cast_precision_loss,
        reason = "current Unix time in seconds fits exactly in f64 until year 285 million"
    )]
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    iso_from_unix_seconds(seconds)
}

/// Unix-seconds clock used by the SLA "late" computation. `None` when the
/// system clock is unset (an unreachable NTP source on some build hosts),
/// so [`late`] can refuse to claim rather than guess from a meaningless
/// zero. The list route calls this once per response so every row agrees
/// on the clock. Exposed `pub(crate)` so [`crate::routes::alerts`]'s
/// late-evaluation pass uses the same helper — a broken clock would
/// otherwise show up as `Some(0.0)` ("late since 1970") at one call site
/// and honest `None` at another.
pub(crate) fn now_unix_seconds() -> Option<f64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs_f64())
}

// ── Postgres-backed writes + Dagster mutations (Task 2.5) ──────────────
//
// createPipeline/generatePipelineFromPrompt author a `pipeline_definition`
// row (Postgres) -- there is no generic "run an arbitrary pipeline" engine
// behind Dagster to hand these to. cancelRun/retryRun/pausePipeline/
// resumePipeline are real Dagster mutations against jobs/runs that already
// exist there.

/// Borrow the Postgres pool, or fail with a 503. Mirrors
/// `routes::identity::pool`/`routes::governance::pool`.
pub(super) fn pool(state: &AppState) -> Result<&PgPool, ApiError> {
    state.pg.as_deref().ok_or_else(|| {
        ApiError::Unavailable(
            "pipeline store unavailable: no Postgres pool is configured \
             (DATABASE_URL is missing or not a valid Postgres connection string)"
                .to_owned(),
        )
    })
}

pub(super) fn parse_body<T: serde::de::DeserializeOwned>(body: &Bytes) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|err| ApiError::BadRequest(format!("invalid JSON: {err}")))
}

/// The `POST /api/pipelines` body. Mirrors `CreatePipelineInput`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatePipelineBody {
    name: String,
    kind: String,
    /// BLD-1 part 1 / D3: the legacy form's first field. Absent when the body
    /// sent `inputs` and `steps`, which is the other form of the same thing.
    #[serde(default)]
    source_zone: Option<String>,
    /// See [`Self::source_zone`].
    #[serde(default)]
    source_table: Option<String>,
    #[serde(default)]
    incremental_column: Option<String>,
    /// BLD-12: materialization fields, validated together with `kind` before
    /// anything is written.
    #[serde(default)]
    incremental_strategy: Option<String>,
    #[serde(default)]
    partition_granularity: Option<String>,
    #[serde(default)]
    lookback_hours: Option<i32>,
    /// The legacy form's transforms. Absent is the same as empty for the
    /// legacy form, and is not allowed together with `inputs`/`steps`.
    #[serde(default)]
    transforms: Option<Vec<String>>,
    /// BLD-1 part 1 / D1: the definition's inputs, the new form.
    #[serde(default)]
    inputs: Option<Vec<lakehouse_store::pipelines::PipelineInput>>,
    /// BLD-1 part 1 / D1: the definition's steps, the new form.
    #[serde(default)]
    steps: Option<Vec<lakehouse_store::pipelines::PipelineStep>>,
    /// BLD-17 D2/D3/P1: the steps this pipeline also writes as their own
    /// tables. Absent means none; the route canonicalises the zones and
    /// checks every entry before the store's cross-pipeline claim.
    #[serde(default)]
    published: Vec<lakehouse_store::pipelines::PublishedStep>,
    /// BLD-17 P9/P10: `fail`, `add` or `replace`; absent means `add`, the
    /// choice a new pipeline starts with. An unknown spelling is a 400 with
    /// D6's sentence.
    #[serde(default)]
    on_column_change: Option<String>,
    #[serde(default)]
    fbic_enabled: bool,
    #[serde(default)]
    description: Option<String>,
    target_zone: String,
    target_table: String,
    schedule: String,
    #[serde(default)]
    owner: Option<String>,
    /// Plan 1c (R2, day-1): per-pipeline retry cap (migration 0051).
    /// Validated here against the same `0..=5` the column CHECK enforces
    /// (and `dagster.RetryPolicy.max_retries` accepts) so the client
    /// gets a 400 instead of a database error when the value is
    /// outside the range. `None` resolves to the migration's
    /// `DEFAULT 2`, the same value the orchestrator already uses
    /// (`op_metadata.DEFAULT_RETRY_POLICY`).
    #[serde(default)]
    max_retries: Option<i16>,
    /// Upstream pipeline ids whose SUCCESS runs must precede this one's.
    /// R3 plan 2a, migration `0052`. Validated in [`create`] against the
    /// existing authored graph + live `DgClient::list_jobs` BEFORE any
    /// write happens — same posture as `transforms` above.
    #[serde(default)]
    depends_on: Vec<String>,
    /// The connector this pipeline reads from (the console sends it from
    /// the connector drawer's "Create pipeline" and the create form's
    /// connector picker). Must be a connector in the creator's tenant.
    #[serde(default)]
    connector_id: Option<String>,
    /// BLD-2: target lag (plan D2, D8).
    #[serde(default)]
    pub target_lag: Option<lakehouse_store::pipelines::TargetLag>,
}

/// BLD-1 / D1: the `app_user` id a principal may author a pipeline as, or
/// `None` when the principal is not a person.
///
/// `pipeline_definition.run_as` (migration `0076`) references `app_user`,
/// and a service identity has no row there — `PrincipalId::uuid()` hands
/// back its `service_identity.id` just the same, so binding the uuid
/// blindly would fail the foreign key for every service-created pipeline.
/// Returning `None` instead stores "no author", which D2 refuses to run,
/// and an admin can assign through `PUT /api/pipelines/{id}/run-as`.
fn author_id(principal: &Principal) -> Option<uuid::Uuid> {
    match principal.id {
        PrincipalId::User(id) => Some(id),
        PrincipalId::Service(_) => None,
    }
}

/// `POST /api/pipelines` — author a new pipeline definition. Returns 201.
///
/// Every entry of `body.transforms` is validated through
/// `transform_grammar::parse_transform` BEFORE `pipelines::create_pipeline`
/// is ever called (WS4 item D3) — an invalid transform is refused with 400
/// and writes nothing to `pipeline_definition`, rather than being stored
/// and only rejected at execution time.
///
/// # Errors
///
/// 400 on a malformed body, or if any `transforms` entry does not parse
/// against the grammar (the 400 names which entry by index, never the
/// entry's own text — the untrusted payload itself is not echoed back);
/// 409 if the name is taken; 503/500 as above.
pub async fn create(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<(StatusCode, ApiJson<pipelines::Pipeline>)> {
    crate::routes::support::require_full_install(&state)?;
    // The creator's active tenant, resolved exactly as `list` resolves it,
    // so the new pipeline is on the list the create form returns to. It
    // used to be inserted unassigned, which no tenant-scoped read shows.
    let tenant_id = crate::tenant_scope::resolve(&principal, &headers)?;
    let mut body: CreatePipelineBody = parse_body(&body)?;
    // BLD-19: a legacy `gold` target is written as `serving` — the Gold
    // database `routes::catalog` lists and `routes::lineage` names. Input
    // zones are normalised below; `bronze` stays for the refusal that follows.
    body.target_zone = authored_pipelines::canonical_clickhouse_zone(&body.target_zone).to_owned();
    // BLD-3 / D4: refuse a `bronze` target before anything is written.
    // Same validator (and same message) as `authored_pipelines::update`
    // and `authored_pipelines::restore_version` run; the assistant's
    // `create_pipeline` tool lands here too, so it is refused with the
    // same wording its schema enum no longer offers.
    crate::routes::authored_pipelines::validate_target_zone(&body.target_zone)?;
    // BLD-21: the output table is held to the same name rule the compiler
    // applies to inputs and steps, before the store is touched. The
    // assistant's `create_pipeline` tool lands here too, so it gets the
    // same 400 and the same message as a console save.
    crate::routes::authored_pipelines::validate_target_table(&body.target_table)?;
    // BLD-12: only `batch` and `incremental` may be authored today; an
    // incremental pipeline must name a safe cursor and a valid strategy.
    // Refusals are fixed 400s and nothing has been written yet.
    let materialization = crate::routes::authored_pipelines::validate_materialization(
        &body.kind,
        body.incremental_column.clone(),
        body.incremental_strategy.clone(),
        body.partition_granularity.clone(),
        body.lookback_hours,
    )?;
    // BLD-1 part 1 / D3: whichever of the two body forms this is, one
    // function turns it into D1's shape. A body that sends both is refused
    // here, before anything else reads them.
    let form = crate::routes::authored_pipelines::definition_form(
        body.inputs,
        body.steps,
        body.source_zone.as_deref(),
        body.source_table.as_deref(),
        body.transforms.as_deref(),
    )?;
    // The first input is the one the per-table upstreams and the connector
    // watch (D12); the compiler has already refused a definition with none.
    let first = crate::routes::authored_pipelines::first_input(&form)?;
    // BLD-30 F4; PR #840 review 1 SHOULD-FIX 2: a create is a draft.
    let cursor = materialization.incremental_column.as_deref();
    authored_pipelines::validate_cursor_in_source(&state, cursor, &first, true).await?;
    // DATA-19 / D2 + BLD-4 / D2: `file_ingest_job` and `ingest_job` are only
    // upstreams of a pipeline that reads a Bronze table, so the create route
    // applies the same guard `update` and `restore_version` run. D12: the
    // FIRST input is the one such a job loads.
    crate::routes::authored_pipelines::validate_per_table_upstream(
        &first.zone,
        Some(&body.depends_on),
    )?;
    // Plan 1c: validate `max_retries` against the same `0..=5` the column
    // CHECK enforces (migration 0051), so a bad value is a 400 with the field
    // name, not a 500 from the constraint. The caller's value is not echoed.
    if let Some(value) = body.max_retries
        && !(0..=5).contains(&value)
    {
        return Err(ApiError::BadRequest("maxRetries must be between 0 and 5".to_owned()).into());
    }
    // PR #57 review F1.7: the id the row will carry is minted FIRST
    // (`slug_id` derives it from `body.name` and a timestamp suffix), so the
    // validator's self-reference rule and any cycle rule see the real id, not
    // `body.name`.
    let id = pipelines::slug_id(&body.name);
    // The upstream half: the live authored graph plus Dagster's jobs.
    crate::routes::authored_pipelines::validate_upstreams(&state, &id, &body.depends_on, "create")
        .await?;
    crate::routes::authored_pipelines::validate_target_lag(body.target_lag)?;
    let connector_id = body
        .connector_id
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty());
    // BLD-7 / decision 2 + DEC-15 + BLD-1 part 1 / D12: a pipeline with a
    // connector reads exactly one Bronze input, the table its ingest writes;
    // the tenant check runs first, so an out-of-tenant connector keeps
    // answering "not a connector in your tenant" whatever the input says.
    crate::routes::authored_pipelines::check_named_connector(
        &state,
        connector_id.as_deref(),
        tenant_id,
        &form.inputs,
    )
    .await?;
    // BLD-1 part 1 / D2–D6, D9 (F1) and D1: compiled, gated and rewritten as
    // the person the pipeline will read as, before anything is stored. Only a
    // HUMAN principal gets an author: a service identity has no `app_user`
    // row, so it stores `None` and does not run until an admin assigns one.
    let (published, on_column_change) =
        crate::routes::authored_pipelines::check_new_pipeline_definition(
            &state,
            tenant_id,
            author_id(&principal),
            &form.inputs,
            &form.steps,
            (&body.target_zone, &body.target_table),
            &body.published,
            body.on_column_change.as_deref(),
            authored_pipelines::TableProbePolicy::AllowUnmaterialized,
        )
        .await?;
    let input = CreatePipelineInput {
        incremental_strategy: materialization.incremental_strategy,
        partition_granularity: materialization.partition_granularity,
        lookback_hours: materialization.lookback_hours,
        name: body.name,
        kind: body.kind,
        source_zone: first.zone.clone(),
        source_table: first.table.clone(),
        incremental_column: materialization.incremental_column,
        transforms: form.legacy_transforms.unwrap_or_default(),
        inputs: form.inputs,
        steps: form.steps,
        published,
        on_column_change,
        fbic_enabled: body.fbic_enabled,
        target_zone: body.target_zone,
        target_table: body.target_table,
        schedule: body.schedule,
        owner: body.owner,
        description: body.description,
        max_retries: body.max_retries,
        tenant_id,
        depends_on: body.depends_on,
        connector_id,
        id: Some(id),
        target_lag: body.target_lag,
        // BLD-1 / D1: the creator is the author, so a pipeline reads as
        // the person who made it. Only a HUMAN principal gets an author:
        // `PrincipalId::Service` has no `app_user` row for the foreign
        // key to point at, and "the service account reads everything" is
        // exactly what this column exists to stop. Such a row stays
        // `run_as = NULL` and does not run until an admin assigns an
        // author (D2).
        run_as: author_id(&principal),
    };
    let created = create_named_pipeline(&state, &input, Some(principal.id.uuid())).await?;
    // WS5 item D4: best-effort, never turns a successful create into an
    // error. `create` has no internal (copilot tool) caller today
    // (confirmed by grepping `routes::ai::tools::pipelines` before adding
    // this parameter), so `Extension<Principal>`, not `Option`, matches
    // `pipeline:write`'s own `RequiresPermission` guarantee exactly.
    record_pipeline_audit(
        &state,
        &principal,
        "pipeline.create",
        &created.id,
        Value::Null,
    )
    .await;
    Ok((StatusCode::CREATED, ApiJson(created)))
}

/// A pipeline may only read from a connector its own tenant owns. An
/// unknown id, another tenant's connector and an unassigned one get the
/// same answer, so this is no oracle for which connector ids exist. A
/// creator in no tenant owns no connector, so it cannot name one.
///
/// `BLD-9` / decision 7 calls this from `PUT` too, with the PIPELINE's
/// tenant (the row `in_scope` already vouched for), so an edit cannot
/// attach a connector from another tenant.
pub(crate) async fn require_connector_in_tenant(
    pool: &PgPool,
    connector_id: &str,
    tenant_id: Option<Uuid>,
) -> Result<(), ApiError> {
    let connector = lakehouse_store::connectors::get_connector(pool, connector_id).await?;
    let tenant = tenant_id.map(|t| t.to_string());
    match (connector, tenant) {
        (Some(c), Some(tenant)) if c.tenant_id.as_deref() == Some(tenant.as_str()) => Ok(()),
        _ => Err(ApiError::BadRequest(format!(
            "connector {connector_id} is not a connector in your tenant"
        ))),
    }
}

/// Create a pipeline, turning a name collision into a sentence that says
/// what collided. The store's own message ("a record with that value
/// already exists") was shown to the user verbatim, which explains
/// nothing about which value or what to do next.
///
/// `changed_by` is the principal the route had on the
/// `Extension<Principal>`; it lands in the `created` version row's
/// `changed_by` column (Plan R4 2b). `routes::pipelines::generate`'s
/// own caller passes its own principal; the version row goes through
/// `create_pipeline`, so the create is captured in history without a separate
/// route-side write, and `generate` writes its own audit row
/// (`pipeline.generate`, `GOV-1 review`).
///
/// BLD-37: when the created pipeline already has a target lag, the lag
/// baseline is seeded to the current input content, the same as PUT
/// target-lag, so the first freshness check does not request a run for an
/// unchanged input.
///
/// # Errors
///
/// Returns the store error mapped for the route: `409` on a duplicate name
/// and the usual classified API error for anything else.
async fn create_named_pipeline(
    state: &AppState,
    input: &CreatePipelineInput,
    changed_by: Option<Uuid>,
) -> Result<pipelines::Pipeline, ApiError> {
    let pool = pool(state)?;
    let created = match pipelines::create_pipeline(pool, input, changed_by).await {
        Ok(created) => created,
        Err(StoreError::Conflict) => {
            return Err(ApiError::Conflict(format!(
                "a pipeline named \"{}\" already exists — pick a different name",
                input.name
            )));
        }
        Err(err) => return Err(err.into()),
    };
    if created.target_lag.is_some() {
        crate::pipeline_lag::seed_baseline_best_effort(state, pool, &created).await;
    }
    Ok(created)
}

/// The `POST /api/pipelines/generate` body. Mirrors `GeneratePipelineInput`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeneratePipelineBody {
    instruction: String,
    database: String,
}

/// Derive a `snake_case` pipeline name from free text, matching
/// `mock/pipelines.ts`'s `generatePipelineFromPrompt` fallback (first four
/// words, non-alnum stripped, lowercased) — used both as the final
/// fallback when the LLM is unavailable/returns nothing usable, and to
/// sanitize whatever name the LLM does propose.
///
/// BLD-21: the fallback `target_table` is `<name>_out`, so the derived name
/// must itself satisfy `crate::pipeline_compile::valid_name` with room for
/// that suffix. A prompt beginning with a digit or made of four long words
/// would otherwise author a pipeline the engine refuses on its next run —
/// a valid prompt must still produce a saveable pipeline.
fn derive_pipeline_name(text: &str) -> String {
    let mut name: String = text
        .split_whitespace()
        .take(4)
        .collect::<Vec<_>>()
        .join("_")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect::<String>()
        .to_lowercase();
    if name.is_empty() {
        return "agentic_pipeline".to_owned();
    }
    // Strip the reserved `__` prefix and a leading digit, then leave room
    // for `_out` within `MAX_NAME_CHARS`. The guard below is the defence in
    // depth: an unexpected shape falls back to a name known to be valid.
    name = name.trim_start_matches("__").to_owned();
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        name.insert(0, 'p');
    }
    let name: String = name
        .chars()
        .take(crate::pipeline_compile::MAX_NAME_CHARS - 4)
        .collect();
    if crate::pipeline_compile::valid_name(&name) {
        name
    } else {
        "agentic_pipeline".to_owned()
    }
}

/// Sanitize an LLM-proposed `targetTable` into a deterministic, strictly valid
/// identifier (`BLD-25`).
///
/// Models frequently return schema-qualified names (`"silver.daily_sales"`),
/// hyphenated/spaced/uppercase labels (`"Daily-Sales Summary"`), or reserved
/// shapes (`"__tmp"`, `"2026_sales"`, `""`). Rather than failing
/// `POST /api/pipelines/generate` with `400`, strip any leading schema
/// qualifier, normalize to lowercase ASCII `[a-z0-9_]` (collapsing runs of
/// separators into a single `_`), strip leading/trailing `_`, prefix a leading
/// digit with `'p'`, cap at [`crate::pipeline_compile::MAX_NAME_CHARS`], and
/// fall back to `<fallback_name>_out` (or `"agentic_pipeline_out"`) whenever
/// the cleaned candidate still fails [`crate::pipeline_compile::valid_name`].
/// Callers still pass the result through
/// [`crate::routes::authored_pipelines::validate_target_table`] so validation
/// is never weakened.
fn sanitize_generated_target_table(proposed: Option<&str>, fallback_name: &str) -> String {
    let fallback = {
        let candidate = format!("{fallback_name}_out");
        if crate::pipeline_compile::valid_name(&candidate) {
            candidate
        } else {
            "agentic_pipeline_out".to_owned()
        }
    };
    clean_generated_identifier(proposed, &fallback)
}

/// BLD-36: the source-table twin of [`sanitize_generated_target_table`]. A
/// model often answers `sourceTable` with the schema-qualified name it saw
/// (`"silver.orders"`), which the compiler refuses as an input table name;
/// clean it to a bare valid identifier or fall back to the instruction's
/// derived name, so a valid instruction produces a saveable draft.
fn sanitize_generated_source_table(proposed: Option<&str>, fallback_name: &str) -> String {
    let fallback = if crate::pipeline_compile::valid_name(fallback_name) {
        fallback_name.to_owned()
    } else {
        "agentic_pipeline".to_owned()
    };
    clean_generated_identifier(proposed, &fallback)
}

/// Normalize a model-proposed table name into a deterministic, strictly valid
/// identifier, or return `fallback` when nothing usable remains.
fn clean_generated_identifier(proposed: Option<&str>, fallback: &str) -> String {
    let Some(raw) = proposed else {
        return fallback.to_owned();
    };
    // Strip any schema/catalog qualifier by taking the last `.`-separated
    // segment, then drop surrounding quotes/backticks and normalize separators.
    let segment = raw.rsplit('.').next().unwrap_or(raw).trim();
    let mut cleaned = String::with_capacity(segment.len());
    let mut prev_underscore = false;
    for ch in segment.chars() {
        if ch.is_ascii_alphanumeric() {
            cleaned.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if matches!(ch, '"' | '\'' | '`') {
            // Strip identifier quotes without introducing underscores.
        } else if !prev_underscore && !cleaned.is_empty() {
            cleaned.push('_');
            prev_underscore = true;
        }
    }
    let mut cleaned = cleaned.trim_matches('_').to_owned();
    if cleaned.is_empty() {
        return fallback.to_owned();
    }
    if cleaned.starts_with(|c: char| c.is_ascii_digit()) {
        cleaned.insert(0, 'p');
    }
    let cleaned: String = cleaned
        .chars()
        .take(crate::pipeline_compile::MAX_NAME_CHARS)
        .collect();
    let cleaned = cleaned.trim_end_matches('_').to_owned();
    if crate::pipeline_compile::valid_name(&cleaned) {
        cleaned
    } else {
        fallback.to_owned()
    }
}

/// `POST /api/pipelines/generate` — ask the LLM to name/scaffold a pipeline
/// from a natural-language instruction, then author it the same way
/// [`create`] does. Returns 201.
///
/// The LLM is asked only for a short pipeline name; the rest of the
/// pipeline (kind/source/target/schedule) is filled in deterministically
/// from `instruction`/`database`, matching `mock/pipelines.ts`'s
/// `generatePipelineFromPrompt` shape (`kind: "incremental"`,
/// `schedule: "On demand"`, `owner: "Agentic Builder"`). If the LLM call
/// fails or returns something unusable, [`derive_pipeline_name`]'s
/// deterministic fallback is used instead — an LLM outage must not turn
/// this endpoint into a 503 when the mock-equivalent behavior never needed
/// the LLM to succeed at all.
///
/// The console's only caller of this route, the pipelines page's Agentic
/// Builder dialog, was removed in `WS1` task 1.11 (it produced a draft
/// "from mock agent phases", not a real generation). The route stays
/// registered, unchanged, for `WS7`'s copilot to call instead.
///
/// # Errors
///
/// 400 on a malformed body, a Bronze `database`, or a transform the model
/// proposed that is outside the grammar; 422 when the compiled draft names a
/// table its author may not read; 409 if the derived name collides; 503/500
/// as above. BLD-13: all of these happen before any row is stored.
pub async fn generate(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<(StatusCode, ApiJson<pipelines::Pipeline>)> {
    crate::routes::support::require_full_install(&state)?;

    // Same tenant rule as `create`: the draft lands in the caller's tenant.
    let tenant_id = crate::tenant_scope::resolve(&principal, &headers)?;
    let body: GeneratePipelineBody = parse_body(&body)?;
    // BLD-19: the draft's source and target are the same zone, so both
    // spellings must name `serving` for a Gold draft — the catalog only
    // lists `silver` and `serving`.
    let database =
        crate::routes::authored_pipelines::canonical_clickhouse_zone(&body.database).to_owned();
    // The draft used to be a name and nothing else: every generated
    // pipeline arrived reading `source_table` → `target_table`, kind
    // "incremental", schedule "On demand", whatever had been asked for.
    // The model now proposes the shape too, and every field it does not
    // give falls back to something derived rather than invented.
    let draft = llm_pipeline_draft(&state, &body.instruction, &database).await;
    let fallback_name = derive_pipeline_name(&body.instruction);
    let name = draft
        .as_ref()
        .and_then(|d| d.name.clone())
        .unwrap_or(fallback_name.clone());
    let mut kind = draft
        .as_ref()
        .and_then(|d| d.kind.clone())
        .filter(|k| PIPELINE_KINDS.contains(&k.as_str()))
        .unwrap_or_else(|| "batch".to_owned());
    let materialization = draft_materialization(draft.as_ref(), &mut kind)?;
    // BLD-36: clean a schema-qualified or otherwise dirty model-proposed
    // source table the same way `targetTable` is cleaned, so a valid
    // instruction yields a draft `create` could have saved.
    let source_table = sanitize_generated_source_table(
        draft.as_ref().and_then(|d| d.source_table.as_deref()),
        &fallback_name,
    );
    // BLD-25: sanitize whatever `targetTable` the LLM proposed (schema prefix,
    // hyphens, spaces, uppercase, reserved `__`, empty) into a clean identifier
    // with deterministic fallback, then run the exact same `validate_target_table`
    // guard `create` enforces so validation is never weakened.
    let target_table = sanitize_generated_target_table(
        draft.as_ref().and_then(|d| d.target_table.as_deref()),
        &fallback_name,
    );
    crate::routes::authored_pipelines::validate_target_table(&target_table)?;
    let schedule = draft
        .as_ref()
        .and_then(|d| d.schedule.clone())
        .unwrap_or_else(|| "On demand".to_owned());
    // BLD-13: a drafted pipeline must pass the SAME checks `create` runs
    // before a row is written. The canonicalised zone (`database`, BLD-19)
    // is both the source and the target zone of a generated draft, so
    // Bronze is refused here with the same message `create` answers:
    // Bronze is written by ingestion and by nothing else.
    crate::routes::authored_pipelines::validate_target_zone(&database)?;
    // BLD-13: parse and normalize whatever the model proposed into D1's
    // shape through the very same form `create` uses. A transform the model
    // invented that is outside the grammar is refused with the same 400
    // (naming its index); a valid draft now stores populated inputs/steps
    // instead of two empty arrays that would compile into a bare copy.
    let transforms = draft
        .as_ref()
        .map(|d| d.transforms.clone())
        .unwrap_or_default();
    let form = crate::routes::authored_pipelines::definition_form(
        None,
        None,
        Some(database.as_str()),
        Some(source_table.as_str()),
        Some(&transforms),
    )?;
    // BLD-13: the first-input guard `create` runs. `generate` never wires
    // upstreams, names a connector or sets a target lag, so the other
    // `create` checks (`validate_per_table_upstream`, `validate_upstreams`,
    // `check_connector_for_definition`, `validate_target_lag`, `max_retries`)
    // have nothing to act on here — a comment, not a silently dropped check.
    let first = crate::routes::authored_pipelines::first_input(&form)?;
    crate::routes::authored_pipelines::validate_per_table_upstream(&first.zone, Some(&[]))?;
    // BLD-13: compile, gate and rewrite as the author BEFORE the row exists,
    // exactly as `create` does. A model that names a table its author may
    // not read is refused now, not when someone tries to run the draft.
    // BLD-17 S1-T3: a generated draft publishes nothing, and being a NEW
    // pipeline it starts on P10's `add`; this is `create`'s own helper, so
    // the two routes cannot drift (BLD-13).
    let (published, on_column_change) =
        crate::routes::authored_pipelines::check_new_pipeline_definition(
            &state,
            tenant_id,
            author_id(&principal),
            &form.inputs,
            &form.steps,
            (&database, &target_table),
            &[],
            None,
            authored_pipelines::TableProbePolicy::RequireMaterialized,
        )
        .await?;
    let input = CreatePipelineInput {
        incremental_strategy: materialization.incremental_strategy,
        partition_granularity: materialization.partition_granularity,
        lookback_hours: materialization.lookback_hours,
        inputs: form.inputs,
        steps: form.steps,
        published,
        on_column_change,
        name,
        kind,
        // BLD-13: the source is the form's first input (the legacy shape
        // `generate` builds carries `database`/`source_table`, so this is
        // the same value `create`-era code stored), read from the parsed
        // form rather than re-derived, so the stored row and the compiled
        // definition cannot disagree. BLD-19: the zone is the canonical
        // `serving` for a Gold draft, because the form was built from it.
        source_zone: first.zone.clone(),
        source_table: first.table.clone(),
        // The draft LLM call proposes an incremental column/transforms too
        // (see `PipelineDraft` below); nothing asks it for FBIC, so that
        // stays the same honest "not configured" default `create` uses
        // when a human author leaves it unset.
        incremental_column: materialization.incremental_column,
        // BLD-13: the grammar-checked transforms from the form, so the
        // stored legacy strings and the stored steps say the same thing.
        transforms: form.legacy_transforms.unwrap_or_default(),
        fbic_enabled: false,
        target_zone: database,
        target_table,
        schedule,
        owner: Some("Agentic Builder".to_owned()),
        // The instruction is kept verbatim as the description: it is the
        // only record of what this pipeline was asked to do.
        description: Some(body.instruction.clone()),
        // No LLM-driven override for `max_retries` yet — a model that has
        // not been told about the new column would either fabricate or
        // echo a default. The store's migration `DEFAULT 2` is the
        // honest answer for a draft nobody has asked to tune.
        max_retries: None,
        tenant_id,
        // Agentic-builder output never carries upstream wiring: a draft
        // proposed by the LLM is validated against the grammar and the
        // table schema, never the chain semantics — those are an
        // author's deliberate call, not an LLM's. R3 plan 2a.
        depends_on: Vec::new(),
        connector_id: None,
        // `generate` never ran `validate_depends_on` (the comment above)
        // so no id was minted in advance — the store's default `slug_id`
        // path applies. PR #57 review F1.7.
        id: None,
        // BLD-2 T4: same as `create` — a pipeline an LLM drafts starts
        // with no target lag until a user or the assistant sets one.
        target_lag: None,
        // BLD-1 / D1: the LLM proposes the SHAPE, never the identity. The
        // author is the human who asked, exactly as in `create`.
        run_as: author_id(&principal),
    };
    let created = create_named_pipeline(&state, &input, Some(principal.id.uuid())).await?;
    // `GOV-1 review`: the route authors a pipeline, so it is on the audit
    // trail like `create`, under its own action so that a pipeline a model
    // drafted can be told from one a person wrote. The row names the
    // pipeline and carries no argument: the instruction stays out of it.
    record_pipeline_audit(
        &state,
        &principal,
        "pipeline.generate",
        &created.id,
        Value::Null,
    )
    .await;
    Ok((StatusCode::CREATED, ApiJson(created)))
}

/// The kinds a pipeline may be authored as today (BLD-12). `"document"` and
/// `"vector"` remain readable in old rows but no model or person may create
/// one; the same two values are the API's `ACTIVE_PIPELINE_KINDS`.
const PIPELINE_KINDS: [&str; 2] = ["batch", "incremental"];

/// What the model proposes for a pipeline. Every field is optional: a
/// missing one falls back to something derived from the instruction, and a
/// failed call falls back entirely, rather than surfacing an LLM outage as
/// a hard error on a form the user has already filled in.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PipelineDraft {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    source_table: Option<String>,
    #[serde(default)]
    target_table: Option<String>,
    #[serde(default)]
    schedule: Option<String>,
    #[serde(default)]
    incremental_column: Option<String>,
    #[serde(default)]
    incremental_strategy: Option<String>,
    #[serde(default)]
    partition_granularity: Option<String>,
    #[serde(default)]
    lookback_hours: Option<i32>,
    #[serde(default)]
    transforms: Vec<String>,
}

/// BLD-12: validate the materialization a model proposed. A draft that asks
/// for incremental without a usable cursor (or with an invented strategy)
/// would fail on its first run, so fall back to the full rebuild the row can
/// actually execute instead of storing a broken definition.
fn draft_materialization(
    draft: Option<&PipelineDraft>,
    kind: &mut String,
) -> Result<crate::routes::authored_pipelines::MaterializationConfig, ApiError> {
    let proposed = crate::routes::authored_pipelines::validate_materialization(
        kind,
        draft.and_then(|d| d.incremental_column.clone()),
        draft.and_then(|d| d.incremental_strategy.clone()),
        draft.and_then(|d| d.partition_granularity.clone()),
        draft.and_then(|d| d.lookback_hours),
    );
    if let Ok(config) = proposed {
        return Ok(config);
    }
    tracing::warn!("pipeline draft: incomplete incremental config, falling back to batch");
    kind.clear();
    kind.push_str("batch");
    crate::routes::authored_pipelines::validate_materialization(kind, None, None, None, None)
}

/// BLD-36: the draft prompt and the transform grammar must describe the same
/// contract. The previous prompt asked only for "array of short strings", so
/// a model could answer with prose or SQL fragments that our own grammar
/// refused with `malformed transform` on a valid instruction. The exact five
/// forms below are the ones `transform_grammar::parse_transform` accepts.
const PIPELINE_DRAFT_SYSTEM_PROMPT: &str = "You draft data pipelines. Reply with ONLY a JSON object, no prose \
     and no code fence, with the keys: name (short snake_case), kind \
     (one of batch, incremental), sourceTable (bare table name, no schema prefix), \
     targetTable (bare table name, no schema prefix), schedule (human readable, e.g. \"Every hour\"), \
     incrementalColumn (or null; required when kind is incremental), \
     incrementalStrategy (append or partition_replace, default append), \
     partitionGranularity (day or month, default day), \
     lookbackHours (0 to 720, default 0), transforms (array of strings, each EXACTLY one \
     of these forms and NEVER SQL or prose: \"dedupe(col)\", \"filter(col = 'value')\" \
     with operator = != < > <= >=, \"rename(old,new)\", \"cast(col,Int64)\" with \
     String Int32 Int64 Float64 Boolean Date DateTime UUID, or \"select(col1,col2)\"; \
     use [] when there are no transforms).";

/// Ask the LLM to draft a pipeline for `instruction` against `database`.
async fn llm_pipeline_draft(
    state: &AppState,
    instruction: &str,
    database: &str,
) -> Option<PipelineDraft> {
    use lakehouse_llm::{ChatMessage, ChatOptions, ChatRole};
    let messages = vec![
        ChatMessage {
            role: ChatRole::System,
            content: PIPELINE_DRAFT_SYSTEM_PROMPT.to_owned(),
        },
        ChatMessage {
            role: ChatRole::User,
            content: format!("Database: {database}\nRequest: {instruction}"),
        },
    ];
    // Generous enough for a model that thinks before it answers: a reply
    // cut off mid-JSON parses as nothing, and the caller then silently
    // gets the fallback draft.
    // `ADM-9`: the client comes from the resolver, which rebuilds it when
    // the effective provider settings change.
    let assistant = crate::runtime_settings::assistant(state).await;
    let reply = match assistant
        .client
        .chat(
            &messages,
            ChatOptions {
                temperature: Some(0.2),
                max_tokens: Some(900),
            },
        )
        .await
    {
        Ok(reply) => reply,
        Err(err) => {
            tracing::warn!(%err, "pipeline draft: LLM unavailable, using the derived draft");
            return None;
        }
    };
    let Some(json) = extract_json_object(&reply) else {
        tracing::warn!(
            reply = %reply.chars().take(200).collect::<String>(),
            "pipeline draft: reply contained no JSON object"
        );
        return None;
    };
    let mut draft: PipelineDraft = match serde_json::from_str(json) {
        Ok(draft) => draft,
        Err(err) => {
            tracing::warn!(
                %err,
                json = %json.chars().take(200).collect::<String>(),
                "pipeline draft: reply was not the expected shape"
            );
            return None;
        }
    };
    // The name is run through the same sanitizer the fallback uses, so
    // whatever the model returns is still a usable identifier.
    draft.name = draft
        .name
        .map(|n| derive_pipeline_name(&n))
        .filter(|n| n != "agentic_pipeline");
    Some(draft)
}

/// The transitions `POST /api/pipelines/{id}/status` permits, checked
/// BEFORE any store call — exactly the lifecycle moves this plan's own
/// tasks need, nothing broader (judge review V9: the first draft let a
/// `pipeline:write` principal set a RUN-DERIVED status — `"running"`,
/// `"completed"`, `"failed"`, `"degraded"`, `"partial"` — fabricating an
/// outcome no real execution produced).
///
/// `("draft", "ready")` is the only entry: it is the one transition WS4's
/// G7 gate and console "Activate" action work both need (an
/// authored pipeline otherwise never leaves `"draft"`). No other transition
/// is added speculatively — `pause`/`resume` (this module's own
/// [`pause`]/[`resume`] -> [`authored_status`] -> `pipelines::set_status`)
/// already move a pipeline between `"ready"`/`"paused"` directly, bypassing
/// this route entirely, so this table does not duplicate that pair.
/// Extending this table for a genuinely new need is a one-line, reviewable
/// addition with its own test — not a reason to let this route accept an
/// arbitrary target status today.
const ALLOWED_TRANSITIONS: &[(&str, &str)] = &[("draft", "ready")];

fn is_known_target_status(to: &str) -> bool {
    ALLOWED_TRANSITIONS.iter().any(|(_, t)| *t == to)
}

fn is_allowed_transition(from: &str, to: &str) -> bool {
    ALLOWED_TRANSITIONS
        .iter()
        .any(|(f, t)| *f == from && *t == to)
}

/// The `POST /api/pipelines/{id}/status` body.
#[derive(Debug, Deserialize)]
struct SetStatusBody {
    status: String,
}

/// `POST /api/pipelines/{id}/status` — move an authored pipeline between
/// lifecycle states named in [`ALLOWED_TRANSITIONS`] (WS4 item D4). Only
/// ever applies to a Postgres-authored (`pl-`-prefixed) pipeline — a
/// `Dagster` job has no `pipeline_definition` row to update.
///
/// # Errors
///
/// 404 if `id` is not a `pl-` id, or names one with no matching row; 400 if
/// `status` is not a KNOWN TARGET of any transition in
/// [`ALLOWED_TRANSITIONS`] (checked before any store call — no read, no
/// write); 409 if `status` is a known target but the pipeline's CURRENT
/// status is not an allowed source for it (checked after a read, before any
/// WRITE); BLD-13: on a `ready` target, 400/422 when the stored definition
/// fails the same checks `create` runs (Bronze target, a bad transform, an
/// unauthorized source, …), with the status left untouched. A genuine store
/// failure below that point (e.g. a database outage) keeps `StoreError`'s
/// existing classification via `?` — it is never folded into 400, since an
/// outage is not a caller error.
pub async fn set_status_route(
    State(state): State<AppState>,
    principal: Option<Extension<Principal>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<ApiJson<pipelines::Pipeline>> {
    crate::routes::support::require_full_install(&state)?;

    let Some(Extension(principal)) = principal else {
        return Err(ApiError::unauthorized().into());
    };
    if !id.starts_with("pl-") {
        return Err(ApiError::NotFound(format!("Pipeline {id} not found")).into());
    }
    // F2.1 (PR #59 review): tenant scope check before any store read or
    // orchestrator reload.
    crate::routes::authored_pipelines::in_scope(state.pg.as_deref(), &principal, &headers, &id)
        .await?;
    let body: SetStatusBody = parse_body(&body)?;

    // Unknown/run-derived target status -> 400, before touching the store
    // at all (no read, no write) — this is what stops a pipeline:write
    // principal from ever setting "completed"/"running"/"failed"/
    // "degraded"/"partial" through this route (judge review V9).
    if !is_known_target_status(&body.status) {
        return Err(ApiError::BadRequest(format!(
            "{:?} is not a status this route can set; the only transitions permitted are \
             {ALLOWED_TRANSITIONS:?}",
            body.status
        ))
        .into());
    }

    // A READ (not a write) to learn the current status before deciding
    // whether this specific transition is allowed.
    let current = pipelines::get_pipeline(pool(&state)?, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Pipeline {id} not found")))?;

    // Disallowed from-state -> 409, still before any store WRITE.
    if !is_allowed_transition(&current.status, &body.status) {
        return Err(ApiError::Conflict(format!(
            "cannot move pipeline {id} from {:?} to {:?}",
            current.status, body.status
        ))
        .into());
    }

    // BLD-13: `draft -> ready` is where a stored row becomes runnable, so it
    // must carry the same checks `create` applied when the row was written.
    // A legacy/corrupt draft (Bronze target, bad transform, a source its
    // author may not read) is refused here instead of failing at run time.
    // Only the `"ready"` target is gated: pausing or demoting a broken
    // pipeline goes through `pause`/`authored_status` and must still work.
    if body.status == "ready" {
        let pool = pool(&state)?;
        // `get_definition` does the same legacy conversion as the store's
        // migration `0140`: an old row with empty inputs/steps is rebuilt
        // from its source zone/table and transforms, so the checks below
        // see the definition the row actually means.
        let stored = pipelines::get_definition(pool, &id)
            .await?
            .ok_or_else(|| ApiError::NotFound(format!("Pipeline {id} not found")))?;
        crate::routes::authored_pipelines::validate_target_zone(&stored.target_zone)?;
        let first = crate::routes::authored_pipelines::first_of(&stored.inputs)?;
        // BLD-30 (QA LH-BLD-2-01 F4): promoting a draft must not make a
        // cursor the source table lacks runnable. The stored row was saved
        // before this check existed (or by a path that does not know it), so
        // `draft -> ready` re-runs it here. PR #840 review 1 SHOULD-FIX 2:
        // the result is not a draft, so an unreadable source is refused too.
        crate::routes::authored_pipelines::validate_cursor_in_source(
            &state,
            stored.incremental_column.as_deref(),
            &first,
            false,
        )
        .await?;
        crate::routes::authored_pipelines::validate_per_table_upstream(
            &first.zone,
            Some(&current.depends_on),
        )?;
        // `depends_on` is checked against the authored graph and Dagster
        // exactly as `create` checks it; an unreachable Dagster degrades to
        // "no Dagster upstreams", never a 500. An empty chain is a no-op.
        crate::routes::authored_pipelines::validate_upstreams(
            &state,
            &id,
            &current.depends_on,
            "ready",
        )
        .await?;
        crate::routes::authored_pipelines::validate_target_lag(current.target_lag)?;
        // The connector was checked for tenant and source when it was set;
        // `Keep` re-checks the source rule against today's inputs without
        // re-running the tenant check (`update` does the same on a kept one).
        if let Some(connector_id) = current.connector_id.as_deref() {
            crate::routes::authored_pipelines::check_connector_for_definition(
                pool,
                &lakehouse_store::pipelines::ConnectorChange::Keep,
                Some(connector_id),
                current.tenant_id,
                &stored.inputs,
            )
            .await?;
        }
        // BLD-13: compile, gate and rewrite as the stored author, the same
        // save-time check `create` ran. `run_as = None` is an honest "no
        // author" (D2): the check stores nothing new about the identity and
        // does not block the promotion, exactly as it does not block create.
        let ready_probe_policy =
            authored_pipelines::draft_ready_probe_policy(&stored.inputs, &current.depends_on);
        crate::routes::authored_pipelines::compile_and_save_check(
            &state,
            current.tenant_id,
            current.run_as,
            &stored.inputs,
            &stored.steps,
            (&stored.target_zone, &stored.target_table),
            ready_probe_policy,
        )
        .await?;
        // BLD-17 S1-T3: the row that becomes runnable must also hold a
        // published list that still compiles and passes the gate — the same
        // published-list check create, update, restore and generate run, so a
        // draft whose stored published step no longer names a step is refused
        // here instead of failing on its first run.
        crate::routes::authored_pipelines::check_published_definition(
            &state,
            current.tenant_id,
            current.run_as,
            &stored.inputs,
            &stored.steps,
            (&stored.target_zone, &stored.target_table),
            &stored.published,
            ready_probe_policy,
        )
        .await?;
        // BLD-17 P9: the stored choice must still be one of the three (the
        // column CHECK guarantees it; this refuses a hand-edited row before
        // the orchestrator ever reads it).
        crate::routes::authored_pipelines::parse_on_column_change(&stored.on_column_change)?;
    }

    // Only NOW, after both checks pass, does a write happen. A StoreError
    // here (a real database failure, or — belt-and-suspenders — the CHECK
    // constraint rejecting something this route's own checks already
    // should have caught) keeps its existing classification via `?`
    // (StoreError::Database -> ApiError::Internal with the fixed "database
    // error" message, never a 400 — an outage must not read as a bad
    // request, judge review V9).
    let mut updated = pipelines::set_status(pool(&state)?, &id, &body.status)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Pipeline {id} not found")))?;
    updated.next_run_at = authored_next_run_at(&updated, OffsetDateTime::now_utc());
    // A pipeline that just became ready needs a job: the orchestrator builds
    // it on reload. BLD-11 D8 (F6) / BLD-23: the status write has already
    // committed, so answer now and schedule a single-flight debounced reload.
    state.orchestrator_reloader.request_reload();
    Ok(ApiJson(updated))
}

/// `POST /api/pipelines/{id}/pause` — pause a pipeline. Dispatches on
/// whether `id` names a Postgres-authored draft (id prefix `pl-`, no
/// backing job) or a real `Dagster` job (pauses its first schedule, if
/// any).
///
/// `principal` is `Option<Extension<Principal>>` — see [`trigger`]'s doc
/// comment; `routes::ai::tools::pipelines::pause_pipeline` calls this
/// handler directly, bypassing `crate::policy::auth_gate`.
///
/// # Errors
///
/// 401 if no principal is present; 404 if `id` is unknown (or names a job
/// with no schedule to pause); 503 as above.
pub async fn pause(
    State(state): State<AppState>,
    principal: Option<Extension<Principal>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(err) = crate::routes::support::require_full_install(&state) {
        return crate::error::ApiRejection(err).into_response();
    }

    let Some(Extension(principal)) = principal else {
        return ApiRejection(ApiError::unauthorized()).into_response();
    };
    // F2.1 (PR #59 review): tenant scope check on `pl-` ids. The pause
    // route also flips a schedule on/off in Dagster — without the check,
    // a caller from another tenant could pause a running chain in their
    // own tenant by accident.
    if let Err(rejection) =
        crate::routes::authored_pipelines::in_scope(state.pg.as_deref(), &principal, &headers, &id)
            .await
    {
        return ApiRejection(rejection.0).into_response();
    }
    let response = set_pipeline_paused(&state, &id, true).await;
    if response.status().is_success() {
        record_pipeline_audit(&state, &principal, "pipeline.pause", &id, Value::Null).await;
    }
    response
}

/// `POST /api/pipelines/{id}/resume` — the inverse of [`pause`]. See its
/// doc comment for the `Option<Extension<Principal>>` shape.
///
/// # Errors
///
/// 401 if no principal is present; 404/503 as [`pause`].
pub async fn resume(
    State(state): State<AppState>,
    principal: Option<Extension<Principal>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(err) = crate::routes::support::require_full_install(&state) {
        return crate::error::ApiRejection(err).into_response();
    }

    let Some(Extension(principal)) = principal else {
        return ApiRejection(ApiError::unauthorized()).into_response();
    };
    // F2.1 (PR #59 review): tenant scope check on `pl-` ids; see
    // `pause` for the rationale.
    if let Err(rejection) =
        crate::routes::authored_pipelines::in_scope(state.pg.as_deref(), &principal, &headers, &id)
            .await
    {
        return ApiRejection(rejection.0).into_response();
    }
    let response = set_pipeline_paused(&state, &id, false).await;
    if response.status().is_success() {
        record_pipeline_audit(&state, &principal, "pipeline.resume", &id, Value::Null).await;
    }
    response
}

async fn set_pipeline_paused(state: &AppState, id: &str, paused: bool) -> Response {
    if id.starts_with("pl-") {
        return match authored_status(state, id, paused).await {
            Ok(Some(p)) => (StatusCode::OK, ApiJson(p)).into_response(),
            Ok(None) => (
                StatusCode::NOT_FOUND,
                ApiJson(json!({ "error": format!("Pipeline {id} not found") })),
            )
                .into_response(),
            Err(err) => crate::error::ApiRejection(err).into_response(),
        };
    }
    dagster_schedule_toggle(state, id, paused).await
}

async fn authored_status(
    state: &AppState,
    id: &str,
    paused: bool,
) -> Result<Option<pipelines::Pipeline>, ApiError> {
    let status = if paused { "paused" } else { "ready" };
    let mut updated = pipelines::set_status(pool(state)?, id, status).await?;
    if let Some(pipeline) = updated.as_mut() {
        pipeline.next_run_at = authored_next_run_at(pipeline, OffsetDateTime::now_utc());
        if paused {
            // Stop BEFORE the reload: the sensors and schedule still exist
            // in the current code location, so their stored instigation
            // state really moves to STOPPED. Stopping after the reload
            // would find no sensor (the Python factory omits it for a
            // `paused` row) and leave the old RUNNING state stored.
            toggle_authored_automation(state, id, false).await;
            let _ = state
                .orchestrator_reloader
                .reload_and_wait(LAUNCH_JOB_WAIT_TIMEOUT)
                .await;
        } else {
            // Reload BEFORE starting: a paused pipeline's per-pipeline
            // schedule/sensors have no definition in the current code
            // location. Dagster preserves stored STOPPED state when the
            // factory re-emits them, and `default_status=RUNNING` applies
            // only to freshly created sensors. Starting first would hit
            // `SensorNotFoundError` and leave them stopped.
            let _ = state
                .orchestrator_reloader
                .reload_and_wait(LAUNCH_JOB_WAIT_TIMEOUT)
                .await;
            toggle_authored_automation(state, id, true).await;
        }
    }
    Ok(updated)
}

/// Switch the stored `Dagster` state of the one remaining per-pipeline
/// automation for an authored pipeline: its cron schedule
/// (`authored__<id>_schedule`).
///
/// `BLD-24` D4a + D4b (`LH-EXTRA-16`): all three authored trigger sensors
/// (`authored_lag_sensor`, `authored_dependency_sensor`, and
/// `authored_chain_sensor`) are consolidated fleet-wide sensors that read
/// `status = 'ready'` live from `PostgreSQL` on every tick, so pausing or
/// resuming one pipeline NEVER stops or starts any sensor (and per-pipeline
/// `_lag`, `_after`, and `_chain` sensors no longer exist).
///
/// The flip is best effort: the status is the record, and a pipeline without a
/// cron schedule returns an `Ok` outcome with `error` set, which is logged
/// here and never surfaced.
async fn toggle_authored_automation(state: &AppState, id: &str, running: bool) {
    // The status is the record; the orchestrator's schedule is what
    // actually fires. Its stored on/off state outlives a reload, so it
    // is switched directly as well as rebuilt. An authored pipeline
    // with no cron schedule has none to switch, which is not an error.
    let schedule = authored_pipelines::schedule_name(id);
    let switched = if running {
        state.dagster.start_schedule(&schedule).await
    } else {
        state.dagster.stop_schedule(&schedule).await
    };
    if let Ok(ScheduleOutcome {
        error: Some(err), ..
    }) = switched
    {
        tracing::info!(%err, pipeline_id = id, "authored schedule not switched");
    }
}

async fn dagster_schedule_toggle(state: &AppState, job_name: &str, paused: bool) -> Response {
    let jobs = match state.dagster.list_jobs_with_schedules().await {
        Ok(jobs) => jobs,
        Err(err) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                ApiJson(json!({ "error": upstream_message(err) })),
            )
                .into_response();
        }
    };
    let Some(job) = jobs.iter().find(|j| j.name == job_name) else {
        return (
            StatusCode::NOT_FOUND,
            ApiJson(json!({ "error": format!("Pipeline {job_name} not found") })),
        )
            .into_response();
    };
    let Some(schedule) = job.schedules.first() else {
        return (
            StatusCode::CONFLICT,
            ApiJson(
                json!({ "error": format!("Pipeline {job_name} has no schedule to pause/resume") }),
            ),
        )
            .into_response();
    };
    let outcome = if paused {
        state.dagster.stop_schedule(&schedule.name).await
    } else {
        state.dagster.start_schedule(&schedule.name).await
    };
    match outcome {
        Ok(o) if o.ok => {
            (StatusCode::OK, ApiJson(schedule_mutation_body(job, paused))).into_response()
        }
        Ok(o) => (
            StatusCode::CONFLICT,
            ApiJson(json!({
                "error": o
                    .error
                    .map_or_else(|| "schedule mutation failed".to_owned(), upstream_message)
            })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            ApiJson(json!({ "error": upstream_message(err) })),
        )
            .into_response(),
    }
}

/// Build the pause/resume response body for a `Dagster`-backed pipeline.
/// Same reasoning as [`dagster_pipeline_row`]: no lineage, `SLA`, freshness,
/// or last-run time is known here, so all five are `null` rather than the
/// literal `true`/`""`/`0` this endpoint used to return unconditionally.
fn schedule_mutation_body(job: &DgJob, paused: bool) -> Value {
    json!({
        "id": job.name,
        "name": job.name,
        "kind": "batch",
        "status": if paused { "paused" } else { "ready" },
        "owner": TENANT_OWNER.as_str(),
        "source": Value::Null,
        "target": Value::Null,
        "schedule": schedule_label(job),
        "lastRunAt": Value::Null,
        "nextRunAt": next_run_at_json(job),
        "slaOk": Value::Null,
        "freshnessLagSeconds": Value::Null,
    })
}

/// Resolved identity of a run checked by [`enforce_run_id_pipeline_scope`]:
/// the `Dagster` job name (used for job-specific refusals such as `DATA-61`'s
/// `file_ingest_job` guard) and the caller-facing `pipelineId` (`pl-...` for
/// authored pipelines, or the `Dagster` job name for native jobs — `BLD-26`,
/// `LH-BLD-15-03`).
struct RunScope {
    job_name: String,
    pipeline_id: String,
}

/// F2.1 (PR #59 review) helper: the runId-keyed pipeline routes
/// (`run_steps` / `run_logs` / `retry_run` / `cancel_run`) do not carry
/// a path `id` (the `/api/pipelines/runs/{runId}/retry` and `/cancel`
/// paths have no `{id}` segment); the scope has to come from the run's
/// owning pipeline name, looked up once at the top of the route via
/// `pipeline_run_pipeline_name`. An `authored__<id>` name maps back to
/// `pl-<id>` and goes through
/// [`crate::routes::authored_pipelines::in_scope_by_safe_name`]; a
/// `Dagster`-native name is un-tenanted (every other `Dagster` job in the
/// orchestrator is) and proceeds.
///
/// The helper returns a `Response` so the caller can `return rejection;`
/// directly. A `RunNotFoundError` (or `__typename != "Run"`) becomes the
/// same "run not found" body the routes' other branches produce, so a
/// caller cannot tell "out of scope" from "no such run". A failed
/// `pipeline_run_pipeline_name` surfaces as 503 with the FIXED body
/// `{"error": "orchestrator error"}` and the detail only to `tracing`
/// (PR #80 review BLOCKER 1, AGENTS.md principle 4).
///
/// It answers the run's [`RunScope`] (job name plus resolved `pipelineId`),
/// which `DATA-61` reads to refuse re-running `file_ingest_job` and which
/// [`retry_run`] / [`cancel_run`] echo as `pipelineId` (`BLD-26`,
/// `LH-BLD-15-03`).
// Same reason as `authored_launch_target` above: the `Err` is the ready
// rejection the caller returns, not a value it inspects (REL-9, D2).
#[allow(
    clippy::result_large_err,
    reason = "the Err is a ready Response the route returns verbatim; boxing it would change every call site for no gain on the success path"
)]
async fn enforce_run_id_pipeline_scope(
    state: &AppState,
    principal: &Principal,
    headers: &HeaderMap,
    run_id: &str,
) -> Result<RunScope, Response> {
    let pipeline_name = match state.dagster.pipeline_run_pipeline_name(run_id).await {
        Ok(Some(name)) => name,
        Ok(None) => {
            return Err((
                StatusCode::NOT_FOUND,
                ApiJson(json!({ "error": format!("run {run_id} not found") })),
            )
                .into_response());
        }
        Err(err) => {
            // PR #80 review BLOCKER 1: this branch answered
            // `js_error(err)`, i.e. it rendered the orchestrator-side
            // failure into the caller's 503 body — upstream text in a
            // response (AGENTS.md principle 4), added by this PR on all
            // four runId routes. `pipeline_run_pipeline_name` can only
            // fail two ways (see `lakehouse_dagster::DgClient::
            // pipeline_run_pipeline_name`): a transport failure
            // (`DgError::Transport`, whose `Display` is the fixed
            // "fetch failed"; the real `reqwest` error, URL included,
            // stays its `#[source]`) or a response body that is not
            // valid JSON (`DgError::Server`, carrying the parse error).
            // Neither is a caller-facing message, and the body must not
            // depend on which variant arrived, so it is FIXED here and
            // the detail goes to `tracing` — the same treatment this
            // PR's other F2.7 sites use (e.g. the `run_config_schema`
            // arm, `pipeline config-schema: orchestrator unreachable`).
            tracing::warn!(%err, "pipeline run scope: orchestrator lookup failed");
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                ApiJson(json!({ "error": "orchestrator error" })),
            )
                .into_response());
        }
    };
    let Some(suffix) = crate::routes::authored_pipelines::pipeline_id_from_job_name(&pipeline_name)
    else {
        // Dagster-native job name — un-tenanted, proceed. Its API
        // `pipelineId` is the job name itself.
        return Ok(RunScope {
            pipeline_id: pipeline_name.clone(),
            job_name: pipeline_name,
        });
    };
    // F2.1 (PR #59 review): the factory's `_dagster_safe_name` collapses
    // every `pl-foo-bar` and `pl_foo_bar` to the same `pl_foo_bar`, so
    // the original id is not recoverable from the safe suffix. Look up
    // the row directly — `in_scope_by_safe_name` finds it via
    // `translate(id, '-', '_') = $1` and applies the same `matches_scope`
    // rule `in_scope` does, with the same body. A missing pool → default
    // 404, just like `in_scope`'s case 2.
    let Some(pool) = state.pg.as_deref() else {
        return Err((
            StatusCode::NOT_FOUND,
            ApiJson(json!({ "error": format!("Pipeline {suffix} not found") })),
        )
            .into_response());
    };
    let pipeline_id = match crate::routes::authored_pipelines::in_scope_by_safe_name(
        pool, principal, headers, suffix,
    )
    .await
    {
        Ok(id) => id,
        Err(rejection) => return Err(ApiRejection(rejection.0).into_response()),
    };
    Ok(RunScope {
        job_name: pipeline_name,
        pipeline_id,
    })
}

/// `POST /api/pipelines/runs/{runId}/cancel` — terminate a running
/// `Dagster` run.
///
/// # Errors
///
/// 404 if `Dagster` reports the run doesn't exist; 409 if it exists but
/// can't be terminated (already finished, ...); 503 on a transport
/// failure.
pub async fn cancel_run(
    State(state): State<AppState>,
    principal: Option<Extension<Principal>>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> Response {
    if let Err(err) = crate::routes::support::require_full_install(&state) {
        return crate::error::ApiRejection(err).into_response();
    }

    // The auth middleware populates `Extension<Principal>` on every
    // `/api/*` request, so this is `Some(_)` for a normal HTTP caller.
    // Tool calls bypass the middleware and pass `None`; the helper
    // then fails closed (Restricted(None) sees nothing) and the route
    // returns the standard 404 — same posture as `trigger` /
    // `pause` / `resume` for the same reason.
    let Some(Extension(principal)) = principal else {
        return ApiRejection(ApiError::unauthorized()).into_response();
    };
    // F2.1 (PR #59 review): scope check before any orchestrator mutation
    // or status query. See `retry_run` for the rationale.
    let scope = match enforce_run_id_pipeline_scope(&state, &principal, &headers, &run_id).await {
        Ok(scope) => scope,
        Err(rejection) => return rejection,
    };
    // The run being cancelled is the SAME run whose real start time is
    // already knowable via `pipeline_run_status` (cheaper than
    // `run_steps`, since only the run's own `startTime` is needed here,
    // not its per-step materializations). A lookup failure or a run
    // Dagster reports as not-yet-started both fall through to `None` —
    // reporting the terminate mutation's own outcome must not be blocked
    // on an unrelated status query.
    let started_at = state
        .dagster
        .pipeline_run_status(&run_id)
        .await
        .ok()
        .flatten()
        .and_then(|info| info.start_time)
        .map(iso_from_unix_seconds);
    match state.dagster.terminate_run(&run_id).await {
        Ok(outcome) => match outcome.failure {
            None => (
                StatusCode::OK,
                ApiJson(run_mutation_body(
                    &run_id,
                    &scope.pipeline_id,
                    "cancelled",
                    started_at.as_deref(),
                )),
            )
                .into_response(),
            // F2.7: `outcome.failure` is a typed `LaunchFailure`. The
            // upstream detail (Dagster's `message` / `errors[].message` /
            // `__typename`) was logged at the dagster crate boundary —
            // see `lakehouse_dagster::DgClient::terminate_run`. The
            // response body is fixed; the body's status comes from the
            // variant.
            Some(failure) => dagster_mutation_failure(failure, MutationKind::Cancel),
        },
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            ApiJson(json!({ "error": upstream_message(err) })),
        )
            .into_response(),
    }
}

/// `DATA-61` (#501 review, round 1 (R4)): why a file load is not re-run from
/// Pipelines. A re-run would execute the run's old config again, skipping
/// everything `POST /api/uploads/{id}/ingest` checks — whether the table name
/// is free, the `DATA-55` refusal of a dropped table, and the claim that marks
/// the upload as loading. The upload's own load makes those checks, so it is
/// the way to load a file again.
const FILE_LOAD_NOT_RERUN: &str = "A file load is not re-run from Pipelines. Load the file again from the \"Uploaded files\" tab of Sources, which checks the table first.";

/// The `409` body of a re-run of a file load: [`FILE_LOAD_NOT_RERUN`], the one
/// sentence, so the route and its tests read the same text (`DATA-61`).
fn file_load_not_rerun() -> Response {
    (
        StatusCode::CONFLICT,
        ApiJson(json!({ "error": FILE_LOAD_NOT_RERUN })),
    )
        .into_response()
}

/// `POST /api/pipelines/runs/{runId}/retry` — re-execute a finished run.
/// An empty body re-runs every step. `{"strategy":"fromFailure"}` re-runs
/// only the steps that failed or never ran, which `Dagster` refuses (409)
/// for a run that did not fail.
///
/// # Errors
///
/// Same as [`cancel_run`], plus 400 for a body that names no known
/// strategy, and `409` with [`FILE_LOAD_NOT_RERUN`] for a run of
/// `file_ingest_job` whatever the strategy — a file load is not re-run from
/// here (`DATA-61`).
pub async fn retry_run(
    State(state): State<AppState>,
    principal: Option<Extension<Principal>>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    body: Bytes,
) -> Response {
    if let Err(err) = crate::routes::support::require_full_install(&state) {
        return crate::error::ApiRejection(err).into_response();
    }

    // The auth middleware populates `Extension<Principal>` on every
    // `/api/*` request; this is `Some(_)` for a normal HTTP caller. Tool
    // calls bypass the middleware and pass `None`; the helper fails
    // closed and the route returns the standard 404. The shape matches
    // `cancel_run` for the same reason.
    let Some(Extension(principal)) = principal else {
        return ApiRejection(ApiError::unauthorized()).into_response();
    };
    // F2.1 (PR #59 review): tenant scope check before any work. The
    // route does not carry a path `id` (cancel/retry are keyed on
    // `runId` alone); the scope has to come from the run's
    // `pipelineName`, which `enforce_run_id_pipeline_scope` looks up
    // via the new `DgClient::pipeline_run_pipeline_name` method.
    // Failing closed here means a run in another tenant's chain
    // cannot be retried by a caller in this one — a run's existence
    // would otherwise be observable through the run-failed/run-
    // finished sensor payloads.
    let scope = match enforce_run_id_pipeline_scope(&state, &principal, &headers, &run_id).await {
        Ok(scope) => scope,
        Err(rejection) => return rejection,
    };
    // DATA-61 (#501 review, round 1 (R4)): a file load is not re-run from
    // Pipelines. Its old config may name a table that is no longer free, and
    // the `DATA-55` refusal and the load claim would all be skipped; the
    // upload's own "Load" makes them. The refusal comes after the scope check
    // (an unknown or out-of-scope run is still 404) and before the body is
    // read or anything is launched.
    if scope.job_name == crate::routes::uploads::FILE_INGEST_JOB {
        return file_load_not_rerun();
    }
    let request = match parse_retry_request(&body) {
        Ok(r) => r,
        Err(err) => {
            return (StatusCode::BAD_REQUEST, ApiJson(json!({ "error": err }))).into_response();
        }
    };
    if let RetryRequest::Selected(keys) = &request
        && let Some(rejection) = reject_unknown_selected_steps(&state, &run_id, keys).await
    {
        return rejection;
    }
    // Two different driver calls: `launch_reexecution` takes one of the
    // two strategies Dagster names, while a selected subset goes through
    // `launch_reexecution_of_steps`, which carries the stepKeys filter as
    // a `launchRunReexecution` argument.
    let launched = match &request {
        RetryRequest::Selected(keys) => {
            let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
            state
                .dagster
                .launch_reexecution_of_steps(&run_id, &key_refs)
                .await
        }
        RetryRequest::All => {
            state
                .dagster
                .launch_reexecution(&run_id, ReexecutionStrategy::AllSteps)
                .await
        }
        RetryRequest::FromFailure => {
            state
                .dagster
                .launch_reexecution(&run_id, ReexecutionStrategy::FromFailure)
                .await
        }
    };
    let outcome = match launched {
        Ok(outcome) => outcome,
        Err(err) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                ApiJson(json!({ "error": upstream_message(err) })),
            )
                .into_response();
        }
    };
    match outcome.failure {
        None => {
            let new_id = outcome.run_id.unwrap_or(run_id);
            // The NEW run's id, just launched: `Dagster` has not populated
            // its `startTime` yet at the instant this handler returns, so
            // `None` is the honest value here — looking up the PARENT
            // run's start time would report the wrong run's timestamp.
            (
                StatusCode::OK,
                ApiJson(run_mutation_body(
                    &new_id,
                    &scope.pipeline_id,
                    "running",
                    None,
                )),
            )
                .into_response()
        }
        // F2.7: `outcome.failure` is a typed `LaunchFailure`; the
        // response body is the FIXED re-execution refusal message.
        // Dagster's own text was logged at the dagster crate boundary.
        Some(failure) => dagster_mutation_failure(failure, MutationKind::Retry),
    }
}

/// Plan 1c (R2, day-1): the `"selected"` strategy names its target steps
/// explicitly, so [`retry_run`] verifies each key actually belongs to the
/// parent run before sending the mutation. Anything outside the run's known
/// keys would silently become a no-op on `Dagster`'s side, hiding a typo
/// from the caller.
async fn reject_unknown_selected_steps(
    state: &AppState,
    run_id: &str,
    keys: &[String],
) -> Option<Response> {
    // PR #57 review (NIT) F1.10: a run that does not exist is distinct from
    // "this run exists but has no step keys yet" — the latter is a real
    // condition (a QUEUED run before the daemon writes its first `stepStats`),
    // the former is a 404. `DgClient::run_steps` collapses both to
    // `Ok(Vec::new())` (its own doc comment: "nothing to show", not "an
    // error"), so the only honest way to distinguish is a precondition lookup.
    // `pipeline_run_status` reports a missing run as `Ok(None)`, so the check
    // costs one round trip on the Selected path only.
    match state.dagster.pipeline_run_status(run_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return Some(
                (
                    StatusCode::NOT_FOUND,
                    ApiJson(json!({ "error": format!("run {run_id} not found") })),
                )
                    .into_response(),
            );
        }
        Err(err) => {
            return Some(
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    ApiJson(json!({ "error": upstream_message(err) })),
                )
                    .into_response(),
            );
        }
    }
    let known: std::collections::HashSet<String> = match state.dagster.run_steps(run_id).await {
        Ok(steps) => steps.iter().map(|s| s.step_key.clone()).collect(),
        Err(err) => {
            return Some(
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    ApiJson(json!({ "error": upstream_message(err) })),
                )
                    .into_response(),
            );
        }
    };
    // The 400 names the FIRST unknown key (not all of them — that would let a
    // typo at index 0 mask a different one at index 1), never the caller's own
    // list back.
    if let Some(unknown) = keys.iter().find(|k| !known.contains(k.as_str())) {
        return Some(
            (
                StatusCode::BAD_REQUEST,
                ApiJson(json!({
                    "error": format!("stepKey \"{unknown}\" is not a step of run {run_id}")
                })),
            )
                .into_response(),
        );
    }
    None
}

/// What a retry body asks the route to re-execute. Separate from
/// [`ReexecutionStrategy`], which only models the two strategies Dagster
/// itself names: a `Selected` request carries step keys and becomes a
/// `launchRunReexecution` with a `stepKeys` filter, never a strategy
/// value. Parsed here, at the route boundary, so the driver's enum stays
/// closed and its strategy mapping cannot silently degrade a subset
/// request into `ALL_STEPS`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RetryRequest {
    /// Every step of the parent run.
    All,
    /// Only the steps that failed or did not run.
    FromFailure,
    /// Only the named steps of the parent run.
    Selected(Vec<String>),
}

/// The retry request a body asks for; `Err` for a body that is not
/// empty and names no known strategy.
fn parse_retry_request(body: &[u8]) -> Result<RetryRequest, String> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(RetryRequest::All);
    }
    let value: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(err) => return Err(format!("invalid retry body: {err}")),
    };
    match value.get("strategy").and_then(Value::as_str) {
        None | Some("allSteps") => Ok(RetryRequest::All),
        Some("fromFailure") => Ok(RetryRequest::FromFailure),
        Some("selected") => {
            // Plan 1c (R2, day-1): the "selected" strategy is the only
            // way to re-run a subset of steps; the body MUST carry a
            // non-empty `stepKeys` array, otherwise `Dagster` itself
            // rejects the mutation with a confusing server error.
            // The route layer adds the second half of validation —
            // verifying each key actually exists in the parent run —
            // AFTER this parser has run.
            let Some(arr) = value.get("stepKeys").and_then(Value::as_array) else {
                return Err("strategy \"selected\" requires a non-empty stepKeys array".to_owned());
            };
            if arr.is_empty() {
                return Err("strategy \"selected\" requires a non-empty stepKeys array".to_owned());
            }
            let mut keys = Vec::with_capacity(arr.len());
            for entry in arr {
                let Some(s) = entry.as_str() else {
                    return Err("stepKeys entries must be strings".to_owned());
                };
                keys.push(s.to_owned());
            }
            Ok(RetryRequest::Selected(keys))
        }
        Some(other) => Err(format!(
            "strategy must be one of \"allSteps\", \"fromFailure\", \"selected\" (got \"{other}\")"
        )),
    }
}

/// A minimal `PipelineRun` body for [`cancel_run`]/[`retry_run`]. `Dagster`
/// terminate/reexecute mutations only ever return a `runId` on success, not
/// the owning job name or run stats; `pipeline_id` comes from
/// [`enforce_run_id_pipeline_scope`] (already run at the top of both
/// handlers), so `pipelineId` is always the real `pl-...` or native job id
/// without an extra round trip (`BLD-26`, `LH-BLD-15-03`).
fn run_mutation_body(
    run_id: &str,
    pipeline_id: &str,
    status: &str,
    started_at: Option<&str>,
) -> Value {
    json!({
        "id": run_id,
        "pipelineId": pipeline_id,
        "status": status,
        // A timestamp the backend did not observe is a fabricated
        // measurement (WS4 item G1): `started_at` is `None` unless the
        // caller actually looked up the run's real start time, and the
        // field stays `null` rather than being defaulted to `now()`.
        "startedAt": started_at,
        // Same as run_to_json: see the note there.
        "processed": Value::Null,
        "accepted": Value::Null,
        "rejected": Value::Null,
        "retried": Value::Null,
        // A cancelled or retried run has consumed real compute (finding J4);
        // reporting its cost as 0 would understate it, so it stays unmeasured.
        "costUnits": Value::Null,
    })
}

/// A `Dagster`-side typed failure (`RunNotFoundError`, ...) reported via
/// `Ok(LaunchOutcome { failure: Some(..), .. })` rather than `Err` —
/// see `DgClient::terminate_run`/`launch_reexecution`'s doc comments.
/// Maps to 404 when the [`LaunchFailure::NotFound`] variant indicates
/// the run wasn't found, 409 (semantically invalid but not "missing")
/// otherwise.
///
/// F2.7: the response body's `error` is one of TWO FIXED strings —
/// `"orchestrator refused the mutation"` (cancel) or `"orchestrator
/// refused the re-execution"` (retry) — depending on `kind`. Dagster's
/// own `message` text was previously embedded here (the `Ok(outcome) =>
/// dagster_mutation_failure(outcome.error)` arms at line 3540 / 3699
/// did `unwrap_or_else(|| "Dagster mutation failed".into())` then
/// substring-matched `"NotFound"` — both arms put upstream content into
/// the body). Now the dagster-side `LaunchFailure` is the only signal
/// the route uses, and the body is fixed.
fn dagster_mutation_failure(
    failure: lakehouse_dagster::LaunchFailure,
    kind: MutationKind,
) -> Response {
    let (status, body) = match failure {
        lakehouse_dagster::LaunchFailure::NotFound => (
            StatusCode::NOT_FOUND,
            match kind {
                MutationKind::Cancel => "orchestrator refused the mutation",
                MutationKind::Retry => "orchestrator refused the re-execution",
            },
        ),
        lakehouse_dagster::LaunchFailure::Refused => (
            StatusCode::CONFLICT,
            match kind {
                MutationKind::Cancel => "orchestrator refused the mutation",
                MutationKind::Retry => "orchestrator refused the re-execution",
            },
        ),
    };
    (status, ApiJson(json!({ "error": body }))).into_response()
}

/// Distinguishes the two route-layer callers of
/// [`dagster_mutation_failure`] so the fixed, classified body can pick the
/// most accurate of the two fixed verbs (F2.7 — there is no upstream text
/// to match against). Both bodies are still classified text, no
/// orchestrator detail.
///
/// `Copy` because it is a fieldless tag: deriving it (rather than taking
/// `&MutationKind` in [`dagster_mutation_failure`]) satisfies
/// `clippy::needless_pass_by_value` without changing any call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MutationKind {
    Cancel,
    Retry,
}

/// Body for `PUT /api/pipelines/{id}/tenant`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssignTenantBody {
    tenant_id: Uuid,
}

/// `PUT /api/pipelines/{id}/tenant` — assign (or reassign) an authored
/// pipeline to a tenant. Same shape and rationale as `routes::connectors::
/// assign_connector_tenant`: `0042_tenant_
/// provisioning.sql` adds `tenant_id` to `pipeline_definition` with no
/// backfill at all, so every authored pipeline starts invisible to `GET
/// /api/pipelines`'s tenant-scoped read until assigned here.
///
/// Only ever targets a `pipeline_definition` row (a `pl-`-prefixed,
/// Postgres-authored id) — a `Dagster`-backed pipeline id has no
/// `tenant_id` column anywhere in this schema (see `routes::pipelines::
/// list`'s own doc comment on the un-tenanted `Dagster`-job half), so it
/// 404s here the same as any other unknown id, via `assign_tenant`'s
/// `rows_affected() == 0` check — never a fabricated success for a job
/// this route cannot actually scope.
///
/// # Errors
///
/// 404 if either the pipeline id or the tenant id does not exist — the
/// same status for both, matching `tenant_scope::resolve`'s no-existence-
/// leak rule. 400 for a malformed body. 503 if no pool is configured; 500
/// on any other database failure.
pub async fn assign_pipeline_tenant(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    crate::routes::support::require_full_install(&state)?;

    let AssignTenantBody { tenant_id } = parse_body(&body)?;
    let db_pool = pool(&state)?;
    if !lakehouse_store::identity::tenant_exists(db_pool, tenant_id).await? {
        return Err(ApiError::NotFound("tenant not found".to_owned()).into());
    }
    pipelines::assign_tenant(db_pool, &id, tenant_id)
        .await
        .map_err(|err| match err {
            lakehouse_store::StoreError::NotFound => {
                ApiError::NotFound(format!("Pipeline {id} not found"))
            }
            other => other.into(),
        })?;
    Ok(StatusCode::NO_CONTENT)
}

/// Body for `PUT /api/pipelines/{id}/run-as`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssignRunAsBody {
    /// The `app_user` the pipeline will read as.
    user_id: Uuid,
}

/// BLD-1 / D2: assign the user an authored pipeline reads as.
///
/// Without this route, migration `0076`'s backfill is the only thing that
/// ever sets `run_as`, so every pipeline created before the migration —
/// and every pipeline a service identity created — would sit at `NULL`
/// and, under D2, never run. This is the administrative way out.
///
/// # Why the author must be inside the pipeline's own tenant
///
/// A pipeline's reads are governed as its author, so an author outside
/// the pipeline's tenant would let the row read across a scope boundary
/// the pipeline itself may not cross. The membership is read from
/// `app_user_tenant` — the same row the author's own session resolves its
/// tenants from — so the two can never disagree.
///
/// A pipeline with no tenant yet has no tenant to check membership
/// against, so it is refused rather than waved through: assign it a
/// tenant through `PUT /api/pipelines/{id}/tenant` first.
///
/// # Errors
///
/// 404 if the pipeline id or the user id does not exist — the same status
/// for both, matching `assign_pipeline_tenant`'s no-existence-leak rule.
/// 409 if the pipeline has no tenant yet. 400 for a malformed body. 503 if
/// no pool is configured; 500 on any other database failure.
pub async fn assign_pipeline_run_as(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    crate::routes::support::require_full_install(&state)?;

    let AssignRunAsBody { user_id } = parse_body(&body)?;
    let db_pool = pool(&state)?;
    if !lakehouse_store::identity::user_exists(db_pool, user_id).await? {
        return Err(ApiError::NotFound("user not found".to_owned()).into());
    }
    // The pipeline must be readable as its own tenant's member, so load it
    // first: a missing pipeline answers 404 before the tenant question is
    // even asked, and a `Dagster` job id (no such row) takes the same path.
    let pipeline = pipelines::get_pipeline(db_pool, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Pipeline {id} not found")))?;
    let Some(tenant_id) = pipeline.tenant_id else {
        return Err(ApiError::Conflict(
            "this pipeline has no tenant yet, so there is no way to check who may \
             read as it; assign it a tenant first"
                .to_owned(),
        )
        .into());
    };
    if !lakehouse_store::identity::user_in_tenant(db_pool, user_id, tenant_id).await? {
        return Err(ApiError::Unprocessable(
            "that user is not a member of this pipeline's tenant".to_owned(),
        )
        .into());
    }
    pipelines::assign_run_as(db_pool, &id, user_id)
        .await
        .map_err(|err| match err {
            lakehouse_store::StoreError::NotFound => {
                ApiError::NotFound(format!("Pipeline {id} not found"))
            }
            other => other.into(),
        })?;
    // Assigning the author changes who every future run reads as, so it is
    // audited like any other pipeline write rather than silently applied.
    record_pipeline_audit(
        &state,
        &principal,
        "pipeline.run_as.assign",
        &id,
        json!({ "userId": user_id }),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod dagster_half_tenant_gate {
    //! The `Dagster`-job half of
    //! `GET /api/pipelines` is a shared, un-tenanted surface and is gated by
    //! the same rule as the shared catalog.
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;

    use axum::Extension;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use lakehouse_auth::{PermissionSet, Principal, PrincipalId};
    use serde_json::Value;
    use uuid::Uuid;

    use super::list;
    use crate::config::Config;
    use crate::state::AppState;

    fn database_url_for(pool: &lakehouse_store::PgPool) -> String {
        let options = pool.connect_options();
        format!(
            "postgres://{}:postgres@{}:{}/{}",
            options.get_username(),
            options.get_host(),
            options.get_port(),
            options
                .get_database()
                .expect("#[sqlx::test] always targets a named database"),
        )
    }

    /// `DAGSTER_URL` deliberately points at a port nothing listens on: if the
    /// refusal ever stopped short-circuiting, the route would try to reach
    /// `Dagster` and this test would fail on the attempt rather than pass by
    /// accident.
    fn state_for(pool: &lakehouse_store::PgPool) -> AppState {
        let mut env = HashMap::new();
        env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
        // BLD-1 part 1 / D4: a bronze input is compiled through the catalog
        // database, so a state that builds bronze pipelines names it the way
        // compose does (`ICEBERG_QUERY_DB`).
        env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
        env.insert(
            "DAGSTER_URL".to_owned(),
            "http://127.0.0.1:1/graphql".to_owned(),
        );
        let config = Config::from_map(&env).expect("a valid test Config");
        AppState::new(config)
    }

    fn analyst() -> Principal {
        Principal {
            id: PrincipalId::User(Uuid::nil()),
            tenant_ids: vec![Uuid::from_u128(1)],
            display_name: "Analyst".to_owned(),
            permissions: PermissionSet::parse("pipeline:read"),
            provider: "local".to_owned(),
            must_change_password: false,
            role_names: vec!["Analyst".to_owned()],
        }
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn the_dagster_half_is_refused_and_says_so_when_no_owning_tenant_is_named(
        pool: lakehouse_store::PgPool,
    ) {
        // `0002_seed_identity.sql` seeds four tenants and `CATALOG_TENANT_ID`
        // is unset, so the shared surfaces are refused for a principal
        // without the unrestricted grant.
        let response = list(
            State(state_for(&pool)),
            Some(Extension(analyst())),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("collect body");
        let v: Value = serde_json::from_slice(&body).expect("valid JSON");
        assert_eq!(
            v["dagsterJobs"]["supported"], false,
            "a refused shared surface must say so, not return a shorter list that looks complete"
        );
        assert!(
            v["dagsterJobs"]["reason"]
                .as_str()
                .expect("a reason string")
                .contains("CATALOG_TENANT_ID"),
            "the reason must name the setting an operator sets to open it back up"
        );
        assert!(
            v["pipelines"]
                .as_array()
                .expect("pipelines array")
                .is_empty(),
            "no Dagster job may appear, and this database has no authored pipeline rows"
        );
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;

    use lakehouse_auth::{PermissionSet, PrincipalId};
    use lakehouse_dagster::{DgSchedule, DgScheduleState};
    use uuid::Uuid;

    use super::*;
    use crate::config::Config;

    /// A logged-in human principal — mirrors `routes::query`/
    /// `routes::agents`/`routes::connectors`'s own test fixture of the
    /// same name.
    pub(super) const SEED_USER: &str = "33333333-3333-4333-8333-000000000001";

    pub(super) fn fixture_user_principal() -> Principal {
        Principal {
            id: PrincipalId::User(Uuid::parse_str(SEED_USER).unwrap()),
            tenant_ids: Vec::new(),
            display_name: "Rina Wijaya".to_owned(),
            permissions: PermissionSet::parse("pipeline:write"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    /// `0002_seed_identity.sql`'s first tenant, present in every
    /// `#[sqlx::test]` database (the full migrations directory runs).
    pub(super) const SEED_TENANT: &str = "11111111-1111-4111-8111-000000000001";

    /// [`fixture_user_principal`], as a member of [`SEED_TENANT`] — what
    /// `create` needs: a pipeline is always created inside its author's
    /// tenant.
    pub(super) fn fixture_member_principal() -> Principal {
        Principal {
            tenant_ids: vec![SEED_TENANT.parse().unwrap()],
            ..fixture_user_principal()
        }
    }

    /// A service-token principal — `PrincipalId::Service`.
    fn fixture_service_principal() -> Principal {
        Principal {
            id: PrincipalId::Service(Uuid::from_u128(2)),
            tenant_ids: Vec::new(),
            display_name: "dagster-orchestrator".to_owned(),
            permissions: PermissionSet::parse("pipeline:write"),
            provider: "service".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    /// The seeded `fajar@meridian.example` with NO tenant: a real `app_user`
    /// (the `run_as` key) whose role is `*:*` in the DATABASE — which is what
    /// the save-time gate reads (it runs as the author, not as the caller).
    ///
    /// BLD-1 part 1 review R1-B8: a fixture that creates a pipeline with NO
    /// tenant needs this author — a restricted one is refused by D9's gate,
    /// which reads a tenantless pipeline as reaching nothing.
    pub(super) fn fixture_admin_no_tenant_principal() -> Principal {
        Principal {
            id: PrincipalId::User(Uuid::parse_str("33333333-3333-4333-8333-000000000006").unwrap()),
            permissions: PermissionSet::parse("*:*"),
            ..fixture_user_principal()
        }
    }

    /// F2.1 (PR #59 review): a `*:*` Platform-Admin fixture. Used by
    /// in-file tests whose target set hits a `pl-` route via a real
    /// Postgres-backed state but is created with `tenant_id = None`
    /// (the default), which a restricted principal would 404 at the
    /// new `in_scope` check.
    pub(super) fn fixture_unrestricted_principal() -> Principal {
        Principal {
            id: PrincipalId::User(Uuid::from_u128(1)),
            tenant_ids: Vec::new(),
            display_name: "platform-admin".to_owned(),
            permissions: PermissionSet::parse("*:*"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    fn state_without_pool() -> AppState {
        let mut env = HashMap::new();
        env.insert("DATABASE_URL".to_owned(), "not a postgres url".to_owned());
        let config = Config::from_map(&env).expect("a valid test Config");
        AppState::new(config)
    }

    fn principal_with_tenants(tenant_ids: &[Uuid]) -> Principal {
        Principal {
            tenant_ids: tenant_ids.to_vec(),
            ..fixture_user_principal()
        }
    }

    fn headers_with_x_tenant(tenant_id: Uuid) -> axum::http::HeaderMap {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-tenant",
            tenant_id
                .to_string()
                .parse()
                .expect("uuid renders as a valid header value"),
        );
        headers
    }

    async fn response_json(resp: Response) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    // ── `GET /api/pipelines` tenant scoping ─────────────────────────────

    /// A restricted principal that belongs to zero tenants gets no
    /// authored pipeline and an explicit `dagsterJobs` refusal — never
    /// `403`/`404`, never every tenant's rows, and never a bare empty list
    /// that reads as complete. `state_without_pool()` (no store, no
    /// reachable `Dagster`) proves neither is queried: reaching either
    /// would fail with a 503, not 200. This test previously asserted a bare
    /// `{"pipelines": []}` returned before the `Dagster`-job gate ran,
    /// which is the short-circuit that also hid the job list from a
    /// `"*:*"` operator (see the next test).
    #[tokio::test]
    async fn list_with_a_tenantless_restricted_principal_refuses_dagster_jobs_without_querying_anything()
     {
        let state = state_without_pool();
        let principal = principal_with_tenants(&[]);
        let resp = list(
            State(state),
            Some(Extension(principal)),
            axum::http::HeaderMap::new(),
        )
        .await;
        let (status, body) = response_json(resp).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["pipelines"], json!([]));
        assert_eq!(body["dagsterJobs"]["supported"], json!(false));
    }

    /// A `"*:*"` principal with no tenant membership is never refused the
    /// `Dagster`-job half (`catalog_tenant_refusal`), so the route must go
    /// on to query `Dagster`. With no reachable `Dagster` that surfaces as
    /// the route's 503, which is the proof it was queried: the old
    /// short-circuit answered 200 with an empty list instead.
    #[tokio::test]
    async fn list_with_a_tenantless_unrestricted_principal_still_queries_dagster() {
        // A `Dagster` URL on a closed local port, never the config default:
        // the default names a real host port, and a unit test must not dial
        // whatever happens to listen there.
        let mut env = HashMap::new();
        env.insert("DATABASE_URL".to_owned(), "not a postgres url".to_owned());
        env.insert(
            "DAGSTER_URL".to_owned(),
            "http://127.0.0.1:1/graphql".to_owned(),
        );
        let state = AppState::new(Config::from_map(&env).expect("a valid test Config"));
        let principal = Principal {
            permissions: PermissionSet::parse("*:*"),
            ..principal_with_tenants(&[])
        };
        let resp = list(
            State(state),
            Some(Extension(principal)),
            axum::http::HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// No `Extension<Principal>` at all (the internal, non-HTTP call path
    /// `routes::ai::tools::pipelines` used to take before this task) is
    /// refused with 401, not a panic or an unscoped read.
    #[tokio::test]
    async fn list_with_no_principal_extension_is_unauthorized() {
        let state = state_without_pool();
        let resp = list(State(state), None, axum::http::HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// `X-Tenant` naming a tenant the principal does not belong to is a
    /// 404 (via `tenant_scope::resolve`'s own contract), propagated
    /// through this route rather than swallowed or defaulted to unscoped.
    #[tokio::test]
    async fn list_with_a_foreign_x_tenant_header_is_not_found() {
        let state = state_without_pool();
        let principal = principal_with_tenants(&[Uuid::from_u128(1)]);
        let headers = headers_with_x_tenant(Uuid::from_u128(2)); // not a member
        let resp = list(State(state), Some(Extension(principal)), headers).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// BLD-3 / D4: `POST /api/pipelines` refuses a `bronze` target with the
    /// message `PUT`, the restore route and the orchestrator's own op all
    /// use. Checked against `state_without_pool()` on purpose: the guard
    /// is on the parsed body, so it must refuse before any store,
    /// orchestrator or tenant lookup decides anything. The assistant's
    /// `create_pipeline` tool calls this same handler, so the assistant
    /// gets the refusal too even if its own schema enum is bypassed.
    #[tokio::test]
    async fn create_with_a_bronze_target_is_refused() {
        let body = Bytes::from_static(
            br#"{"name":"pl-bronze-target","kind":"batch","sourceZone":"silver","sourceTable":"s","targetZone":"bronze","targetTable":"t","schedule":"manual","transforms":[]}"#,
        );
        let err = create(
            State(state_without_pool()),
            Extension(fixture_user_principal()),
            HeaderMap::new(),
            body,
        )
        .await
        .expect_err("a bronze target must be refused");
        assert_eq!(err.0.status(), 400);
        assert_eq!(
            err.0.to_string(),
            crate::routes::authored_pipelines::BRONZE_TARGET_REFUSED
        );
    }

    /// BLD-21: `POST /api/pipelines` refuses an output table name the
    /// compiler would refuse on an input or a step, with the shared message.
    /// `state_without_pool()` proves the guard runs before any store,
    /// orchestrator or tenant lookup decides anything. The assistant's
    /// `create_pipeline` tool calls this same handler, so it is refused too.
    #[tokio::test]
    async fn create_with_an_invalid_target_table_is_refused_before_the_store() {
        let body = Bytes::from_static(
            br#"{"name":"pl-bad-target-table","kind":"batch","sourceZone":"silver","sourceTable":"s","targetZone":"gold","targetTable":"a; DROP TABLE b","schedule":"manual","transforms":[]}"#,
        );
        let err = create(
            State(state_without_pool()),
            Extension(fixture_user_principal()),
            HeaderMap::new(),
            body,
        )
        .await
        .expect_err("an invalid target table must be refused");
        assert_eq!(err.0.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            err.0.to_string(),
            crate::routes::authored_pipelines::TARGET_TABLE_REFUSED
        );
    }

    /// BLD-21 positive control: a valid `targetTable` passes the new guard
    /// and reaches the store, which without a pool answers 503. Without this
    /// test a guard that refused every name would still make the negative
    /// test green. The closed local port keeps the unit test off any real
    /// `Dagster` host.
    #[tokio::test]
    async fn create_with_a_valid_target_table_passes_the_guard_and_reaches_the_store() {
        let mut env = HashMap::new();
        env.insert("DATABASE_URL".to_owned(), "not a postgres url".to_owned());
        env.insert(
            "DAGSTER_URL".to_owned(),
            "http://127.0.0.1:1/graphql".to_owned(),
        );
        let state = AppState::new(Config::from_map(&env).expect("a valid test Config"));
        let body = Bytes::from_static(
            br#"{"name":"pl-good-target-table","kind":"batch","sourceZone":"silver","sourceTable":"s","targetZone":"gold","targetTable":"orders_clean","schedule":"manual","transforms":[]}"#,
        );
        let err = create(
            State(state),
            Extension(fixture_user_principal()),
            HeaderMap::new(),
            body,
        )
        .await
        .expect_err("no pool configured: the store answers 503");
        assert_eq!(err.0.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// BLD-21: `generate` derives its fallback target table from this name,
    /// so a leading digit, a reserved `__` prefix, four very long words or
    /// an empty result must all still yield a name the compiler accepts —
    /// with room for the `_out` suffix.
    #[test]
    fn derive_pipeline_name_always_yields_a_name_the_compiler_accepts() {
        for text in [
            "2026 sales report build",
            "a_very_long_word another_very_long_word third_very_long_word fourth_very_long_word",
            "__internal secret data",
            "!!!",
            "orders by country",
        ] {
            let name = derive_pipeline_name(text);
            assert!(
                crate::pipeline_compile::valid_name(&name),
                "{text:?} derived {name:?}, which the compiler would refuse"
            );
            assert!(
                crate::pipeline_compile::valid_name(&format!("{name}_out")),
                "{text:?} derived a fallback target table {name:?}_out that is too long"
            );
        }
    }

    /// WS5 item D4, failing-test-first: `pipeline_audit_event` did not
    /// exist before this task; referencing it below failed to compile
    /// with `cannot find function pipeline_audit_event in this scope`
    /// (confirmed by checking out the pre-fix file and running this test
    /// before adding the helper).
    #[test]
    fn pipeline_audit_event_pairs_with_pipeline_resource_kind() {
        let principal = fixture_user_principal();
        let event = pipeline_audit_event(&principal, "pipeline.trigger", "job-1", Value::Null);
        assert_eq!(event.principal_kind.as_deref(), Some("user"));
        assert_eq!(
            event.principal_id.as_deref(),
            Some(principal.id.uuid().to_string().as_str())
        );
        assert_eq!(event.resource_kind.as_deref(), Some("pipeline"));
        assert_eq!(event.resource_id.as_deref(), Some("job-1"));
        assert_eq!(event.action, "pipeline.trigger");
        assert_eq!(event.outcome, "executed");
    }

    /// A service identity's pipeline action must record `principal_kind:
    /// "service"`, never `"user"`.
    #[test]
    fn pipeline_audit_event_records_a_service_identity_as_service_not_user() {
        let principal = fixture_service_principal();
        let event = pipeline_audit_event(&principal, "pipeline.pause", "job-1", Value::Null);
        assert_eq!(event.principal_kind.as_deref(), Some("service"));
    }

    fn run(job_name: &str, status: &str, start: Option<f64>, end: Option<f64>) -> DgRun {
        DgRun {
            run_id: "r".to_owned(),
            job_name: job_name.to_owned(),
            status: status.to_owned(),
            start_time: start,
            end_time: end,
            creation_time: None,
            parent_run_id: None,
            root_run_id: None,
            tags: Vec::new(),
        }
    }

    #[test]
    fn a_runs_trigger_comes_from_the_tags_dagster_writes() {
        let tag = |key: &str, value: &str| lakehouse_dagster::DgTag {
            key: key.to_owned(),
            value: value.to_owned(),
        };
        let mut r = run("j", "SUCCESS", Some(1.0), Some(2.0));
        assert_eq!(run_trigger(&r)["kind"], "manual");

        r.parent_run_id = Some("r0".to_owned());
        assert_eq!(run_trigger(&r)["kind"], "retry");

        r.tags = vec![tag("dagster/schedule_name", "gold_export_schedule")];
        let v = run_trigger(&r);
        assert_eq!(v["kind"], "schedule");
        assert_eq!(v["name"], "gold_export_schedule");

        r.tags = vec![tag("dagster/sensor_name", "on_bronze")];
        assert_eq!(run_trigger(&r)["kind"], "sensor");
        assert_eq!(run_trigger(&r)["name"], "on_bronze");

        // BLD-24 D4a/D4b: consolidated sensors (`authored_lag_sensor`,
        // `authored_dependency_sensor`, `authored_chain_sensor`) attach
        // `lakehouse/trigger = "lag" | "dependency" | "chain"` and map to the
        // exact same trigger shape as legacy `authored__<id>_{lag,after,chain}`
        // sensor names.
        for (sensor_const, trigger_name, legacy_name) in [
            (
                authored_pipelines::AUTHORED_LAG_SENSOR_NAME,
                "lag",
                "authored__pl_orders_1_lag",
            ),
            (
                authored_pipelines::AUTHORED_DEPENDENCY_SENSOR_NAME,
                "dependency",
                "authored__pl_orders_1_after",
            ),
            (
                authored_pipelines::AUTHORED_CHAIN_SENSOR_NAME,
                "chain",
                "authored__pl_orders_1_chain",
            ),
        ] {
            r.tags = vec![
                tag("dagster/sensor_name", sensor_const),
                tag("lakehouse/trigger", trigger_name),
            ];
            let with_tag = run_trigger(&r);
            assert_eq!(with_tag["kind"], "sensor");
            assert_eq!(with_tag["name"], trigger_name);

            r.tags = vec![tag("dagster/sensor_name", sensor_const)];
            assert_eq!(run_trigger(&r), with_tag);

            r.tags = vec![tag("dagster/sensor_name", legacy_name)];
            assert_eq!(run_trigger(&r), with_tag);
        }
    }

    #[test]
    fn a_retry_body_names_its_strategy_or_is_refused() {
        assert_eq!(parse_retry_request(b""), Ok(RetryRequest::All));
        assert_eq!(parse_retry_request(b"  "), Ok(RetryRequest::All));
        assert_eq!(parse_retry_request(b"{}"), Ok(RetryRequest::All));
        assert_eq!(
            parse_retry_request(br#"{"strategy":"fromFailure"}"#),
            Ok(RetryRequest::FromFailure)
        );
        assert!(parse_retry_request(br#"{"strategy":"someSteps"}"#).is_err());
        assert!(parse_retry_request(b"not json").is_err());
    }

    /// Plan 1c (R2, day-1): the `selected` strategy accepts a
    /// `stepKeys` array and refuses an empty one — `Dagster` itself
    /// rejects an empty list at submit time, so the route catches it
    /// first and returns 400 with a clear message.
    #[test]
    fn a_selected_retry_body_lists_its_steps() {
        assert_eq!(
            parse_retry_request(br#"{"strategy":"selected","stepKeys":["extract","transform"]}"#),
            Ok(RetryRequest::Selected(vec![
                "extract".to_owned(),
                "transform".to_owned()
            ]))
        );
        assert!(
            parse_retry_request(br#"{"strategy":"selected"}"#).is_err(),
            "selected without stepKeys must fail"
        );
        assert!(
            parse_retry_request(br#"{"strategy":"selected","stepKeys":[]}"#).is_err(),
            "an empty stepKeys array must fail"
        );
        assert!(
            parse_retry_request(br#"{"strategy":"selected","stepKeys":["ok",123]}"#).is_err(),
            "non-string stepKeys must fail"
        );
    }

    #[test]
    fn run_to_json_emits_null_for_untracked_counters() {
        let v = run_to_json(&run("j", "SUCCESS", Some(1.0), Some(61.0)), "p1", None);

        // Dagster's run record carries no row counts. Emitting 0 would read as
        // "this run processed nothing", which is a different claim from "we
        // did not measure it". `costUnits` used to carry the run's duration
        // under a currency-sounding name; `durationSeconds` replaced it, so
        // `costUnits` is now null too — never a fabricated cost.
        for key in ["processed", "accepted", "rejected", "retried", "costUnits"] {
            assert!(v[key].is_null(), "{key} must be null, got {}", v[key]);
        }
        // durationSeconds IS derived from the run's own start/end time, so
        // it stays real. `overDuration` is `null` when no duration SLA is
        // configured (None here) — a never-SLA'd run is not "within SLA",
        // it is "SLA unknown".
        assert!(!v["durationSeconds"].is_null());
        assert!(v["overDuration"].is_null());
    }

    #[test]
    fn run_mutation_body_emits_null_for_unmeasured_fields() {
        let v = run_mutation_body("r1", "pl-orders-abc", "cancelled", None);

        assert_eq!(v["pipelineId"], "pl-orders-abc");
        for key in ["processed", "accepted", "rejected", "retried", "costUnits"] {
            assert!(v[key].is_null(), "{key} must be null, got {}", v[key]);
        }
    }

    #[test]
    fn run_mutation_body_reports_a_real_started_at_when_known_and_null_otherwise() {
        let v = run_mutation_body("r1", "refresh_lakehouse", "cancelled", None);
        assert_eq!(v["pipelineId"], "refresh_lakehouse");
        assert!(
            v["startedAt"].is_null(),
            "no real start time was supplied; must not fabricate now()"
        );

        let v2 = run_mutation_body(
            "r1",
            "refresh_lakehouse",
            "running",
            Some("2026-01-01T00:00:00.000Z"),
        );
        assert_eq!(v2["pipelineId"], "refresh_lakehouse");
        assert_eq!(v2["startedAt"], "2026-01-01T00:00:00.000Z");
    }

    #[test]
    fn last_run_for_picks_latest_start_time_for_the_job() {
        let runs = vec![
            run("a", "SUCCESS", Some(1.0), None),
            run("a", "FAILURE", Some(5.0), None),
            run("b", "SUCCESS", Some(9.0), None),
        ];
        let last = last_run_for(&runs, "a").unwrap();
        assert_eq!(last.status, "FAILURE");
    }

    #[test]
    fn last_run_for_none_when_job_absent() {
        let runs = vec![run("a", "SUCCESS", Some(1.0), None)];
        assert!(last_run_for(&runs, "missing").is_none());
    }

    #[test]
    fn last_run_for_keeps_first_row_on_tie() {
        // `>` is strict in the TS reduction, so an equal startTime does not
        // replace the first-seen row.
        let runs = vec![
            run("a", "SUCCESS", Some(5.0), None),
            run("a", "FAILURE", Some(5.0), None),
        ];
        let last = last_run_for(&runs, "a").unwrap();
        assert_eq!(last.status, "SUCCESS");
    }

    #[test]
    fn dagster_pipeline_rows_never_invent_freshness_sla_or_lineage() {
        let never_run = DgJob {
            name: "bronze_maintenance_job".to_owned(),
            schedules: vec![],
        };
        let ran_job = DgJob {
            name: "silver_orders".to_owned(),
            schedules: vec![],
        };
        let last = run("silver_orders", "SUCCESS", Some(100.0), Some(160.0));

        // Plan 1f: with no SLA configured and no clock the row reports
        // `slaOk: null` and `late: null` — the same honest-null posture
        // every other measured-but-unknown field on this row takes.
        let never_run_row = dagster_pipeline_row(&never_run, None, None, None, None);
        let ran_row = dagster_pipeline_row(&ran_job, Some(&last), Some(100.0), None, None);

        for row in [&never_run_row, &ran_row] {
            assert!(row["freshnessLagSeconds"].is_null());
            assert!(row["slaOk"].is_null());
            assert!(row["late"].is_null());
            assert!(row["source"].is_null());
            assert!(row["target"].is_null());
        }
        assert!(
            never_run_row["lastRunAt"].is_null(),
            "a job with no run must not report a lastRunAt"
        );
        assert!(
            ran_row["lastRunAt"].is_string(),
            "a job with a real run keeps its real start time"
        );
    }

    #[test]
    fn schedule_mutation_body_reports_unknowns_as_null() {
        let job = DgJob {
            name: "j".to_owned(),
            schedules: vec![],
        };
        let body = schedule_mutation_body(&job, true);
        for key in [
            "source",
            "target",
            "slaOk",
            "freshnessLagSeconds",
            "lastRunAt",
            "nextRunAt",
        ] {
            assert!(body[key].is_null(), "{key} must be null, got {}", body[key]);
        }
    }

    /// WS4 item G2 — `nextRunAt` is a real, computed value for a job with a
    /// real cron schedule, and `null` (never a guess) for a manual job or
    /// one whose only schedule's cron `next_run::next_run_at` cannot parse.
    #[test]
    fn next_run_at_json_is_real_for_a_cron_schedule_and_null_otherwise() {
        let scheduled = DgJob {
            name: "j".to_owned(),
            schedules: vec![DgSchedule {
                name: "s1".to_owned(),
                cron_schedule: "0 3 * * *".to_owned(),
                schedule_state: DgScheduleState {
                    status: "RUNNING".to_owned(),
                },
            }],
        };
        let manual = DgJob {
            name: "m".to_owned(),
            schedules: vec![],
        };
        let malformed = DgJob {
            name: "b".to_owned(),
            schedules: vec![DgSchedule {
                name: "s2".to_owned(),
                cron_schedule: "not a cron".to_owned(),
                schedule_state: DgScheduleState {
                    status: "RUNNING".to_owned(),
                },
            }],
        };

        assert!(
            next_run_at_json(&scheduled).is_string(),
            "a real cron schedule must produce a real nextRunAt"
        );
        assert!(
            next_run_at_json(&manual).is_null(),
            "a job with no schedule must report nextRunAt: null"
        );
        assert!(
            next_run_at_json(&malformed).is_null(),
            "an unparseable cron must report nextRunAt: null, never a guess"
        );
    }

    /// `BLD-25` (QA `LH-BLD-15-02`): `authored_pipeline_row` computes
    /// `nextRunAt` from the cron expression whenever the authored pipeline is
    /// `ready`, not paused, not target-lag driven, and has a valid 5-field cron
    /// schedule; it reports `null` for `draft`, `paused`, manual, malformed, or
    /// target-lag pipelines.
    #[test]
    fn authored_pipeline_row_computes_next_run_at_for_ready_cron_and_null_otherwise() {
        let base = |status: &str, schedule: &str, target_lag: Option<pipelines::TargetLag>| {
            pipelines::Pipeline {
                id: "pl-12345678".to_owned(),
                name: "daily_sales".to_owned(),
                kind: "batch".to_owned(),
                status: status.to_owned(),
                incremental_column: None,
                incremental_strategy: "append".to_owned(),
                partition_granularity: "day".to_owned(),
                lookback_hours: 0,
                owner: "Data Engineering".to_owned(),
                source: "silver.orders".to_owned(),
                input_tables: vec!["silver.orders".to_owned()],
                published_tables: Vec::new(),
                target: "silver.daily_sales".to_owned(),
                connector_id: None,
                source_asset_id: None,
                target_asset_id: None,
                schedule: schedule.to_owned(),
                last_run_at: None,
                next_run_at: None,
                sla_ok: None,
                freshness_lag_seconds: None,
                max_retries: 2,
                description: None,
                depends_on: Vec::new(),
                tenant_id: None,
                target_lag,
                run_as: None,
            }
        };
        let now = time::macros::datetime!(2026-04-01 01:00:00 UTC);

        let ready_cron = base("ready", "0 3 * * *", None);
        let row = authored_pipeline_row(&ready_cron, None, now, false, None)
            .expect("authored_pipeline_row serializes");
        assert_eq!(row["nextRunAt"], "2026-04-01T03:00:00.000Z");

        for (label, pipeline) in [
            ("draft cron", base("draft", "0 3 * * *", None)),
            ("paused cron", base("paused", "0 3 * * *", None)),
            ("ready manual", base("ready", "manual", None)),
            ("ready malformed", base("ready", "not a cron", None)),
            ("ready 6-field cron", base("ready", "0 0 3 * * *", None)),
            (
                "ready lag-driven",
                base(
                    "ready",
                    "0 3 * * *",
                    Some(pipelines::TargetLag::Lag { minutes: 15 }),
                ),
            ),
            (
                "ready downstream-lag",
                base("ready", "0 3 * * *", Some(pipelines::TargetLag::Downstream)),
            ),
        ] {
            let row = authored_pipeline_row(&pipeline, None, now, false, None)
                .expect("authored_pipeline_row serializes");
            assert!(
                row["nextRunAt"].is_null(),
                "{label}: expected nextRunAt: null, got {}",
                row["nextRunAt"]
            );
        }
    }

    /// `BLD-25`: dirty LLM `targetTable` outputs are deterministically cleaned
    /// or replaced with the safe fallback, and every output satisfies
    /// `validate_target_table`.
    #[test]
    fn sanitize_generated_target_table_cleans_dirty_llm_outputs() {
        let cases = [
            (Some("sales_out"), "fallback", "sales_out"),
            (Some("silver.daily_sales"), "fallback", "daily_sales"),
            (Some("cat.silver.Daily-Sales"), "fallback", "daily_sales"),
            (
                Some("Daily Sales Summary!"),
                "fallback",
                "daily_sales_summary",
            ),
            (Some("`silver`.`daily_sales`"), "fallback", "daily_sales"),
            (
                Some("\"silver\".\"Daily-Sales\""),
                "fallback",
                "daily_sales",
            ),
            (Some("__internal_sales"), "fallback", "internal_sales"),
            (Some("2026_sales"), "fallback", "p2026_sales"),
            (Some(""), "fallback", "fallback_out"),
            (Some("   "), "fallback", "fallback_out"),
            (Some("---"), "fallback", "fallback_out"),
            (Some("__"), "fallback", "fallback_out"),
            (Some("silver."), "fallback", "fallback_out"),
            (None, "fallback", "fallback_out"),
            (Some(""), "123-bad", "agentic_pipeline_out"),
        ];
        for (proposed, fallback, expected) in cases {
            let got = sanitize_generated_target_table(proposed, fallback);
            assert_eq!(
                got, expected,
                "proposed={proposed:?}, fallback={fallback:?}"
            );
            assert!(
                crate::routes::authored_pipelines::validate_target_table(&got).is_ok(),
                "sanitized {got:?} must pass validate_target_table"
            );
        }
        let overlong = format!("{}_tail", "a".repeat(60));
        let cleaned = sanitize_generated_target_table(Some(&overlong), "fallback");
        assert_eq!(
            cleaned.chars().count(),
            crate::pipeline_compile::MAX_NAME_CHARS
        );
        assert!(crate::routes::authored_pipelines::validate_target_table(&cleaned).is_ok());
    }

    /// BLD-36: the draft prompt names the exact transform grammar the parser
    /// accepts, so a model answering it produces drafts `create` can save
    /// instead of a `malformed transform` 400 from our own mismatch.
    #[test]
    fn pipeline_draft_prompt_matches_the_transform_grammar() {
        for (form, sample) in [
            ("dedupe(col)", "dedupe(id)"),
            ("filter(col = 'value')", "filter(status = 'active')"),
            ("rename(old,new)", "rename(a,b)"),
            ("cast(col,Int64)", "cast(id,Int64)"),
            ("select(col1,col2)", "select(a,b)"),
        ] {
            assert!(
                PIPELINE_DRAFT_SYSTEM_PROMPT.contains(form),
                "the draft prompt must name {form}: {PIPELINE_DRAFT_SYSTEM_PROMPT}"
            );
            let parsed = crate::transform_grammar::parse_transform(sample);
            assert!(parsed.is_ok(), "example {sample} must parse: {parsed:?}");
        }
    }

    /// BLD-36: a schema-qualified `sourceTable` from the model is cleaned
    /// like `targetTable`, falling back to the derived name when unusable.
    #[test]
    fn sanitize_generated_source_table_cleans_schema_qualified_model_output() {
        assert_eq!(
            sanitize_generated_source_table(Some("silver.orders"), "daily_sales"),
            "orders"
        );
        assert_eq!(
            sanitize_generated_source_table(Some("Silver.Daily-Sales"), "daily_sales"),
            "daily_sales"
        );
        assert_eq!(
            sanitize_generated_source_table(Some("___"), "daily_sales"),
            "daily_sales"
        );
        assert_eq!(
            sanitize_generated_source_table(None, "daily_sales"),
            "daily_sales"
        );
    }

    #[test]
    fn schedule_label_uses_first_schedule_only() {
        let job = DgJob {
            name: "j".to_owned(),
            schedules: vec![
                DgSchedule {
                    name: "s1".to_owned(),
                    cron_schedule: "0 3 * * *".to_owned(),
                    schedule_state: DgScheduleState {
                        status: "RUNNING".to_owned(),
                    },
                },
                DgSchedule {
                    name: "s2".to_owned(),
                    cron_schedule: "0 4 * * *".to_owned(),
                    schedule_state: DgScheduleState {
                        status: "STOPPED".to_owned(),
                    },
                },
            ],
        };
        assert_eq!(schedule_label(&job), "cron: 0 3 * * * (RUNNING)");
    }

    #[test]
    fn schedule_label_manual_when_no_schedules() {
        let job = DgJob {
            name: "j".to_owned(),
            schedules: vec![],
        };
        assert_eq!(schedule_label(&job), "manual");
    }

    #[test]
    fn duration_rounds_to_whole_seconds() {
        assert_eq!(duration_seconds(Some(100.0), Some(103.6)), Some(4));
    }

    #[test]
    fn duration_is_unknown_while_a_timestamp_is_missing() {
        // A running job has no end time, and "still running" is not "took
        // zero seconds" — the difference is why this returns an Option.
        assert_eq!(duration_seconds(None, Some(10.0)), None);
        assert_eq!(duration_seconds(Some(10.0), None), None);
        assert_eq!(duration_seconds(None, None), None);
    }

    #[test]
    fn duration_is_unknown_when_a_timestamp_is_the_epoch() {
        assert_eq!(duration_seconds(Some(0.0), Some(10.0)), None);
        assert_eq!(duration_seconds(Some(10.0), Some(0.0)), None);
    }

    // ── `over_duration` / `drop` pure helpers (plan 1f) ───────────────
    //
    // `late` is tested in `lakehouse-alerts::tests::late_*` because the
    // helper now lives there (shared with `evaluate_pipeline_late`).
    // Each helper below follows the same shape: an `Option` for the SLA
    // value and a measurement, returning `None` when the question
    // cannot be
    // answered, and a strict-inequality bool otherwise. The "exactly at
    // the threshold" tests pin the strictness; the "no clock"/"below
    // min samples" tests pin the honest-null contract. Mutation checks
    // for `late` (flip `>` to `>=`) and `drop` (min samples 5 → 4) live
    // in the commit message.
    mod sla_volume_helpers {
        use super::{drop, over_duration};

        // ── `over_duration` ────────────────────────────────────────

        #[test]
        fn over_duration_is_none_when_no_duration_sla_is_set() {
            // No max → the runs route must emit `overDuration: null`,
            // not `false`, for every run.
            assert_eq!(over_duration(Some(120), None), None);
            assert_eq!(over_duration(None, None), None);
        }

        #[test]
        fn over_duration_is_none_for_a_run_that_is_still_running() {
            // The orchestrator reported no duration (still going): not a
            // breach yet. Reporting `false` here would imply the run is
            // safely within SLA, which it might not be at any moment.
            assert_eq!(over_duration(None, Some(60)), None);
        }

        #[test]
        fn over_duration_is_true_when_duration_is_above_the_max() {
            assert_eq!(over_duration(Some(120), Some(60)), Some(true));
        }

        #[test]
        fn over_duration_is_false_when_duration_is_at_or_below_the_max() {
            // Strict `>` again: at-the-max is still within SLA.
            assert_eq!(over_duration(Some(60), Some(60)), Some(false));
            assert_eq!(over_duration(Some(30), Some(60)), Some(false));
        }

        // ── `drop` ─────────────────────────────────────────────────

        #[test]
        fn drop_is_none_when_current_rows_are_null() {
            // Null rows: a measurement gap, not "no drop". Skipping a
            // null run also keeps the median history honest.
            assert_eq!(drop(None, &[10, 20, 30, 40, 50, 60]), None);
        }

        #[test]
        fn drop_is_none_when_history_is_below_min_samples() {
            // Five samples is the floor (plan 1f). Four is not enough
            // history: report `null`, never silently `false`. Lowering
            // the floor to 4 is the mutation this test guards against.
            assert_eq!(drop(Some(1), &[10, 20, 30, 40]), None);
            assert_eq!(drop(Some(1), &[10, 20, 30]), None);
            assert_eq!(drop(Some(1), &[10, 20]), None);
            assert_eq!(drop(Some(1), &[10]), None);
            assert_eq!(drop(Some(1), &[]), None);
        }

        #[test]
        fn drop_is_false_when_history_is_above_min_samples_and_current_is_at_or_above_half_median()
        {
            // Median of [10, 20, 30, 40, 50, 60, 70, 80, 90] is 50
            // (upper middle of the even-length array). Half is 25.
            // Current rows = 25 → exactly half the median → not a drop
            // (strict `<`).
            assert_eq!(
                drop(Some(25), &[10, 20, 30, 40, 50, 60, 70, 80, 90]),
                Some(false)
            );
            // Current rows = 50 → well above half the median.
            assert_eq!(
                drop(Some(50), &[10, 20, 30, 40, 50, 60, 70, 80, 90]),
                Some(false)
            );
        }

        #[test]
        fn drop_is_true_when_current_is_below_half_the_median() {
            // Same history, half-median = 25. Current rows = 24 → drop.
            assert_eq!(
                drop(Some(24), &[10, 20, 30, 40, 50, 60, 70, 80, 90]),
                Some(true)
            );
        }

        #[test]
        fn drop_uses_upper_median_for_an_even_length_history() {
            // History length 6, sorted: [10, 20, 30, 40, 50, 60].
            // `sorted[n / 2]` picks index 3 → 40. Half = 20. Boundary:
            // 20 is not a drop (strict `<`), 19 is.
            assert_eq!(drop(Some(20), &[10, 20, 30, 40, 50, 60]), Some(false));
            assert_eq!(drop(Some(19), &[10, 20, 30, 40, 50, 60]), Some(true));
        }
    }

    /// Plan 1f reviewer fix #3 — the `GET /api/pipelines/{id}/volume`
    /// response shape (`runs`/`medianRows`/`unavailable`) and the
    /// degraded path. Pinned through the pure [`volume_body`] helper:
    /// the route itself is a thin `(StatusCode, ApiJson)` wrapper
    /// around the helper plus a Dagster-error branch, so testing the
    /// helper is enough to lock the contract.
    mod volume_route {
        use std::collections::HashMap;

        use axum::extract::{Path, State};
        use axum::http::StatusCode;
        use lakehouse_dagster::{DgRun, DgRunWithRows};
        use serde_json::{Value, json};

        use super::*;
        use crate::config::Config;
        use crate::state::AppState;

        /// Build a `DgRunWithRows` for the body tests — `runs` arrive
        /// most-recent-first from `Dagster`, so each entry is a fresh
        /// `start_time` strictly greater than the next one.
        fn run_with_rows(
            run_id: &str,
            status: &str,
            start: Option<f64>,
            end: Option<f64>,
            rows: Option<i64>,
        ) -> DgRunWithRows {
            DgRunWithRows {
                run: DgRun {
                    run_id: run_id.to_owned(),
                    job_name: "j".to_owned(),
                    status: status.to_owned(),
                    start_time: start,
                    end_time: end,
                    creation_time: None,
                    parent_run_id: None,
                    root_run_id: None,
                    tags: Vec::new(),
                },
                rows,
            }
        }

        /// The exact shape the spec names: `runs`, `medianRows`,
        /// `unavailable`. No `pipelineId` (the spec doesn't list it),
        /// no other keys. `runs` is ordered newest-first to match the
        /// graph on the console; `medianRows` is the median of every
        /// completed run that reported rows — the same median the drop
        /// rule uses (reviewer fix #3: "the same median the drop rule
        /// uses").
        #[test]
        fn volume_body_returns_the_spec_shape_with_medianrows_and_null_unavailable() {
            // 7 completed runs reporting rows [10, 20, 30, 40, 50, 60, 70];
            // 1 still-running with `rows = null` (must NOT enter the
            // median); 1 completed with `rows = null` (also excluded).
            let runs = vec![
                run_with_rows("r7", "SUCCESS", Some(70.0), Some(80.0), Some(70)),
                run_with_rows("r6", "SUCCESS", Some(60.0), Some(70.0), Some(60)),
                run_with_rows("r5", "SUCCESS", Some(50.0), Some(60.0), Some(50)),
                run_with_rows("r4", "SUCCESS", Some(40.0), Some(50.0), Some(40)),
                run_with_rows("r3", "SUCCESS", Some(30.0), Some(40.0), Some(30)),
                run_with_rows("r2", "SUCCESS", Some(20.0), Some(30.0), Some(20)),
                run_with_rows("r1", "SUCCESS", Some(10.0), Some(20.0), Some(10)),
                run_with_rows("r0", "STARTED", Some(5.0), None, None),
                run_with_rows("rN", "FAILURE", Some(1.0), Some(2.0), None),
            ];
            let body = volume_body(&runs);

            assert_eq!(
                body["unavailable"],
                Value::Null,
                "successful Dagster fetch: `unavailable` must be null"
            );
            assert_eq!(
                body["medianRows"],
                json!(40),
                "sorted [10,20,30,40,50,60,70] -> index 3 -> 40; same median the drop rule uses"
            );
            // `runs` is ordered newest-first, identical to the input.
            let rs = body["runs"].as_array().expect("runs is an array");
            assert_eq!(rs.len(), 9);
            assert_eq!(rs[0]["runId"], "r7");
            assert_eq!(rs[8]["runId"], "rN");
            // The two null-rows runs emit `rows: null`, not 0.
            assert!(rs[7]["rows"].is_null());
            assert!(rs[8]["rows"].is_null());
            // `r0` is `STARTED` -> drop is `null` (in-progress is not
            // a drop).
            assert!(rs[7]["drop"].is_null(), "STARTED is not a drop");
            // `rN` (FAILURE, no rows): `drop` is `null` per the `drop`
            // helper — null rows is a measurement gap, not a drop.
            assert!(rs[8]["drop"].is_null());
            // No `pipelineId` key — the spec does not list it.
            assert!(
                body.get("pipelineId").is_none(),
                "the spec shape has no pipelineId"
            );
        }

        /// When no completed run reported any rows, the median is
        /// `None` — `medianRows: null`, not `0`. An honest `null` keeps
        /// the chart from inventing a baseline over an empty set.
        #[test]
        fn volume_body_returns_null_medianrows_when_no_run_reported_rows() {
            let runs = vec![
                run_with_rows("a", "STARTED", Some(2.0), None, None),
                run_with_rows("b", "FAILURE", Some(1.0), Some(2.0), None),
                run_with_rows("c", "SUCCESS", Some(0.5), Some(1.0), None),
            ];
            let body = volume_body(&runs);
            assert!(
                body["medianRows"].is_null(),
                "no completed run reported rows: medianRows is null, not 0 or median([])"
            );
            assert_eq!(body["unavailable"], Value::Null);
            // `drop` is `null` for every run — the drop rule has no
            // history to compare against.
            for r in body["runs"].as_array().unwrap() {
                assert!(r["drop"].is_null(), "drop is null when no history");
            }
        }

        /// `medianRows` matches the median the drop rule uses for an
        /// even-length history (`sorted[n/2]` upper-of-middle). Six
        /// completed runs: the chart median is 40 (`sorted[6/2]`), and
        /// the newest run's drop rule sees exactly the 5-sample floor
        /// of history with its own median 30 → half 15, so 60 rows is
        /// not a drop. Pinning both numbers in one test keeps the
        /// chart's `medianRows` and the rule's median from drifting
        /// apart on a future refactor.
        #[test]
        fn volume_body_medianrows_matches_the_drop_rule_median() {
            let runs = vec![
                run_with_rows("r6", "SUCCESS", Some(60.0), Some(70.0), Some(60)),
                run_with_rows("r5", "SUCCESS", Some(50.0), Some(60.0), Some(50)),
                run_with_rows("r4", "SUCCESS", Some(40.0), Some(50.0), Some(40)),
                run_with_rows("r3", "SUCCESS", Some(30.0), Some(40.0), Some(30)),
                run_with_rows("r2", "SUCCESS", Some(20.0), Some(30.0), Some(20)),
                run_with_rows("r1", "SUCCESS", Some(10.0), Some(20.0), Some(10)),
            ];
            let body = volume_body(&runs);
            assert_eq!(
                body["medianRows"],
                json!(40),
                "sorted [10,20,30,40,50,60] -> index 3 -> 40"
            );
            let rs = body["runs"].as_array().unwrap();
            // Newest run: 5 prior samples [10,20,30,40,50], median 30,
            // half 15; 60 < 15 is false.
            assert_eq!(rs[0]["drop"], json!(false));
            // Second-newest: only 4 prior samples — below the
            // 5-sample floor, so an honest null even though 50 > 15.
            assert!(
                rs[1]["drop"].is_null(),
                "4 prior samples is below the floor: drop is null"
            );
            // Oldest run has no history at all → null.
            assert!(rs[5]["drop"].is_null());
        }

        /// Dagster unreachable: the route returns 200 (not 503) with
        /// `runs: []`, `medianRows: null`, and `unavailable` set to a
        /// classified, non-upstream reason string — mirroring
        /// [`runs_body`]'s degraded branch so the console can show
        /// "no runs right now, but here's why" instead of treating the
        /// outage as a hard error.
        #[tokio::test]
        async fn volume_route_degrades_to_unavailable_when_dagster_is_down() {
            // A Dagster URL on a closed local port, never the config
            // default; a unit test must not dial whatever happens to
            // listen there. Mirrors `list_with_a_tenantless_unrestricted_principal_still_queries_dagster`.
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), "not a postgres url".to_owned());
            env.insert(
                "DAGSTER_URL".to_owned(),
                "http://127.0.0.1:1/graphql".to_owned(),
            );
            let state = AppState::new(Config::from_map(&env).expect("a valid test Config"));
            let response = volume(
                State(state),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path("j".to_owned()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK, "200, not 503");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert_eq!(v["runs"], json!([]));
            assert!(v["medianRows"].is_null());
            assert!(
                v["unavailable"].is_string(),
                "unavailable is the classified reason string"
            );
            // AGENTS.md rule 4: upstream text must never reach a
            // response body. The Dagster URL we fed the client is the
            // most likely upstream detail to leak — assert it is
            // absent.
            assert!(
                !v["unavailable"]
                    .as_str()
                    .unwrap_or("")
                    .contains("127.0.0.1:1"),
                "upstream URL must not leak into the response: got {:?}",
                v["unavailable"]
            );
        }
    }

    /// WS4 item C1 — `GET /api/pipelines/{id}` for a `Dagster`-native job:
    /// no Postgres needed, `state.dagster` is a `wiremock` stand-in.
    mod detail_route {
        use std::collections::HashMap;

        use crate::config::Config;
        use crate::state::AppState;

        use super::*;

        fn state_with_dagster(server_uri: &str) -> AppState {
            let mut env = HashMap::new();
            env.insert("DAGSTER_URL".to_owned(), format!("{server_uri}/graphql"));
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        /// The response shape asserted below (WS4 item C1),
        /// built against a real captured `job_graph` fixture served by
        /// `wiremock` for every GraphQL POST this route dispatches
        /// (`repositoriesOrError`, `runsOrError`, `pipelineOrError`) — all
        /// three land on the same `/graphql` path, so one catch-all mock
        /// per query shape is mounted, matched on the query text itself.
        #[tokio::test]
        async fn detail_route_returns_graph_config_and_schedule_for_a_dagster_job() {
            let server = wiremock::MockServer::start().await;
            let job_graph_body: Value = serde_json::from_str(include_str!(
                "../../../lakehouse-dagster/tests/fixtures/job_graph_bronze_maintenance.json"
            ))
            .expect("fixture parses");

            wiremock::Mock::given(wiremock::matchers::body_string_contains(
                "repositoriesOrError",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "data": { "repositoriesOrError": { "__typename": "RepositoryConnection", "nodes": [
                    { "jobs": [ { "name": "bronze_maintenance_job" } ],
                      "schedules": [ { "name": "sched", "cronSchedule": "0 3 * * *",
                          "scheduleState": { "status": "RUNNING" },
                          "jobName": "bronze_maintenance_job" } ] }
                ] } }
            })))
            .mount(&server)
            .await;
            wiremock::Mock::given(wiremock::matchers::body_string_contains("runsOrError"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "runsOrError": { "__typename": "Runs", "results": [] } }
                })))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::body_string_contains("pipelineOrError"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(job_graph_body))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = detail(
                State(state),
                Some(Extension(fixture_member_principal())),
                HeaderMap::new(),
                Path("bronze_maintenance_job".to_owned()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert_eq!(v["id"], "bronze_maintenance_job");
            assert_eq!(v["engine"], "dagster");
            assert_eq!(
                v["graph"]["edges"].as_array().expect("edges array").len(),
                0
            );
            let ops = v["graph"]["ops"].as_array().expect("ops array");
            assert_eq!(ops.len(), 1);
            assert_eq!(ops[0]["name"], "run_bronze_maintenance");
            assert_eq!(
                ops[0]["sourceRef"],
                "dispar_orchestrate/maintenance.py::run_bronze_maintenance"
            );
            assert_eq!(ops[0]["commit"], "unknown");
            assert_eq!(
                v["config"].as_array().expect("config array").as_slice(),
                &[] as &[serde_json::Value]
            );
            assert!(v["definition"].is_null());
        }

        #[tokio::test]
        async fn detail_route_404s_for_a_dagster_job_not_in_the_repository() {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::body_string_contains(
                "repositoriesOrError",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "data": { "repositoriesOrError": { "__typename": "RepositoryConnection", "nodes": [
                    { "jobs": [], "schedules": [] }
                ] } }
            })))
            .mount(&server)
            .await;
            wiremock::Mock::given(wiremock::matchers::body_string_contains("runsOrError"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "runsOrError": { "__typename": "Runs", "results": [] } }
                })))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::body_string_contains("pipelineOrError"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineOrError": { "__typename": "PipelineNotFoundError" } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = detail(
                State(state),
                Some(Extension(fixture_member_principal())),
                HeaderMap::new(),
                Path("no_such_job".to_owned()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }

        /// The `pl-` half of [`detail`], exercised against a real Postgres
        /// so "definition populated from the stored row" is real.
        fn database_url_for(pool: &sqlx::PgPool) -> String {
            let options = pool.connect_options();
            format!(
                "postgres://{}:postgres@{}:{}/{}",
                options.get_username(),
                options.get_host(),
                options.get_port(),
                options
                    .get_database()
                    .expect("#[sqlx::test] always targets a named database")
            )
        }

        fn pg_state_for(pool: &sqlx::PgPool) -> AppState {
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            // BLD-1 part 1 / D4: a bronze input is compiled through the catalog
            // database, so a state that builds bronze pipelines names it the way
            // compose does (`ICEBERG_QUERY_DB`).
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        fn create_body(extra: &Value) -> Bytes {
            let mut body = json!({
                "name": format!("tenant-route-test-{}", uuid::Uuid::new_v4()),
                "kind": "batch",
                "sourceZone": "bronze",
                "sourceTable": "t",
                "transforms": [],
                "targetZone": "silver",
                "targetTable": "t",
                "schedule": "manual",
            });
            if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
                body.extend(extra.clone());
            }
            Bytes::from(serde_json::to_vec(&body).expect("serialize"))
        }

        /// A console-created pipeline lands in its author's tenant and
        /// keeps the connector it was created from. Before, both were
        /// dropped: the pipeline was saved (the toast said so) but `list`,
        /// which shows only the caller's tenant, never returned it, and the
        /// connector could be deleted from under it.
        ///
        /// BLD-7 / decision 2: the source is now one of the connector's own
        /// ingest targets (`conn-pg-lakehouse` loads `ingest_demo.orders`
        /// into `orders`, migration 0034), so the create is also the proof
        /// that naming that target is accepted.
        #[sqlx::test(migrations = "../../migrations")]
        async fn create_stores_the_authors_tenant_and_the_connector(pool: sqlx::PgPool) {
            use lakehouse_test_support as _;

            let state = pg_state_for(&pool);
            // R1-B8: a restricted caller who MAY read the table it names — the
            // connector's Bronze table, claimed by its own tenant.
            lakehouse_store::uploads::claim_table(
                &pool,
                SEED_TENANT.parse().unwrap(),
                "orders",
                "upload-connector-route",
            )
            .await
            .expect("claim the connector's table");
            let (_, ApiJson(created)) = create(
                State(state.clone()),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                create_body(&json!({
                    "connectorId": "conn-pg-lakehouse",
                    "sourceTable": "orders",
                })),
            )
            .await
            .expect("create should succeed");

            let listed = pipelines::list_pipelines(
                &pool,
                &pipelines::PipelineFilter {
                    tenant_id: Some(SEED_TENANT.parse().unwrap()),
                    all_tenants: false,
                },
            )
            .await
            .unwrap();
            assert!(
                listed.iter().any(|p| p.id == created.id),
                "must be listed for its tenant"
            );
            let dependents =
                lakehouse_store::connectors::dependent_pipelines(&pool, "conn-pg-lakehouse")
                    .await
                    .unwrap();
            assert!(
                dependents.iter().any(|d| d.id == created.id),
                "must depend on its connector"
            );
        }

        /// BLD-7 / decision 2: `bronze.<one of the connector's ingest
        /// targets>` is accepted, and the stored row keeps both the source
        /// and the connector.
        #[sqlx::test(migrations = "../../migrations")]
        async fn create_accepts_a_connector_with_one_of_its_bronze_tables(pool: sqlx::PgPool) {
            use lakehouse_test_support as _;

            let state = pg_state_for(&pool);
            // R1-B8: a restricted caller who MAY read the table it names.
            lakehouse_store::uploads::claim_table(
                &pool,
                SEED_TENANT.parse().unwrap(),
                "orders",
                "upload-connector-route-2",
            )
            .await
            .expect("claim the connector's table");
            let (status, ApiJson(created)) = create(
                State(state),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                create_body(&json!({
                    "connectorId": "conn-pg-lakehouse",
                    "sourceTable": "orders",
                })),
            )
            .await
            .expect("a Bronze table the connector loads should be accepted");

            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(created.source, "bronze.orders");
            assert_eq!(created.connector_id.as_deref(), Some("conn-pg-lakehouse"));
        }

        /// BLD-7 / decision 2: a non-Bronze source is refused with the one
        /// fixed sentence that names the tables the connector does load,
        /// and nothing is stored.
        #[sqlx::test(migrations = "../../migrations")]
        async fn create_refuses_a_non_bronze_source_for_a_connector(pool: sqlx::PgPool) {
            use lakehouse_test_support as _;

            let state = pg_state_for(&pool);
            let err = create(
                State(state),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                create_body(&json!({
                    "connectorId": "conn-pg-lakehouse",
                    "sourceZone": "silver",
                    "sourceTable": "orders",
                })),
            )
            .await
            .expect_err("a silver source with a connector must be refused");

            assert_eq!(err.0.status(), 400);
            let message = err.0.to_string();
            assert!(
                message.contains("reads one of that connector's Bronze tables"),
                "the refusal says what to pick, got: {message}"
            );
            assert!(
                message.contains("orders"),
                "the refusal lists the connector's own table, got: {message}"
            );
            let listed = pipelines::list_pipelines(
                &pool,
                &pipelines::PipelineFilter {
                    tenant_id: Some(SEED_TENANT.parse().unwrap()),
                    all_tenants: false,
                },
            )
            .await
            .unwrap();
            assert!(
                listed
                    .iter()
                    .all(|p| !p.name.starts_with("tenant-route-test-")),
                "a refused create stores nothing"
            );
        }

        /// BLD-7 / decision 2: a Bronze table the connector does not load
        /// is refused the same way.
        #[sqlx::test(migrations = "../../migrations")]
        async fn create_refuses_a_bronze_table_the_connector_does_not_load(pool: sqlx::PgPool) {
            use lakehouse_test_support as _;

            let state = pg_state_for(&pool);
            let err = create(
                State(state),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                create_body(&json!({
                    "connectorId": "conn-pg-lakehouse",
                    "sourceTable": "some_other_table",
                })),
            )
            .await
            .expect_err("a table outside the connector's targets must be refused");

            assert_eq!(err.0.status(), 400);
            assert!(
                err.0
                    .to_string()
                    .contains("reads one of that connector's Bronze tables"),
                "the refusal is the same fixed sentence"
            );
        }

        /// BLD-7 / decision 2: a connector that has not loaded anything yet
        /// (`conn-s3-warehouse` ships with an empty `source_objects`,
        /// migration 0034) says so, instead of pretending it has a table.
        #[sqlx::test(migrations = "../../migrations")]
        async fn create_refuses_a_connector_with_no_ingest_targets(pool: sqlx::PgPool) {
            use lakehouse_test_support as _;

            let state = pg_state_for(&pool);
            let err = create(
                State(state),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                create_body(&json!({
                    "connectorId": "conn-s3-warehouse",
                    "sourceTable": "anything",
                })),
            )
            .await
            .expect_err("a connector with no tables cannot be a source yet");

            assert_eq!(err.0.status(), 400);
            assert_eq!(
                err.0.to_string(),
                crate::routes::authored_pipelines::CONNECTOR_HAS_NO_TABLES
            );
        }

        /// A connector outside the author's tenant (here: one that does not
        /// exist) is refused, and nothing is stored.
        #[sqlx::test(migrations = "../../migrations")]
        async fn create_refuses_a_connector_outside_the_tenant(pool: sqlx::PgPool) {
            use lakehouse_test_support as _;

            let state = pg_state_for(&pool);
            let err = create(
                State(state),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                create_body(&json!({ "connectorId": "conn-does-not-exist" })),
            )
            .await
            .unwrap_err();
            assert_eq!(err.0.status(), 400);
            let listed = pipelines::list_pipelines(
                &pool,
                &pipelines::PipelineFilter {
                    tenant_id: Some(SEED_TENANT.parse().unwrap()),
                    all_tenants: false,
                },
            )
            .await
            .unwrap();
            assert!(
                listed
                    .iter()
                    .all(|p| !p.name.starts_with("tenant-route-test-"))
            );
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn authored_detail_reports_engine_authored_null_graph_and_the_stored_definition(
            pool: sqlx::PgPool,
        ) {
            use lakehouse_test_support as _;

            let state = pg_state_for(&pool);
            // R1-B8: a restricted caller who MAY read the table it names.
            lakehouse_store::uploads::claim_table(
                &pool,
                SEED_TENANT.parse().unwrap(),
                "t",
                "upload-detail-route",
            )
            .await
            .expect("claim the fixture table");
            let body = Bytes::from(
                serde_json::to_vec(&json!({
                    "name": format!("detail-route-test-{}", uuid::Uuid::new_v4()),
                    "kind": "batch",
                    "sourceZone": "bronze",
                    "sourceTable": "t",
                    "transforms": [],
                    "targetZone": "silver",
                    "targetTable": "t",
                    "schedule": "manual",
                }))
                .expect("serialize"),
            );
            let (_, ApiJson(created)) = create(
                State(state.clone()),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                body,
            )
            .await
            .expect("create should succeed");

            let response = detail(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(created.id.clone()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let response_body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&response_body).expect("valid JSON");
            assert_eq!(v["id"], created.id);
            assert_eq!(v["engine"], "authored");
            assert!(
                v["graph"].is_null(),
                "authored pipelines have no job graph yet"
            );
            assert_eq!(v["definition"]["sourceZone"], "bronze");
            assert_eq!(v["definition"]["targetTable"], "t");
        }

        #[tokio::test]
        async fn authored_detail_404s_for_an_unknown_pl_id() {
            let mut env = HashMap::new();
            env.insert(
                "DATABASE_URL".to_owned(),
                "postgres://postgres:postgres@localhost:5432/postgres".to_owned(),
            );
            let config = Config::from_map(&env).expect("a valid test Config");
            let state = AppState::new(config);
            let response = detail(
                State(state),
                Some(Extension(fixture_member_principal())),
                HeaderMap::new(),
                Path("pl-does-not-exist".to_owned()),
            )
            .await;
            // No live Postgres backs this test's DATABASE_URL, so this
            // either 503s (store unreachable) or 404s (a real Postgres IS
            // reachable at the default URL in this dev environment and the
            // row genuinely doesn't exist) -- both are honest, neither is
            // 200.
            assert_ne!(response.status(), StatusCode::OK);
        }
    }

    /// WS4 item C2 — `GET /api/pipelines/{id}/source?op=`, exercised end to
    /// end: a real `tempdir()`-backed allowlist (never a mocked path check)
    /// plus `wiremock` standing in for the `job_graph` call `check_commit`
    /// reads `commit` metadata from.
    mod source_route {
        use std::collections::HashMap;
        use std::sync::Arc;

        use crate::config::Config;
        use crate::pipeline_source;
        use crate::state::AppState;

        use super::*;

        fn state_with_dagster_and_source(server_uri: &str, base: &std::path::Path) -> AppState {
            let mut env = HashMap::new();
            env.insert("DAGSTER_URL".to_owned(), format!("{server_uri}/graphql"));
            let config = Config::from_map(&env).expect("a valid test Config");
            let mut state = AppState::new(config);
            let allowlist = pipeline_source::build_allowlist(base).expect("build_allowlist");
            state.pipeline_source_allowlist = Arc::new(allowlist);
            state
        }

        /// The code-location package directory the fixtures use as the
        /// allowlist base. `build_allowlist` keys every file by the base's
        /// OWN final component (the Python package name), so the base has
        /// to be a directory named like a code location -- a raw temp root
        /// would key files under a random directory name no `source_ref`
        /// could match.
        fn source_package(dir: &tempfile::TempDir) -> std::path::PathBuf {
            let package = dir.path().join("dispar_orchestrate");
            std::fs::create_dir(&package).expect("create the package dir");
            package
        }

        #[tokio::test]
        async fn pipeline_source_route_400s_when_op_is_missing() {
            let server = wiremock::MockServer::start().await;
            let dir = tempfile::tempdir().expect("tempdir");
            let package = source_package(&dir);
            let state = state_with_dagster_and_source(&server.uri(), &package);
            let response = source(
                State(state),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path("bronze_maintenance_job".to_owned()),
                Query(SourceQuery { op: None }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }

        #[tokio::test]
        async fn pipeline_source_route_404s_on_unknown_op_after_commit_passes() {
            let server = wiremock::MockServer::start().await;
            let dir = tempfile::tempdir().expect("tempdir");
            let package = source_package(&dir);
            std::fs::write(package.join("assets.py"), "def real_fn():\n    pass\n").expect("write");
            let op_ref = "dispar_orchestrate/assets.py::not_a_real_fn";
            wiremock::Mock::given(wiremock::matchers::body_string_contains("pipelineOrError"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineOrError": { "__typename": "Pipeline", "solidHandles": [
                        { "solid": { "name": "an_op", "definition": { "description": null,
                            "metadata": [
                                { "key": "source_ref", "value": op_ref },
                                { "key": "commit", "value": "real-sha" },
                            ] }, "inputs": [] } }
                    ] } }
                })))
                .mount(&server)
                .await;
            let state = state_with_dagster_and_source(&server.uri(), &package);
            // This image's own GIT_SHA must match the op's declared commit
            // for the request to reach the allowlist check at all.
            let mut state = state;
            state.config = Arc::new({
                let mut env = HashMap::new();
                env.insert("GIT_SHA".to_owned(), "real-sha".to_owned());
                Config::from_map(&env).expect("a valid test Config")
            });
            let response = source(
                State(state),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path("bronze_maintenance_job".to_owned()),
                Query(SourceQuery {
                    op: Some(op_ref.to_owned()),
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }

        #[tokio::test]
        async fn pipeline_source_route_409s_on_commit_mismatch() {
            let server = wiremock::MockServer::start().await;
            let dir = tempfile::tempdir().expect("tempdir");
            let package = source_package(&dir);
            std::fs::write(package.join("assets.py"), "def real_fn():\n    pass\n").expect("write");
            let op_ref = "dispar_orchestrate/assets.py::real_fn";
            wiremock::Mock::given(wiremock::matchers::body_string_contains("pipelineOrError"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineOrError": { "__typename": "Pipeline", "solidHandles": [
                        { "solid": { "name": "an_op", "definition": { "description": null,
                            "metadata": [
                                { "key": "source_ref", "value": op_ref },
                                { "key": "commit", "value": "op-built-from-this-sha" },
                            ] }, "inputs": [] } }
                    ] } }
                })))
                .mount(&server)
                .await;
            let mut state = state_with_dagster_and_source(&server.uri(), &package);
            let mut env = HashMap::new();
            env.insert(
                "GIT_SHA".to_owned(),
                "this-image-was-built-from-a-different-sha".to_owned(),
            );
            state.config = Arc::new(Config::from_map(&env).expect("a valid test Config"));
            let response = source(
                State(state),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path("bronze_maintenance_job".to_owned()),
                Query(SourceQuery {
                    op: Some(op_ref.to_owned()),
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::CONFLICT);
        }

        /// **The exact V1 regression**: both `commit` and `GIT_SHA` at the
        /// build-time placeholder `"unknown"` must still refuse — a naive
        /// `==` comparison would treat this as "verified," when in truth
        /// NEITHER image's real commit is known.
        #[tokio::test]
        async fn pipeline_source_route_409s_when_both_commits_are_the_unknown_placeholder() {
            let server = wiremock::MockServer::start().await;
            let dir = tempfile::tempdir().expect("tempdir");
            let package = source_package(&dir);
            std::fs::write(package.join("assets.py"), "def real_fn():\n    pass\n").expect("write");
            let op_ref = "dispar_orchestrate/assets.py::real_fn";
            wiremock::Mock::given(wiremock::matchers::body_string_contains("pipelineOrError"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineOrError": { "__typename": "Pipeline", "solidHandles": [
                        { "solid": { "name": "an_op", "definition": { "description": null,
                            "metadata": [
                                { "key": "source_ref", "value": op_ref },
                                { "key": "commit", "value": "unknown" },
                            ] }, "inputs": [] } }
                    ] } }
                })))
                .mount(&server)
                .await;
            // GIT_SHA is left unset -> Config::from_map defaults it to
            // "unknown" too (config.rs: `or_default(env, "GIT_SHA",
            // "unknown")`).
            let state = state_with_dagster_and_source(&server.uri(), &package);
            assert_eq!(state.config.git_sha, "unknown");
            let response = source(
                State(state),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path("bronze_maintenance_job".to_owned()),
                Query(SourceQuery {
                    op: Some(op_ref.to_owned()),
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert_eq!(
                v["error"], "source provenance is unavailable for this build",
                "the UnverifiableProvenance message, never a fabricated match"
            );
        }

        #[tokio::test]
        async fn pipeline_source_route_200s_and_returns_text_for_a_real_allowlisted_op() {
            let server = wiremock::MockServer::start().await;
            let dir = tempfile::tempdir().expect("tempdir");
            let package = source_package(&dir);
            std::fs::write(
                package.join("assets.py"),
                "def ingest_bronze_table():\n    return 1\n",
            )
            .expect("write");
            let op_ref = "dispar_orchestrate/assets.py::ingest_bronze_table";
            wiremock::Mock::given(wiremock::matchers::body_string_contains("pipelineOrError"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineOrError": { "__typename": "Pipeline", "solidHandles": [
                        { "solid": { "name": "an_op", "definition": { "description": null,
                            "metadata": [
                                { "key": "source_ref", "value": op_ref },
                                { "key": "commit", "value": "real-sha-abc123" },
                            ] }, "inputs": [] } }
                    ] } }
                })))
                .mount(&server)
                .await;
            let mut state = state_with_dagster_and_source(&server.uri(), &package);
            let mut env = HashMap::new();
            env.insert("GIT_SHA".to_owned(), "real-sha-abc123".to_owned());
            state.config = Arc::new(Config::from_map(&env).expect("a valid test Config"));
            let response = source(
                State(state),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path("bronze_maintenance_job".to_owned()),
                Query(SourceQuery {
                    op: Some(op_ref.to_owned()),
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert!(
                v["text"]
                    .as_str()
                    .expect("text field")
                    .contains("def ingest_bronze_table")
            );
            assert_eq!(v["commit"], "real-sha-abc123");
        }

        /// A real, live traversal attempt through the actual HTTP handler
        /// (not just `pipeline_source`'s own unit tests): a `sourceRef`
        /// claiming `../secret.py::x`, even when `Dagster` itself reports
        /// it as the op's `source_ref` (a compromised/malicious code
        /// location) and the commit matches, must still 404 — the
        /// allowlist has no such key.
        #[tokio::test]
        async fn pipeline_source_route_refuses_a_traversal_reported_by_dagster_itself() {
            let server = wiremock::MockServer::start().await;
            let dir = tempfile::tempdir().expect("tempdir");
            let package = source_package(&dir);
            std::fs::write(package.join("assets.py"), "x = 1\n").expect("write");
            // The temp ROOT, one level above the package directory that
            // is the allowlist base -- inside the `TempDir`'s own managed
            // lifetime, and genuinely outside the base.
            std::fs::write(dir.path().join("secret.py"), "SECRET = 1\n").expect("write");
            let op_ref = "../secret.py::x";
            wiremock::Mock::given(wiremock::matchers::body_string_contains("pipelineOrError"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineOrError": { "__typename": "Pipeline", "solidHandles": [
                        { "solid": { "name": "an_op", "definition": { "description": null,
                            "metadata": [
                                { "key": "source_ref", "value": op_ref },
                                { "key": "commit", "value": "real-sha-abc123" },
                            ] }, "inputs": [] } }
                    ] } }
                })))
                .mount(&server)
                .await;
            let mut state = state_with_dagster_and_source(&server.uri(), &package);
            let mut env = HashMap::new();
            env.insert("GIT_SHA".to_owned(), "real-sha-abc123".to_owned());
            state.config = Arc::new(Config::from_map(&env).expect("a valid test Config"));
            let response = source(
                State(state),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path("bronze_maintenance_job".to_owned()),
                Query(SourceQuery {
                    op: Some(op_ref.to_owned()),
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            // No manual cleanup: `secret.py` now lives inside `dir`, so
            // dropping the `TempDir` removes it.
        }

        /// F2.1 (PR #59 review): the source route's tenant scope check
        /// runs BEFORE the missing-`op` 400, so an out-of-scope `pl-…` id
        /// gets the standard `Pipeline <id> not found` 404 body rather
        /// than leaking either existence or the 400 short-circuit.
        /// `pl-…` ids are 404'd before `Dagster` is dialed, which is
        /// what the no-existence-oracle contract requires.
        #[sqlx::test(migrations = "../../migrations")]
        async fn source_route_404s_an_out_of_scope_pl_id_with_the_standard_body(
            pool: sqlx::PgPool,
        ) {
            use lakehouse_store::pipelines::{self, CreatePipelineInput};
            use lakehouse_test_support as _;

            // Local copies of the `route_walk` fixtures so this test
            // stays inside the `source_route` submodule — the helpers
            // are nested in `route_walk` and a regression of those
            // helpers would otherwise couple to this test's contract.
            async fn provision_tenant(pool: &sqlx::PgPool, slug: &str) -> uuid::Uuid {
                let t = lakehouse_store::identity::create_tenant(
                    pool,
                    &lakehouse_store::identity::CreateTenantInput {
                        name: slug.to_owned(),
                        slug: slug.to_owned(),
                        plan: "starter".to_owned(),
                        residency: "in-region".to_owned(),
                    },
                )
                .await
                .expect("create tenant");
                uuid::Uuid::parse_str(&t.id).expect("tenant id is a uuid")
            }
            async fn stamp_tenant(pool: &sqlx::PgPool, pipeline_id: &str, tenant_id: uuid::Uuid) {
                sqlx::query("UPDATE pipeline_definition SET tenant_id = $1 WHERE id = $2")
                    .bind(tenant_id)
                    .bind(pipeline_id)
                    .execute(pool)
                    .await
                    .expect("stamp tenant_id");
            }
            let tenant_principal = |tenant_id: uuid::Uuid| -> Principal {
                Principal {
                    tenant_ids: vec![tenant_id],
                    ..fixture_member_principal()
                }
            };

            // The fixture matches `detail_route::pg_state_for`:
            // a database URL with no Dagster URL, so a regression that
            // lets the cross-tenant request reach Dagster either fails
            // with 503 (unreachable) or 200 (mocked), neither of which
            // is the scope-check 404 this test pins.
            let state_for_pool = |pool: &sqlx::PgPool| -> AppState {
                let options = pool.connect_options();
                let db_url = format!(
                    "postgres://{}:postgres@{}:{}/{}",
                    options.get_username(),
                    options.get_host(),
                    options.get_port(),
                    options
                        .get_database()
                        .expect("#[sqlx::test] always targets a named database")
                );
                let mut env = HashMap::new();
                env.insert("DATABASE_URL".to_owned(), db_url);
                AppState::new(Config::from_map(&env).expect("a valid test Config"))
            };

            let tenant_a = provision_tenant(&pool, "source-route-tenant-a").await;
            let tenant_b = provision_tenant(&pool, "source-route-tenant-b").await;

            let seeded = pipelines::create_pipeline(
                &pool,
                &CreatePipelineInput {
                    published: Vec::new(),
                    on_column_change: "replace".to_owned(),
                    incremental_strategy: "append".to_owned(),
                    partition_granularity: "day".to_owned(),
                    lookback_hours: 0,
                    inputs: Vec::new(),
                    steps: Vec::new(),
                    name: "source-route-scope".to_owned(),
                    kind: "batch".to_owned(),
                    source_zone: "bronze".to_owned(),
                    source_table: "src".to_owned(),
                    incremental_column: None,
                    transforms: Vec::new(),
                    fbic_enabled: false,
                    target_zone: "silver".to_owned(),
                    target_table: "tgt".to_owned(),
                    schedule: "manual".to_owned(),
                    owner: None,
                    description: None,
                    max_retries: None,
                    tenant_id: None,
                    depends_on: Vec::new(),
                    connector_id: None,
                    id: None,
                    // BLD-2: this fixture is not about a target lag.
                    target_lag: None,
                    // BLD-1 / D1: no author — these fixtures never reach the orchestrator.
                    run_as: None,
                },
                None,
            )
            .await
            .expect("create seeded pipeline");
            stamp_tenant(&pool, &seeded.id, tenant_a).await;

            // 1. Cross-tenant principal: 404, standard body, no
            //    `Dagster` dial. The fixture wires `DAGSTER_URL` to a
            //    local address nothing is listening on; a regression
            //    that lets the call through would either 503 (Dagster
            //    unreachable) or 200 (mocked response), neither of
            //    which matches the 404 the scope check is supposed to
            //    produce.
            let other = tenant_principal(tenant_b);
            let response = source(
                State(state_for_pool(&pool)),
                Extension(other),
                HeaderMap::new(),
                Path(seeded.id.clone()),
                Query(SourceQuery {
                    op: Some("any_op".to_owned()),
                }),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "an out-of-scope pl- id must 404 at the scope check, not reach Dagster"
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let message = String::from_utf8_lossy(&body);
            assert!(
                message.contains(&format!("Pipeline {} not found", seeded.id)),
                "the 404 body must name the standard Pipeline <id> not found text (got {message:?})"
            );

            // 2. The OWNER is allowed past the scope check. With no Dagster
            //    server wired up, `job_graph` raises 503
            //    (`Dagster not reachable`); the body is the error
            //    string from `classify` failure, NOT the
            //    scope-check's `Pipeline <id> not found` 404 body.
            //    What this pins is that the route handed the
            //    request to Dagster (the scope check did NOT
            //    short-circuit) — i.e., the regression we catch is
            //    "owner gets the same scope-check body as the
            //    cross-tenant caller".
            let owner = tenant_principal(tenant_a);
            let response = source(
                State(state_for_pool(&pool)),
                Extension(owner),
                HeaderMap::new(),
                Path(seeded.id.clone()),
                Query(SourceQuery {
                    op: Some("any_op".to_owned()),
                }),
            )
            .await;
            assert_ne!(
                response.status(),
                StatusCode::NOT_FOUND,
                "the owner path must not 404 at the scope check"
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let message = String::from_utf8_lossy(&body);
            assert!(
                !message.contains(&format!("Pipeline {} not found", seeded.id)),
                "the owner path must NOT carry the scope-check 404 body (got {message:?})"
            );

            // 3. An unrestricted `*:*` principal (Platform Admin with
            //    no tenant) sees every row at scope-check time. Same
            //    shape as the owner path: passed the scope check,
            //    reached Dagster, 503'd.
            let unrestricted = fixture_unrestricted_principal();
            let response = source(
                State(state_for_pool(&pool)),
                Extension(unrestricted),
                HeaderMap::new(),
                Path(seeded.id.clone()),
                Query(SourceQuery {
                    op: Some("any_op".to_owned()),
                }),
            )
            .await;
            assert_ne!(response.status(), StatusCode::NOT_FOUND);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let message = String::from_utf8_lossy(&body);
            assert!(
                !message.contains(&format!("Pipeline {} not found", seeded.id)),
                "the unrestricted path must NOT carry the scope-check 404 body (got {message:?})"
            );
        }
    }

    /// R4 plan 2c: `GET /api/pipelines/{id}/config-schema` — read-side
    /// companion to `POST /api/pipelines/{id}/trigger` with the
    /// optional `runConfig`. Returns the job's default config YAML (or
    /// `hasConfig: false` for an `pl-…` id, with no `Dagster` call).
    mod config_schema_route {
        use std::collections::HashMap;

        use wiremock::matchers::{body_string_contains, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use crate::config::Config;
        use crate::state::AppState;

        use super::*;

        fn state_with_dagster(server_uri: &str) -> AppState {
            let mut env = HashMap::new();
            env.insert("DAGSTER_URL".to_owned(), format!("{server_uri}/graphql"));
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        /// `pl-…` ids are authored pipelines — no `Dagster` schema, no
        /// GraphQL call. The wiremock is set up to 500 any POST so a
        /// regression that calls Dagster fails this test.
        #[tokio::test]
        async fn config_schema_for_pl_id_is_has_config_false_without_calling_dagster() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = config_schema(
                State(state),
                Some(Extension(fixture_member_principal())),
                Path("pl-authored".to_owned()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert_eq!(v["pipelineId"], "pl-authored");
            assert_eq!(v["hasConfig"], false);
            assert!(v["defaultConfig"].is_null());
            assert!(v["defaultConfigYaml"].is_null());
        }

        /// A non-`pl-…` id returns the YAML from Dagster's
        /// `runConfigSchemaOrError` verbatim, alongside `hasConfig: true`
        /// and `defaultConfig: null` (see [`config_schema`]'s doc
        /// comment for the YAML-string-shape rationale).
        #[tokio::test]
        async fn config_schema_for_dagster_job_returns_yaml_and_has_config_true() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("runConfigSchemaOrError"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "runConfigSchemaOrError": {
                        "__typename": "RunConfigSchema",
                        "rootDefaultYaml": "ops:\n  run_x:\n    config:\n      k: v\n"
                    } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = config_schema(
                State(state),
                Some(Extension(fixture_member_principal())),
                Path("ingest_job".to_owned()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert_eq!(v["pipelineId"], "ingest_job");
            assert_eq!(v["hasConfig"], true);
            assert!(v["defaultConfig"].is_null());
            assert_eq!(
                v["defaultConfigYaml"],
                "ops:\n  run_x:\n    config:\n      k: v\n"
            );
        }

        /// An unknown non-`pl-…` id (Dagster's
        /// `PipelineNotFoundError`) is a 404 — the same answer
        /// `pipeline.runnable` gives a job that doesn't exist. The
        /// mutation check is the inverse of `trigger_with_config`: the
        /// response MUST NOT contain a `message` field with
        /// `Dagster`'s `Could not find pipeline named …` text.
        #[tokio::test]
        async fn config_schema_for_unknown_job_is_404_without_forwarding_dagster_message() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("runConfigSchemaOrError"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "runConfigSchemaOrError": { "__typename": "PipelineNotFoundError",
                        "message": "Could not find pipeline named not_a_job" } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = config_schema(
                State(state),
                Some(Extension(fixture_member_principal())),
                Path("not_a_job".to_owned()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let body_text = std::str::from_utf8(&body).unwrap_or("");
            assert!(
                !body_text.contains("Could not find pipeline named"),
                "404 body must NOT carry Dagster's message text, got {body_text}"
            );
        }

        /// F2.7 SENTINEL: `runConfigSchemaOrError` returning
        /// `PythonError` with a UNIQUE sentinel text MUST surface as a
        /// 503 with the FIXED body string
        /// `"orchestrator schema lookup failed"`. Dagster's own
        /// `message` text MUST NOT appear anywhere in the response body.
        /// The dagster crate's `tracing::warn!` is the only place the
        /// upstream text is recorded.
        #[tokio::test]
        async fn config_schema_for_python_error_returns_503_with_fixed_body() {
            const SENTINEL: &str = "CONFIG_SCHEMA_PYTHON_SENTINEL_111000";
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("runConfigSchemaOrError"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "runConfigSchemaOrError": {
                        "__typename": "PythonError",
                        "message": format!("schema generator crashed — {SENTINEL}")
                    } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = config_schema(
                State(state),
                Some(Extension(fixture_member_principal())),
                Path("ingest_job".to_owned()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let body_str = std::str::from_utf8(&body_bytes).expect("utf-8");
            assert!(
                !body_str.contains(SENTINEL),
                "Dagster's PythonError message MUST NOT be forwarded into the body, got {body_str}"
            );
            let parsed: Value = serde_json::from_slice(&body_bytes).expect("valid JSON");
            assert_eq!(
                parsed["error"], "orchestrator schema lookup failed",
                "config_schema refusal body MUST be the fixed classified string",
            );
        }

        /// No principal — same 401 posture as `trigger`/`pause`/`resume`.
        #[tokio::test]
        async fn config_schema_without_principal_is_401() {
            let state = state_with_dagster("http://127.0.0.1:1");
            let response = config_schema(State(state), None, Path("ingest_job".to_owned())).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
    }

    /// WS4 item C3 — `GET /api/pipelines/{id}/runs/{runId}/steps`, against
    /// Phase A's real captured `run_steps` fixture.
    mod steps_route {
        use std::collections::HashMap;

        use crate::config::Config;
        use crate::state::AppState;

        use super::*;

        fn state_with_dagster(server_uri: &str) -> AppState {
            let mut env = HashMap::new();
            env.insert("DAGSTER_URL".to_owned(), format!("{server_uri}/graphql"));
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        #[tokio::test]
        async fn steps_route_returns_steps_with_row_counts_from_a_real_captured_fixture() {
            let server = wiremock::MockServer::start().await;
            let body: Value = serde_json::from_str(include_str!(
                "../../../lakehouse-dagster/tests/fixtures/run_steps_captured_fixture.json"
            ))
            .expect("fixture parses");
            // F2.1 (PR #59 review): `run_steps` calls `pipeline_run_pipeline_name`
            // (a `pipelineRunOrError` lookup) BEFORE its own `runSteps` query so
            // the route can map the run's `pipelineName` back to a `pl-` id for
            // the scope check. Both queries share this mock server; without
            // a `pipelineRunOrError` response mounted the scope check 404s on
            // the first lookup and the `runSteps` happy path is never reached.
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "pipelineRunOrError",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineRunOrError": {
                        "__typename": "Run",
                        "pipelineName": "bronze_maintenance_job",
                    } }
                })))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = run_steps(
                State(state),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path(("bronze_maintenance_job".to_owned(), "r1".to_owned())),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let response_body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&response_body).expect("valid JSON");
            let steps = v["steps"].as_array().expect("steps array");
            assert_eq!(steps.len(), 1);
            assert_eq!(steps[0]["stepKey"], "run_bronze_maintenance");
            // The real fixture's status is "FAILURE" -> map_run_status ->
            // "failed", never the raw Dagster string.
            assert_eq!(steps[0]["status"], "failed");
            assert!(steps[0]["startMs"].is_number());
            assert_eq!(
                steps[0]["materializations"].as_array().unwrap().as_slice(),
                &[] as &[serde_json::Value]
            );
        }

        #[tokio::test]
        async fn steps_route_is_503_not_a_fabricated_empty_list_when_dagster_is_unreachable() {
            // No mock mounted at all -- every request to this MockServer's
            // address fails at the transport level once it is dropped, but
            // building the client against an address nothing listens on is
            // simpler and just as real.
            let state = state_with_dagster("http://127.0.0.1:1");
            let response = run_steps(
                State(state),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path(("bronze_maintenance_job".to_owned(), "r1".to_owned())),
            )
            .await;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
    }

    /// Plan 1c (R2, day-1): `POST /api/pipelines/runs/{runId}/retry` with
    /// `{"strategy":"selected","stepKeys":[...]}`. Three outcomes the
    /// route has to produce correctly:
    ///
    /// 1. unknown `stepKey` → 400, naming the FIRST unknown key (never
    ///    the caller's full list — that would echo untrusted input
    ///    back).
    /// 2. non-empty `stepKeys` matching real steps → the right
    ///    GraphQL mutation body (`launchRunReexecution` with a
    ///    `stepKeys` filter, parent config + parent/root run id), so
    ///    `Dagster` can clone only those steps.
    /// 3. empty / missing `stepKeys` → 400, the same message the
    ///    parser test asserts (`"requires a non-empty stepKeys
    ///    array"`).
    ///
    /// The handler does TWO GraphQL calls for the selected path: one
    /// to look up the parent run's `pipelineName`/`rootRunId`/
    /// `runConfig`, and one to launch the re-execution. The mocks
    /// below match on the operation name (`pipelineRunOrError` vs
    /// `launchRunReexecution`) so each query goes to its own response.
    mod retry_route {
        use std::collections::HashMap;

        use crate::config::Config;
        use crate::state::AppState;

        use super::*;

        fn state_with_dagster(server_uri: &str) -> AppState {
            let mut env = HashMap::new();
            env.insert("DAGSTER_URL".to_owned(), format!("{server_uri}/graphql"));
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        /// `selected` with a stepKey that does not belong to the parent
        /// run returns 400 naming the FIRST unknown key, so a typo at
        /// index 0 does not silently disappear when index 1 is valid.
        #[tokio::test]
        async fn selected_retry_returns_400_naming_first_unknown_step_key() {
            let server = wiremock::MockServer::start().await;
            // One mock covers BOTH lookups the route makes on the
            // Selected path: the precondition `pipelineRunOrError(runId:
            // $rid)` and the per-step `runOrError(runId:$rid)` query.
            // `body_string_contains` is byte-exact (case-sensitive) —
            // matching `OrError` (capital `O`, capital `E`) is the only
            // substring both GraphQL field names share, since
            // `pipelineRunOrError` has an upper-case `R` and `runOrError`
            // a lower-case one. The mock returns one body that contains
            // BOTH `pipelineRunOrError` AND `runOrError`, so both
            // `pointer(...)` lookups in `pipeline_run_status` and
            // `run_steps` find their field.
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains("OrError"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": {
                        "pipelineRunOrError": {
                            "__typename": "Run",
                            "runId": "r1",
                            "status": "FAILURE",
                            // F2.1 (PR #59 review): the run's `pipelineName`
                            // is what `enforce_run_id_pipeline_scope`
                            // reverse-maps back to a `pl-` id for the
                            // scope check; without it the lookup returns
                            // Ok(None) and the route 404s before the
                            // parser-level `selected` validator.
                            "pipelineName": "r1"
                        },
                        "runOrError": {
                            "__typename": "Run",
                            "runId": "r1",
                            "stepStats": [
                                { "stepKey": "extract" },
                                { "stepKey": "load" }
                            ]
                        }
                    }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = retry_run(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path("r1".to_owned()),
                Bytes::from_static(
                    br#"{"strategy":"selected","stepKeys":["extract","transform"]}"#,
                ),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            let message = v["error"].as_str().expect("error string");
            assert!(
                message.contains("transform") && message.contains("r1"),
                "400 must name the first unknown step key and the run id, got {message}"
            );
            // And it must NOT echo the rest of the caller's list back.
            assert!(
                !message.contains("extract"),
                "400 must not echo the other step keys, got {message}"
            );
        }

        /// `selected` with a valid step list issues the `launchRunReexecution`
        /// mutation, NOT `ReexecutionStrategy.SELECTED` (which does not
        /// exist on the `Dagster` side) and NOT `ReexecutionStrategy
        /// .ALL_STEPS` (which would re-run the whole job).
        #[tokio::test]
        async fn selected_retry_issues_launch_run_reexecution_with_step_keys_filter() {
            let server = wiremock::MockServer::start().await;

            // `run_steps` lookup for the parent run — three real keys so
            // "extract" and "transform" are both valid. The route calls
            // this FIRST (to validate the caller's `stepKeys`), then
            // calls `launch_reexecution_of_steps` which performs the
            // `pipelineRunOrError` lookup below. The mock matches the
            // `runOrError(runId:$rid)` field name (lower-case `r` —
            // `run_steps`'s GraphQL field) so the second mock below
            // owns every `pipelineRunOrError` query instead.
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "runOrError(runId:$rid)",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "runOrError": {
                        "__typename": "Run",
                        "runId": "r1",
                        "stepStats": [
                            { "stepKey": "extract" },
                            { "stepKey": "transform" },
                            { "stepKey": "load" }
                        ]
                    } }
                })))
                .mount(&server)
                .await;

            // `pipelineRunOrError` lookup — the parent config is an
            // object (`runConfig`) so `launch_reexecution_of_steps`
            // forwards it as a JSON object. `stepStats` is not read
            // here (only `pipelineName`/`rootRunId`/`runConfig` are
            // extracted from this response) but the field has to be
            // present so `Run` is the matching fragment. Match on the
            // GraphQL field name alone: `pipeline_run_status` sends
            // `pipelineRunOrError(runId:$rid)` (no whitespace) while
            // `launch_reexecution_of_steps::parent_lookup` sends
            // `pipelineRunOrError(runId: $rid)` (spaces around every
            // colon), and `body_string_contains` is a literal byte
            // substring, not a normalised AST match.
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "pipelineRunOrError",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineRunOrError": {
                        "__typename": "Run",
                        "runId": "r1",
                        "pipelineName": "refresh_lakehouse",
                        "rootRunId": "r1",
                        "runConfig": { "resources": { "lakehouse": { "config": { "path": "x" } } } },
                        "stepStats": [
                            { "stepKey": "extract" },
                            { "stepKey": "transform" },
                            { "stepKey": "load" }
                        ]
                    } }
                })))
                .mount(&server)
                .await;

            // `launchRunReexecution` mutation — `state.dagster.
            // launch_reexecution_of_steps` waits for this exact
            // operation name. The body must carry both the operation
            // name AND the `stepKeys` argument; a request that arrived
            // without the latter would be `ReexecutionStrategy.ALL_STEPS`
            // in disguise, and the wiremock matcher stack asserts the
            // call really did ask for the named keys. The GraphQL
            // variables key is `keys` (the query-side argument is
            // `stepKeys: $keys`), so the matcher looks for the
            // variables-side name.
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "launchRunReexecution",
                ))
                .and(wiremock::matchers::body_string_contains(
                    r#""keys":["extract","transform"]"#,
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "launchRunReexecution": {
                        "__typename": "LaunchRunSuccess", "run": { "runId": "r-new" }
                    } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = retry_run(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path("r1".to_owned()),
                Bytes::from_static(
                    br#"{"strategy":"selected","stepKeys":["extract","transform"]}"#,
                ),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "a valid selected retry must reach the launch mutation"
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert_eq!(v["id"], "r-new");
            assert_eq!(
                v["pipelineId"], "refresh_lakehouse",
                "BLD-26 (LH-BLD-15-03): retry must echo the real pipelineId, never an empty string"
            );
        }

        /// F2.1 (PR #59 review): `selected` without `stepKeys` now 404s before
        /// the parser, because the route resolves `runId -> pipelineName`
        /// for the scope check FIRST and the wiremock fixture does not
        /// name a `Run`. Pre-fix the same body returned 400 from the
        /// parser (no Dagster call at all). The parser-level 400 is
        /// still pinned by [`parse_retry_request`]'s own unit tests
        /// in this file at `routes/pipelines.rs:4378` and `:4395`
        /// (the parser itself is defined at `routes/pipelines.rs:3871`).
        #[tokio::test]
        async fn selected_retry_without_step_keys_returns_404_before_calling_dagster() {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineRunOrError": { "__typename": "NotFound" } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = retry_run(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path("r1".to_owned()),
                Bytes::from_static(br#"{"strategy":"selected"}"#),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "the scope check now runs first; an unknown run id is 404"
            );
        }

        /// PR #57 review (NIT) F1.10: `selected` against a run that
        /// `Dagster` does not know returns 404, not 400. Pre-fix the
        /// route went straight to the per-step-key check, where every
        /// requested key was "not a step of run" because the run's
        /// own `stepStats` is empty — the caller got a confusing 400
        /// that named one of the requested keys instead of the
        /// absent run. The fix adds a precondition
        /// `pipeline_run_status` lookup and returns 404 when it
        /// reports `Ok(None)` — `run_steps`'s `Ok(EmptyVec)` posture
        /// for the same condition stays in place for other callers.
        #[tokio::test]
        async fn selected_retry_returns_404_when_the_run_does_not_exist() {
            let server = wiremock::MockServer::start().await;
            // Precondition lookup: `pipelineRunOrError` for `r1`
            // returns `RunNotFoundError`. The route calls this BEFORE
            // the per-step check, so this mock fires (and only this
            // mock fires — the run_steps lookup never happens).
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "pipelineRunOrError(runId:$rid)",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineRunOrError": {
                        "__typename": "RunNotFoundError",
                        "message": "Pipeline run r1 could not be found."
                    } }
                })))
                .expect(1)
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = retry_run(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path("r1".to_owned()),
                Bytes::from_static(br#"{"strategy":"selected","stepKeys":["extract"]}"#),
            )
            .await;
            // MUTATION (revert the `Ok(None) => 404` branch in
            // `retry_run`): the precondition `pipeline_run_status`
            // lookup disappears, the route falls into the per-step
            // check, the requested `extract` key is "unknown" (the
            // run has no steps), and the response is 400. The
            // mutation test (`selected_retry_returns_400_...` below)
            // is the literal evidence.
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "a selected retry against a missing run is a 404 — \
                 the run is the missing resource, not the steps"
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            let message = v["error"].as_str().expect("error string");
            assert!(
                message.contains("r1"),
                "the 404 must name the absent run id, got {message}"
            );
        }

        /// F2.7 SENTINEL: `launchRunReexecution` returning a Dagster-side
        /// `PythonError` with a UNIQUE sentinel text MUST surface as a
        /// 409 with the fixed body string `"orchestrator refused the
        /// re-execution"` and MUST NOT carry Dagster's own message
        /// anywhere in the response body. The dagster crate's
        /// `tracing::warn!` is the only place the upstream text is
        /// recorded.
        #[tokio::test]
        async fn retry_returns_409_with_fixed_body_when_dagster_returns_python_error() {
            const SENTINEL: &str = "RETRY_REFUSAL_SENTINEL_ABCDEF";
            let server = wiremock::MockServer::start().await;
            // `retry_run` on the All path: precondition
            // `pipeline_run_status` for `r1` returns a `Run`, then the
            // `launchRunReexecution` mutation returns
            // `PythonError` with the unique sentinel.
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "pipelineRunOrError",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineRunOrError": {
                        "__typename": "Run",
                        "pipelineName": "ingest_job"
                    } }
                })))
                .expect(1)
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "launchRunReexecution",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "launchRunReexecution": {
                        "__typename": "PythonError",
                        "message": format!("Could not relaunch the run — {SENTINEL}")
                    } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = retry_run(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path("r1".to_owned()),
                Bytes::from_static(br"{}"),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::CONFLICT,
                "PythonError on retry MUST be a 409 (Refused -> 409)",
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let body_text = std::str::from_utf8(&body).unwrap_or("");
            // F2.7 SENTINEL: Dagster's own `message` MUST NOT be in the
            // response body, anywhere.
            assert!(
                !body_text.contains(SENTINEL),
                "Dagster's PythonError message MUST NOT be forwarded anywhere in the body, got {body_text}"
            );
            let parsed: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert_eq!(
                parsed["error"], "orchestrator refused the re-execution",
                "retry refusal body MUST be the fixed classified string",
            );
        }

        /// F2.7 SENTINEL: `launchRunReexecution` returning
        /// `RunNotFoundError` MUST surface as a 404 with the FIXED body
        /// `"orchestrator refused the re-execution"` and MUST NOT carry
        /// the upstream typename/message anywhere in the body.
        #[tokio::test]
        async fn retry_returns_404_with_fixed_body_when_dagster_reports_run_not_found() {
            const SENTINEL: &str = "RUN_NOT_FOUND_REFUSAL_SENTINEL_555";
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "pipelineRunOrError",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineRunOrError": {
                        "__typename": "Run",
                        "pipelineName": "ingest_job"
                    } }
                })))
                .expect(1)
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "launchRunReexecution",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "launchRunReexecution": {
                        "__typename": "RunNotFoundError",
                        "message": format!("Pipeline run {SENTINEL} could not be found.")
                    } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = retry_run(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path("r1".to_owned()),
                Bytes::from_static(br"{}"),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "RunNotFoundError on retry MUST be a 404",
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let body_text = std::str::from_utf8(&body).unwrap_or("");
            assert!(
                !body_text.contains(SENTINEL),
                "Dagster's RunNotFoundError message MUST NOT be forwarded anywhere in the body, got {body_text}"
            );
            let parsed: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert_eq!(
                parsed["error"], "orchestrator refused the re-execution",
                "retry not-found body MUST be the fixed classified string",
            );
        }

        /// `DATA-61` (#501 review, round 1 (R4)): a re-run of a file load is
        /// refused with one sentence — whatever the strategy — and nothing is
        /// launched. The upload's own "Load" is the way to load a file again,
        /// because it runs the checks a re-run would skip.
        #[tokio::test]
        async fn a_rerun_of_a_file_load_is_refused_with_a_sentence_and_launches_nothing() {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "pipelineRunOrError",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineRunOrError": {
                        "__typename": "Run",
                        "runId": "r1",
                        "status": "FAILURE",
                        "pipelineName": "file_ingest_job"
                    } }
                })))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "launchRunReexecution",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "launchRunReexecution": {
                        "__typename": "LaunchRunSuccess", "run": { "runId": "r-new" }
                    } }
                })))
                .expect(0)
                .mount(&server)
                .await;

            for body in [
                &br"{}"[..],
                &br#"{"strategy":"fromFailure"}"#[..],
                &br#"{"strategy":"selected","stepKeys":["load"]}"#[..],
            ] {
                let state = state_with_dagster(&server.uri());
                let response = retry_run(
                    State(state),
                    Some(Extension(fixture_unrestricted_principal())),
                    HeaderMap::new(),
                    Path("r1".to_owned()),
                    Bytes::from_static(body),
                )
                .await;
                assert_eq!(
                    response.status(),
                    StatusCode::CONFLICT,
                    "a file load is not re-run from Pipelines, whatever the body"
                );
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .expect("collect body");
                let parsed: Value = serde_json::from_slice(&bytes).expect("valid JSON");
                assert_eq!(parsed["error"], FILE_LOAD_NOT_RERUN);
            }
            let requests = server.received_requests().await.expect("request log");
            for request in &requests {
                let body = String::from_utf8_lossy(&request.body);
                assert!(
                    !body.contains("launchRunReexecution") && !body.contains("runOrError(runId"),
                    "nothing was asked beyond the job name, got {body}"
                );
            }
        }

        /// `DATA-61` (#501 review, round 1 (R4)): the guard shuts out no other
        /// job — a connector's load is re-run as it was.
        #[tokio::test]
        async fn a_rerun_of_another_job_still_launches() {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "pipelineRunOrError",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineRunOrError": {
                        "__typename": "Run",
                        "runId": "r1",
                        "status": "FAILURE",
                        "pipelineName": "ingest_job"
                    } }
                })))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "launchRunReexecution",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "launchRunReexecution": {
                        "__typename": "LaunchRunSuccess", "run": { "runId": "r-new" }
                    } }
                })))
                .expect(1)
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = retry_run(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path("r1".to_owned()),
                Bytes::from_static(br"{}"),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let parsed: Value = serde_json::from_slice(&bytes).expect("valid JSON");
            assert_eq!(parsed["id"], "r-new");
        }
    }

    /// Plan 1c (R2, day-1): `GET /api/pipelines/{id}/runs/steps` — the
    /// runs × steps matrix. Three things to prove:
    ///
    /// F2.7 SENTINEL: `cancel_run` (`POST /api/pipelines/runs/{runId}/cancel`)
    /// is the third caller of `dagster_mutation_failure`. Dagster's
    /// `TerminateRunFailure` text MUST NOT reach the response body.
    mod cancel_route {
        use std::collections::HashMap;

        use crate::config::Config;
        use crate::state::AppState;

        use super::*;

        fn state_with_dagster(server_uri: &str) -> AppState {
            let mut env = HashMap::new();
            env.insert("DAGSTER_URL".to_owned(), format!("{server_uri}/graphql"));
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        #[tokio::test]
        async fn cancel_returns_409_with_fixed_body_when_dagster_returns_terminate_run_failure() {
            const SENTINEL: &str = "CANCEL_REFUSAL_SENTINEL_QQQ999";
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "pipelineRunOrError",
                ))
                // The `started_at` lookup: returns a `Run` so the
                // cancel path proceeds past the precondition.
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineRunOrError": {
                        "__typename": "Run",
                        "pipelineName": "ingest_job"
                    } }
                })))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains("terminateRun"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "terminateRun": {
                        "__typename": "TerminateRunFailure",
                        "message": format!("Run cannot be cancelled — {SENTINEL}")
                    } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = cancel_run(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path("r1".to_owned()),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::CONFLICT,
                "TerminateRunFailure MUST be a 409 (Refused -> 409)",
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let body_text = std::str::from_utf8(&body).unwrap_or("");
            assert!(
                !body_text.contains(SENTINEL),
                "Dagster's TerminateRunFailure message MUST NOT be forwarded anywhere in the body, got {body_text}"
            );
            let parsed: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert_eq!(
                parsed["error"], "orchestrator refused the mutation",
                "cancel refusal body MUST be the fixed classified string",
            );
        }

        #[tokio::test]
        async fn cancel_returns_404_with_fixed_body_when_dagster_reports_run_not_found() {
            const SENTINEL: &str = "CANCEL_NOT_FOUND_SENTINEL_777";
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "pipelineRunOrError",
                ))
                // The `pipeline_run_pipeline_name` precondition: returns a
                // `Run` so the cancel path proceeds past the scope check
                // (matching the 409 case above — the precondition mock
                // has to be present for `terminateRun` to fire).
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineRunOrError": {
                        "__typename": "Run",
                        "pipelineName": "ingest_job"
                    } }
                })))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains("terminateRun"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "terminateRun": {
                        "__typename": "RunNotFoundError",
                        "message": format!("Pipeline run {SENTINEL} could not be found.")
                    } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = cancel_run(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path("r1".to_owned()),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "RunNotFoundError MUST be a 404",
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let body_text = std::str::from_utf8(&body).unwrap_or("");
            assert!(
                !body_text.contains(SENTINEL),
                "Dagster's RunNotFoundError message MUST NOT be forwarded anywhere in the body, got {body_text}"
            );
            let parsed: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert_eq!(
                parsed["error"], "orchestrator refused the mutation",
                "cancel not-found body MUST be the fixed classified string",
            );
        }

        /// PR #80 review BLOCKER 1: the runId scope check's own error
        /// branch answered `js_error(err)`. This pins the fixed body.
        ///
        /// The upstream failure is produced by a body that is not valid
        /// JSON (carrying a distinctive upstream-only text), NOT by a
        /// top-level GraphQL `errors` array: `pipeline_run_pipeline_name`
        /// reads `/data/pipelineRunOrError` and returns `Ok(None)` when
        /// it is absent, so a GraphQL `errors` array takes the helper's
        /// "run not found" 404 branch
        /// (`lakehouse_dagster/src/lib.rs`, `pipeline_run_pipeline_name`).
        /// An unparsable body is the only way to reach the 503 branch,
        /// and it is also the branch whose detail is a class of upstream
        /// text the caller must never see.
        #[tokio::test]
        async fn cancel_returns_503_with_fixed_body_when_the_scope_lookup_body_is_unparsable() {
            const SENTINEL: &str = "SECRET-UPSTREAM-TEXT";
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .insert_header("content-type", "text/plain")
                        .set_body_string(format!("<html>gateway said {SENTINEL}</html>")),
                )
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = cancel_run(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path("r1".to_owned()),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "a failed run-scope lookup MUST be a 503",
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let body_text = std::str::from_utf8(&body).expect("utf-8");
            assert!(
                !body_text.contains(SENTINEL),
                "the orchestrator's own text MUST NOT be forwarded anywhere in the body, got {body_text}"
            );
            let parsed: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert_eq!(
                parsed,
                json!({ "error": "orchestrator error" }),
                "the scope-lookup 503 body MUST be exactly the fixed classified object, got {parsed}",
            );
        }
    }

    /// 1. A happy-path matrix response carries both runs and their
    ///    `steps` arrays.
    /// 2. A step with no `endTime` (or no `startTime`) carries
    ///    `"durationMs": null`, NOT a fabricated `0`.
    /// 3. The route matches BEFORE `{runId}/steps` — the path
    ///    `/api/pipelines/{id}/runs/steps` MUST be handled here, not
    ///    by [`run_steps`] interpreting "steps" as a Dagster run id
    ///    (the route registration order in `routes/mod.rs::pipelines_router`
    ///    is what enforces this; the test pins the behaviour).
    mod runs_step_matrix_route {
        use std::collections::HashMap;

        use crate::config::Config;
        use crate::state::AppState;

        use super::*;

        fn state_with_dagster(server_uri: &str) -> AppState {
            let mut env = HashMap::new();
            env.insert("DAGSTER_URL".to_owned(), format!("{server_uri}/graphql"));
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        #[tokio::test]
        async fn matrix_route_returns_runs_and_per_step_stats_from_one_call() {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains("stepStats"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "runsOrError": { "__typename": "Runs", "results": [
                        { "runId": "r1", "status": "SUCCESS",
                          "startTime": 1.0,
                          "stepStats": [
                              { "stepKey": "extract", "status": "SUCCESS",
                                "startTime": 1.0, "endTime": 2.0 },
                              { "stepKey": "load", "status": "SUCCESS",
                                "startTime": 2.0, "endTime": 3.0 }
                          ] },
                        { "runId": "r2", "status": "FAILURE",
                          "startTime": 10.0,
                          "stepStats": [
                              { "stepKey": "extract", "status": "FAILURE",
                                "startTime": 10.0, "endTime": 11.0 }
                          ] }
                    ] } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = runs_step_matrix(
                State(state),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path("refresh_lakehouse".to_owned()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert!(v["unavailable"].is_null());
            let runs = v["runs"].as_array().expect("runs array");
            assert_eq!(runs.len(), 2);
            assert_eq!(runs[0]["id"], "r1");
            assert_eq!(runs[0]["status"], "completed");
            // 3.0 - 2.0 = 1.0 second = 1000 ms (per-step duration).
            assert_eq!(runs[0]["steps"][1]["durationMs"], 1000);
            assert_eq!(runs[1]["steps"][0]["status"], "failed");
        }

        /// A step with `endTime: null` (one `Dagster` never reported a
        /// completion timestamp for) carries `durationMs: null` — never
        /// a fabricated `0`, which would read as "ran instantly" rather
        /// than "never finished".
        #[tokio::test]
        async fn matrix_route_reports_null_duration_for_a_step_that_never_started() {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains("stepStats"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "runsOrError": { "__typename": "Runs", "results": [
                        { "runId": "r1", "status": "STARTED",
                          "startTime": 1.0,
                          "stepStats": [
                              { "stepKey": "extract", "status": "SUCCESS",
                                "startTime": 1.0, "endTime": 2.0 },
                              { "stepKey": "load", "status": "QUEUED",
                                "startTime": null, "endTime": null }
                          ] }
                    ] } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = runs_step_matrix(
                State(state),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path("refresh_lakehouse".to_owned()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            let queued_step = &v["runs"][0]["steps"][1];
            assert_eq!(queued_step["status"], "queued");
            assert!(
                queued_step["durationMs"].is_null(),
                "a never-started step must report null durationMs, got {queued_step}"
            );
        }

        /// PR #57 review (NIT) F1.10: the matrix-vs-`run_steps` route
        /// resolution is pinned by the integration test in
        /// `tests/pipeline_routing.rs::both_paths_resolve_to_their_own_handler`,
        /// which drives the real `routes::router` (not just
        /// `runs_step_matrix` in a hand-built state) for both the
        /// `{id}/runs/steps` literal path and an `{id}/runs/{runId}/steps`
        /// path with a real run id — the test that proves the literal
        /// path reaches the matrix handler and a real-run-id path
        /// reaches `run_steps`. The in-crate focused call to
        /// `runs_step_matrix` here is no longer the pinning test
        /// (calling the handler directly bypasses the router, so the
        /// assertion above proved nothing about routing); the
        /// integration test is.
        #[tokio::test]
        async fn matrix_route_returns_a_well_shaped_body_for_a_valid_path() {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains("stepStats"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "runsOrError": { "__typename": "Runs", "results": [] } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = runs_step_matrix(
                State(state),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path("refresh_lakehouse".to_owned()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            // The matrix handler returns `{ runs, unavailable }`; the
            // `run_steps` handler returns `{ steps }`. The shape assertion
            // catches a regression that re-routes the matrix to `run_steps`
            // (or vice versa) — the body would have `steps` (or `runs`) but
            // not both, and the missing key would surface here.
            assert!(
                v["runs"].is_array(),
                "matrix body must carry `runs`, got {v:?}"
            );
            assert!(
                v["unavailable"].is_null(),
                "matrix body must carry `unavailable` (null on success)"
            );
        }

        /// F2.7 SENTINEL: a top-level GraphQL `errors` array carrying
        /// `PythonError.message` MUST NOT appear in the matrix body's
        /// `unavailable` field. The dagster crate logs the detail at the
        /// crate boundary; the route body's `unavailable` is the FIXED
        /// string `"Error: orchestrator error"`.
        #[tokio::test]
        async fn matrix_route_returns_fixed_unavailable_when_dagster_errors_array_is_present() {
            const SENTINEL: &str = "MATRIX_GRAPHQL_ERRORS_SENTINEL_555000";
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "errors": [
                        { "message": format!("repository not loaded — {SENTINEL}"),
                          "path": ["runsOrError"] }
                    ]
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = runs_step_matrix(
                State(state),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path("refresh_lakehouse".to_owned()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let body_str = std::str::from_utf8(&body_bytes).expect("utf-8");
            assert!(
                !body_str.contains(SENTINEL),
                "GraphQL `errors[].message` MUST NOT be forwarded into the matrix body, got {body_str}"
            );
            let v: Value = serde_json::from_slice(&body_bytes).expect("valid JSON");
            assert!(
                v["runs"].as_array().expect("runs array").is_empty(),
                "the GraphQL-errored matrix returns empty `runs`"
            );
            assert_eq!(
                v["unavailable"], "Error: orchestrator error",
                "matrix body MUST carry the fixed classified `unavailable` string"
            );
        }
    }

    /// WS4 item C4 — `GET /api/pipelines/{id}/runs/{runId}/logs?cursor=`,
    /// against Phase A's real captured `run_logs` fixture, and the bounded-
    /// page-size guarantee the brief's "log streaming must not leak" risk
    /// item requires.
    mod logs_route {
        use std::collections::HashMap;

        use crate::config::Config;
        use crate::state::AppState;

        use super::*;

        fn state_with_dagster(server_uri: &str) -> AppState {
            let mut env = HashMap::new();
            env.insert("DAGSTER_URL".to_owned(), format!("{server_uri}/graphql"));
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        #[tokio::test]
        async fn logs_route_returns_lines_and_cursor_from_a_real_captured_fixture() {
            let server = wiremock::MockServer::start().await;
            let body: Value = serde_json::from_str(include_str!(
                "../../../lakehouse-dagster/tests/fixtures/run_logs_captured_fixture.json"
            ))
            .expect("fixture parses");
            // F2.1 (PR #59 review): same rationale as
            // `steps_route_returns_steps_with_row_counts_from_a_real_captured_fixture`
            // — `run_logs` resolves the run's `pipelineName` before its
            // `logsForRun` query so the scope check has a `pl-` id to feed
            // `in_scope`.
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "pipelineRunOrError",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineRunOrError": {
                        "__typename": "Run",
                        "pipelineName": "bronze_maintenance_job",
                    } }
                })))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = run_logs(
                State(state),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path(("bronze_maintenance_job".to_owned(), "r1".to_owned())),
                Query(LogsQuery {
                    cursor: None,
                    limit: None,
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let response_body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&response_body).expect("valid JSON");
            let lines = v["lines"].as_array().expect("lines array");
            assert_eq!(lines.len(), 15);
            assert_eq!(
                v["cursor"],
                "eyJ0eXBlIjogIlNUT1JBR0VfSUQiLCAidmFsdWUiOiA0Nn0="
            );
            // Real fixture's first event is a RunEnqueuedEvent with an
            // empty message -- confirms the ts is parsed from the STRING
            // timestamp, not left as a string or dropped.
            assert!(lines[0]["ts"].is_number());
        }

        /// The size-bounding decision the brief's "log streaming must not
        /// leak" risk item requires: a caller-supplied `?limit=` far above
        /// the fixed ceiling is CLAMPED before it ever reaches
        /// `state.dagster.run_logs`, not passed through.
        #[tokio::test]
        async fn logs_route_paginates_via_cursor_and_bounds_page_size() {
            let server = wiremock::MockServer::start().await;
            // F2.1 (PR #59 review): scope check looks up `pipelineRunOrError`
            // first; the body-content matcher keys on the `logsForRun` query
            // so it does NOT swallow the `pipelineRunOrError` lookup.
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "pipelineRunOrError",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineRunOrError": {
                        "__typename": "Run",
                        "pipelineName": "bronze_maintenance_job",
                    } }
                })))
                .mount(&server)
                .await;
            // Responder inspects the request body itself and asserts the
            // `limit` variable Dagster actually received is clamped -- a
            // real assertion on the outbound GraphQL request, not just on
            // the response.
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(move |req: &wiremock::Request| {
                    let parsed: Value = serde_json::from_slice(&req.body).expect("valid JSON body");
                    let limit = parsed["variables"]["limit"]
                        .as_u64()
                        .expect("limit variable present");
                    assert!(
                        limit <= u64::from(MAX_LOG_LINES_PER_PAGE),
                        "requested limit {limit} was not clamped to {MAX_LOG_LINES_PER_PAGE}"
                    );
                    let cursor = parsed["variables"]["after"].as_str();
                    assert_eq!(
                        cursor,
                        Some("prior-page-cursor"),
                        "the caller's cursor must be forwarded verbatim, not re-encoded"
                    );
                    wiremock::ResponseTemplate::new(200).set_body_json(json!({
                        "data": { "logsForRun": { "__typename": "EventConnection",
                            "events": [], "cursor": "next-page-cursor", "hasMore": false } }
                    }))
                })
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = run_logs(
                State(state),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path(("bronze_maintenance_job".to_owned(), "r1".to_owned())),
                Query(LogsQuery {
                    cursor: Some("prior-page-cursor".to_owned()),
                    limit: Some(100_000), // far above MAX_LOG_LINES_PER_PAGE
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let response_body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&response_body).expect("valid JSON");
            assert_eq!(v["cursor"], "next-page-cursor");
        }

        #[tokio::test]
        async fn logs_route_404s_for_a_real_not_found_run_message() {
            let server = wiremock::MockServer::start().await;
            // The real, live-verified `RunNotFoundError` message text
            // (queried against this repository's own Dagster 1.13.20
            // stack with a bogus runId): `DgError::Server` carries the
            // `message` field, NOT the `__typename`, so this route's own
            // not-found match must key on this real substring.
            //
            // F2.1 (PR #59 review): the same response doubles for the
            // `pipelineRunOrError` lookup. The lookup sees no
            // `data.pipelineRunOrError` key and returns Ok(None), so the
            // scope check 404s FIRST — the test's expected 404 now
            // comes from the scope check, not from the route's own
            // not-found match on `run_logs`. Either way, the observable
            // status is 404.
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "logsForRun": { "__typename": "RunNotFoundError",
                        "message": "Pipeline run bogus-run-id could not be found." } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = run_logs(
                State(state),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path((
                    "bronze_maintenance_job".to_owned(),
                    "bogus-run-id".to_owned(),
                )),
                Query(LogsQuery {
                    cursor: None,
                    limit: None,
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }

        #[tokio::test]
        async fn logs_route_is_503_not_a_fabricated_empty_list_when_dagster_returns_a_python_error()
        {
            let server = wiremock::MockServer::start().await;
            // F2.1 (PR #59 review): scope check fires first, the body matcher
            // keys on the `logsForRun` query so it doesn't swallow the
            // `pipelineRunOrError` lookup. The lookup succeeds (so the route
            // reaches its own `run_logs` call), which then sees the
            // `PythonError` body the second mock returns and surfaces 503.
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "pipelineRunOrError",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineRunOrError": {
                        "__typename": "Run",
                        "pipelineName": "bronze_maintenance_job",
                    } }
                })))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "logsForRun": { "__typename": "PythonError",
                        "message": "boom: unrelated internal Dagster failure" } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = run_logs(
                State(state),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path(("bronze_maintenance_job".to_owned(), "r1".to_owned())),
                Query(LogsQuery {
                    cursor: None,
                    limit: None,
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
    }

    /// WS4 item D3 — `POST /api/pipelines` validates every `transforms`
    /// entry through `transform_grammar::parse_transform` before writing
    /// anything, exercised against a real Postgres so the "writes nothing"
    /// half of the assertion is real, not just an in-memory claim.
    mod create_route {
        use lakehouse_test_support as _;

        use crate::config::Config;
        use crate::state::AppState;

        use super::super::*;
        use super::{
            fixture_admin_no_tenant_principal, fixture_member_principal, fixture_user_principal,
        };

        fn database_url_for(pool: &sqlx::PgPool) -> String {
            let options = pool.connect_options();
            format!(
                "postgres://{}:postgres@{}:{}/{}",
                options.get_username(),
                options.get_host(),
                options.get_port(),
                options
                    .get_database()
                    .expect("#[sqlx::test] always targets a named database")
            )
        }

        fn state_for(pool: &sqlx::PgPool) -> AppState {
            let mut env = std::collections::HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            // BLD-1 part 1 / D4: a bronze input is compiled through the catalog
            // database, so a state that builds bronze pipelines names it the way
            // compose does (`ICEBERG_QUERY_DB`).
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        /// A `POST /api/pipelines` body with an unparseable `transforms`
        /// entry (`"filter(1=1; DROP TABLE x)"` — not `<ident> <op>
        /// '<literal>'`) returns 400 naming WHICH entry failed (by index,
        /// never the entry's own text — see [`create`]'s doc comment), and
        /// writes NOTHING to `pipeline_definition`: a direct query for a
        /// row with this name finds none.
        #[sqlx::test(migrations = "../../migrations")]
        async fn create_pipeline_rejects_an_unparseable_transform_with_400(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let name = format!("create-route-test-{}", uuid::Uuid::new_v4());
            let body = Bytes::from(
                serde_json::to_vec(&json!({
                    "name": name,
                    "kind": "batch",
                    "sourceZone": "bronze",
                    "sourceTable": "t",
                    "transforms": ["filter(1=1; DROP TABLE x)"],
                    "targetZone": "silver",
                    "targetTable": "t",
                    "schedule": "manual",
                }))
                .expect("serialize"),
            );

            let err = create(
                State(state),
                Extension(fixture_user_principal()),
                HeaderMap::new(),
                body,
            )
            .await
            .unwrap_err();
            assert_eq!(err.0.status(), 400);
            let message = err.0.to_string();
            assert!(
                message.contains("transforms[0]"),
                "error must name which transform failed by index: {message:?}"
            );
            assert!(
                !message.contains("DROP TABLE"),
                "error must not echo the untrusted payload text: {message:?}"
            );

            let row: Option<(String,)> =
                sqlx::query_as("SELECT id FROM pipeline_definition WHERE name = $1")
                    .bind(&name)
                    .fetch_optional(&pool)
                    .await
                    .expect("query should succeed");
            assert!(
                row.is_none(),
                "an invalid transform must write nothing to pipeline_definition"
            );
        }

        /// BLD-19: `serving` is the Gold zone the catalog lists, so a
        /// pipeline created with that target is stored verbatim. The stored
        /// `pipeline_definition.target` is what Dagster reads to pick the
        /// `ClickHouse` database, so this is the value that matters.
        #[sqlx::test(migrations = "../../migrations")]
        async fn create_stores_a_serving_target_as_serving(pool: sqlx::PgPool) {
            lakehouse_store::uploads::claim_table(
                &pool,
                super::SEED_TENANT.parse().unwrap(),
                "orders",
                "upload-bld19-serving",
            )
            .await
            .expect("claim the bronze source table");
            let name = format!("create-serving-test-{}", uuid::Uuid::new_v4());
            let body = Bytes::from(
                serde_json::to_vec(&json!({
                    "name": name,
                    "kind": "batch",
                    "sourceZone": "bronze",
                    "sourceTable": "orders",
                    "transforms": [],
                    "targetZone": "serving",
                    "targetTable": "mart_bld19_serving",
                    "schedule": "manual",
                }))
                .expect("serialize"),
            );
            let (_, ApiJson(created)) = create(
                State(state_for(&pool)),
                Extension(super::fixture_member_principal()),
                HeaderMap::new(),
                body,
            )
            .await
            .expect("a serving target is accepted");
            assert_eq!(created.target, "serving.mart_bld19_serving");
            let row: (String,) =
                sqlx::query_as("SELECT target FROM pipeline_definition WHERE id = $1")
                    .bind(&created.id)
                    .fetch_one(&pool)
                    .await
                    .expect("query the stored target");
            assert_eq!(row.0, "serving.mart_bld19_serving");
        }

        /// BLD-19: an older client (or script) still sending `gold` gets
        /// its pipeline stored as `serving` — never as an orphan `gold`
        /// database that the catalog and lineage do not list.
        #[sqlx::test(migrations = "../../migrations")]
        async fn create_normalizes_a_legacy_gold_target_to_serving(pool: sqlx::PgPool) {
            lakehouse_store::uploads::claim_table(
                &pool,
                super::SEED_TENANT.parse().unwrap(),
                "orders",
                "upload-bld19-gold",
            )
            .await
            .expect("claim the bronze source table");
            let name = format!("create-gold-test-{}", uuid::Uuid::new_v4());
            let body = Bytes::from(
                serde_json::to_vec(&json!({
                    "name": name,
                    "kind": "batch",
                    "sourceZone": "bronze",
                    "sourceTable": "orders",
                    "transforms": [],
                    "targetZone": "gold",
                    "targetTable": "mart_bld19_gold",
                    "schedule": "manual",
                }))
                .expect("serialize"),
            );
            let (_, ApiJson(created)) = create(
                State(state_for(&pool)),
                Extension(super::fixture_member_principal()),
                HeaderMap::new(),
                body,
            )
            .await
            .expect("a legacy gold target must be accepted as serving");
            assert_eq!(created.target, "serving.mart_bld19_gold");
            let row: (String,) =
                sqlx::query_as("SELECT target FROM pipeline_definition WHERE id = $1")
                    .bind(&created.id)
                    .fetch_one(&pool)
                    .await
                    .expect("query the stored target");
            assert_eq!(row.0, "serving.mart_bld19_gold");
        }

        /// BLD-33: the new inputs/steps form normalises a raw `gold` input
        /// zone and target zone to `serving` at the create boundary too.
        #[sqlx::test(migrations = "../../migrations")]
        async fn create_normalizes_gold_inputs_and_target_to_serving(pool: sqlx::PgPool) {
            let name = format!("create-gold-new-form-{}", uuid::Uuid::new_v4());
            let body = Bytes::from(
                serde_json::to_vec(&json!({
                    "name": name,
                    "kind": "batch",
                    "inputs": [{"name": "orders", "zone": "gold", "table": "orders"}],
                    "steps": [{"name": "copied", "kind": "sql", "sql": "SELECT * FROM orders"}],
                    "targetZone": "gold",
                    "targetTable": "mart_bld33_gold_new",
                    "schedule": "manual",
                }))
                .expect("serialize"),
            );
            let (_, ApiJson(created)) = create(
                State(state_for(&pool)),
                Extension(fixture_admin_no_tenant_principal()),
                HeaderMap::new(),
                body,
            )
            .await
            .expect("a legacy gold input and target must be accepted as serving");
            assert_eq!(created.target, "serving.mart_bld33_gold_new");
            let definition = pipelines::get_definition(&pool, &created.id)
                .await
                .expect("get_definition")
                .expect("the row exists");
            assert_eq!(definition.inputs[0].zone, "serving");
            assert_eq!(definition.target_zone, "serving");
        }

        /// BLD-33: an unknown target or input zone is refused with the
        /// closed-set fixed sentence (and the `inputs[i]` path), and nothing
        /// is stored.
        #[sqlx::test(migrations = "../../migrations")]
        async fn create_refuses_unknown_target_and_input_zones(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let bad_target = format!("create-bad-target-{}", uuid::Uuid::new_v4());
            let body = Bytes::from(
                serde_json::to_vec(&json!({
                    "name": bad_target,
                    "kind": "batch",
                    "sourceZone": "silver",
                    "sourceTable": "orders",
                    "transforms": [],
                    "targetZone": "lake",
                    "targetTable": "mart_bld33_bad_target",
                    "schedule": "manual",
                }))
                .expect("serialize"),
            );
            let err = create(
                State(state.clone()),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                body,
            )
            .await
            .expect_err("an unknown target zone must be refused");
            assert_eq!(err.0.status(), 400);
            assert_eq!(err.0.to_string(), authored_pipelines::TARGET_ZONE_REFUSED);
            let stored: Option<(String,)> =
                sqlx::query_as("SELECT id FROM pipeline_definition WHERE name = $1")
                    .bind(&bad_target)
                    .fetch_optional(&pool)
                    .await
                    .expect("query pipeline_definition");
            assert!(stored.is_none(), "a refused target zone writes nothing");

            let bad_input = format!("create-bad-input-{}", uuid::Uuid::new_v4());
            let body = Bytes::from(
                serde_json::to_vec(&json!({
                    "name": bad_input,
                    "kind": "batch",
                    "inputs": [{"name": "orders", "zone": "lake", "table": "orders"}],
                    "steps": [{"name": "copied", "kind": "sql", "sql": "SELECT * FROM orders"}],
                    "targetZone": "silver",
                    "targetTable": "mart_bld33_bad_input",
                    "schedule": "manual",
                }))
                .expect("serialize"),
            );
            let err = create(
                State(state),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                body,
            )
            .await
            .expect_err("an unknown input zone must be refused");
            assert_eq!(err.0.status(), 400);
            assert_eq!(
                err.0.to_string(),
                format!("inputs[0]: {}", authored_pipelines::INPUT_ZONE_REFUSED)
            );
            let stored: Option<(String,)> =
                sqlx::query_as("SELECT id FROM pipeline_definition WHERE name = $1")
                    .bind(&bad_input)
                    .fetch_optional(&pool)
                    .await
                    .expect("query pipeline_definition");
            assert!(stored.is_none(), "a refused input zone writes nothing");
        }
    }

    /// BLD-13 — `POST /api/pipelines/generate` now runs the same checks
    /// `create` runs. A draft is refused before a row is written, and a
    /// valid one stores the compiled definition, not two empty arrays.
    mod generate_route {
        use wiremock::matchers::{body_string_contains, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use lakehouse_test_support as _;

        use crate::config::Config;
        use crate::state::AppState;

        use super::*;

        fn database_url_for(pool: &sqlx::PgPool) -> String {
            let options = pool.connect_options();
            format!(
                "postgres://{}:postgres@{}:{}/{}",
                options.get_username(),
                options.get_host(),
                options.get_port(),
                options
                    .get_database()
                    .expect("#[sqlx::test] always targets a named database"),
            )
        }

        /// An [`AppState`] on the test database. `catalog_tenant`, when
        /// given, is the tenant that owns the shared catalog: a generated
        /// draft reads an unclaimed Silver table, which only that tenant
        /// may reach. Leaving it out makes the author's own tenant (a
        /// non-catalog one) unable to read that table — the save-time gate
        /// then refuses the draft.
        fn state_for(pool: &sqlx::PgPool, catalog_tenant: Option<&str>) -> AppState {
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            env.insert("CH_URL".to_owned(), "http://127.0.0.1:1".to_owned());
            if let Some(catalog_tenant) = catalog_tenant {
                env.insert("CATALOG_TENANT_ID".to_owned(), catalog_tenant.to_owned());
            }
            AppState::new(Config::from_map(&env).expect("a valid test Config"))
        }

        /// Same state, with the model pointed at a mock that answers every
        /// chat completion with `draft` as its content. Returns the `MockServer`
        /// guard so its mounted routes remain alive for the duration of the test.
        async fn state_with_draft(
            pool: &sqlx::PgPool,
            catalog_tenant: Option<&str>,
            draft: serde_json::Value,
        ) -> (AppState, MockServer) {
            state_with_draft_and_clickhouse(pool, catalog_tenant, draft, "http://127.0.0.1:1").await
        }

        /// The same state with `ClickHouse` pointed at `ch_url`, so a test
        /// can mount the BLD-25 `DESCRIBE` probe's answer.
        async fn state_with_draft_and_clickhouse(
            pool: &sqlx::PgPool,
            catalog_tenant: Option<&str>,
            draft: serde_json::Value,
            ch_url: &str,
        ) -> (AppState, MockServer) {
            let llm = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/chat/completions"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{ "message": {
                        "role": "assistant",
                        "content": draft.to_string(),
                    } }],
                })))
                .mount(&llm)
                .await;
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            env.insert("CH_URL".to_owned(), ch_url.to_owned());
            env.insert("LLM_URL".to_owned(), llm.uri());
            if let Some(catalog_tenant) = catalog_tenant {
                env.insert("CATALOG_TENANT_ID".to_owned(), catalog_tenant.to_owned());
            }
            (
                AppState::new(Config::from_map(&env).expect("a valid test Config")),
                llm,
            )
        }

        /// The policy rewrite's metadata reads, answered as an empty/no-mask
        /// catalog so only the `DESCRIBE` probe decides the outcome.
        async fn mount_rewrite_metadata_ok(ch: &MockServer) {
            Mock::given(method("POST"))
                .and(body_string_contains("system.columns"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "meta": [
                        {"name": "name", "type": "String"},
                        {"name": "type", "type": "String"},
                        {"name": "default_kind", "type": "String"},
                        {"name": "default_expression", "type": "String"}
                    ],
                    "data": [
                        {"name": "id", "type": "UInt64", "default_kind": "", "default_expression": ""},
                        {"name": "status", "type": "String", "default_kind": "", "default_expression": ""}
                    ],
                    "rows": 2,
                })))
                .mount(ch)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("system.tables"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "meta": [], "data": [], "rows": 0,
                })))
                .mount(ch)
                .await;
        }

        /// A `ClickHouse` mock that answers the policy rewrite's metadata
        /// reads and a successful `DESCRIBE` with one column.
        async fn mount_describe_ok(ch: &MockServer) {
            mount_rewrite_metadata_ok(ch).await;
            Mock::given(method("POST"))
                .and(body_string_contains("DESCRIBE"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "meta": [
                        {"name": "name", "type": "String"},
                        {"name": "type", "type": "String"}
                    ],
                    "data": [{"name": "id", "type": "UInt64"}],
                    "rows": 1,
                })))
                .mount(ch)
                .await;
        }

        fn generate_body(instruction: &str, database: &str) -> Bytes {
            Bytes::from(
                serde_json::to_vec(&json!({
                    "instruction": instruction,
                    "database": database,
                }))
                .expect("serialize"),
            )
        }

        async fn row_named(pool: &sqlx::PgPool, name: &str) -> Option<(String,)> {
            sqlx::query_as("SELECT id FROM pipeline_definition WHERE name = $1")
                .bind(name)
                .fetch_optional(pool)
                .await
                .expect("query should succeed")
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn generate_refuses_a_bronze_database_and_stores_nothing(pool: sqlx::PgPool) {
            let state = state_for(&pool, None);
            let instruction = "load the daily sales files";

            let err = generate(
                State(state),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                generate_body(instruction, "bronze"),
            )
            .await
            .unwrap_err();

            assert_eq!(err.0.status(), 400, "the Bronze refusal is a caller error");
            assert!(
                err.0
                    .to_string()
                    .contains(authored_pipelines::BRONZE_TARGET_REFUSED),
                "the same message `create` uses: {err:?}"
            );
            assert!(
                row_named(&pool, &derive_pipeline_name(instruction))
                    .await
                    .is_none(),
                "a refused draft must not be stored"
            );
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn generate_refuses_an_unparseable_transform_and_stores_nothing(pool: sqlx::PgPool) {
            // The model invented a transform outside the grammar — the
            // dangerous shape is one that carries SQL inside an argument.
            let (state, _llm) = state_with_draft(
                &pool,
                Some(SEED_TENANT),
                json!({
                    "name": "bad_transform",
                    "kind": "batch",
                    "sourceTable": "sales",
                    "targetTable": "sales_out",
                    "schedule": "On demand",
                    "incrementalColumn": null,
                    "transforms": ["filter(1=1; DROP TABLE x)"],
                }),
            )
            .await;

            let err = generate(
                State(state),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                generate_body("load the daily sales files", "silver"),
            )
            .await
            .unwrap_err();

            assert_eq!(err.0.status(), 400);
            let message = err.0.to_string();
            assert!(
                message.contains("transforms[0]"),
                "the refusal names the entry by index: {message:?}"
            );
            assert!(
                !message.contains("DROP TABLE"),
                "the model's text is never echoed into a response: {message:?}"
            );
            assert!(
                row_named(&pool, "bad_transform").await.is_none(),
                "a refused draft must not be stored"
            );
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn generate_refuses_a_draft_the_author_may_not_read_and_stores_nothing(
            pool: sqlx::PgPool,
        ) {
            // CATALOG_TENANT_ID names a DIFFERENT tenant, so the author's
            // own tenant owns no shared table and the save-time gate (D9)
            // refuses the unclaimed Silver source before the row exists.
            let other_tenant = "11111111-1111-4111-8111-000000000002";
            let state = state_for(&pool, Some(other_tenant));
            let instruction = "load the daily sales files";

            let err = generate(
                State(state),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                generate_body(instruction, "silver"),
            )
            .await
            .unwrap_err();

            assert_eq!(
                err.0.status(),
                422,
                "the save-time gate's refusal is an unprocessable definition: {err:?}"
            );
            assert!(
                row_named(&pool, &derive_pipeline_name(instruction))
                    .await
                    .is_none(),
                "a refused draft must not be stored"
            );
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn generate_stores_a_compiled_definition_for_a_valid_draft(pool: sqlx::PgPool) {
            let (state, _llm) = state_with_draft(
                &pool,
                Some(SEED_TENANT),
                json!({
                    "name": "generated_sales",
                    "kind": "incremental",
                    "sourceTable": "sales",
                    "targetTable": "sales_out",
                    "schedule": "On demand",
                    "incrementalColumn": null,
                    "transforms": ["filter(status = 'active')"],
                }),
            )
            .await;

            let (status, ApiJson(created)) = generate(
                State(state),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                generate_body("load the daily sales files", "silver"),
            )
            .await
            .expect("a valid draft succeeds");

            assert_eq!(status, StatusCode::CREATED);
            let definition = pipelines::get_definition(&pool, &created.id)
                .await
                .expect("read the stored definition")
                .expect("the row exists");
            assert_eq!(definition.inputs.len(), 1, "the form's input is stored");
            assert_eq!(definition.steps.len(), 1, "the form's step is stored");
            assert_eq!(definition.inputs[0].table, "sales");
            assert_eq!(definition.target_zone, "silver");
            assert_eq!(definition.transforms, vec!["filter(status = 'active')"]);
        }

        /// BLD-19 + BLD-33: a raw `gold` database submitted to `generate`
        /// stores its input and target as `serving`.
        #[sqlx::test(migrations = "../../migrations")]
        async fn generate_normalizes_a_legacy_gold_database_to_serving(pool: sqlx::PgPool) {
            let (state, _llm) = state_with_draft(
                &pool,
                Some(SEED_TENANT),
                json!({
                    "name": "generated_gold_sales",
                    "kind": "batch",
                    "sourceTable": "sales",
                    "targetTable": "sales_out",
                    "schedule": "On demand",
                    "incrementalColumn": null,
                    "transforms": ["dedupe(id)"],
                }),
            )
            .await;

            let (status, ApiJson(created)) = generate(
                State(state),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                generate_body("load the daily sales files", "gold"),
            )
            .await
            .expect("a legacy gold database must be accepted as serving");

            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(created.target, "serving.sales_out");
            let definition = pipelines::get_definition(&pool, &created.id)
                .await
                .expect("read the stored definition")
                .expect("the row exists");
            assert_eq!(definition.inputs[0].zone, "serving");
            assert_eq!(definition.target_zone, "serving");
        }

        /// BLD-33: `generate` refuses a database outside the closed set with
        /// the shared target-zone sentence and stores nothing.
        #[sqlx::test(migrations = "../../migrations")]
        async fn generate_refuses_an_unknown_database_zone(pool: sqlx::PgPool) {
            let (state, _llm) = state_with_draft(
                &pool,
                Some(SEED_TENANT),
                json!({
                    "name": "generated_bad_zone",
                    "kind": "batch",
                    "sourceTable": "sales",
                    "targetTable": "sales_out",
                    "schedule": "On demand",
                    "incrementalColumn": null,
                    "transforms": [],
                }),
            )
            .await;

            let err = generate(
                State(state),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                generate_body("load the daily sales files", "lake"),
            )
            .await
            .expect_err("an unknown database zone must be refused");

            assert_eq!(err.0.status(), 400);
            assert_eq!(err.0.to_string(), authored_pipelines::TARGET_ZONE_REFUSED);
            assert!(
                row_named(&pool, "generated_bad_zone").await.is_none(),
                "a refused generated draft must not be stored"
            );
        }

        /// `BLD-25`: when the LLM proposes a dirty `targetTable` (schema-prefixed,
        /// hyphenated/uppercase, reserved `__`, or empty), `generate` sanitizes or
        /// falls back to a strictly valid identifier and returns `201` instead of `400`.
        #[sqlx::test(migrations = "../../migrations")]
        async fn generate_sanitizes_dirty_llm_target_table_instead_of_returning_400(
            pool: sqlx::PgPool,
        ) {
            let cases = [
                (
                    "dirty_schema_hyphen",
                    "silver.Daily-Sales Summary",
                    "silver.daily_sales_summary",
                ),
                (
                    "dirty_reserved_empty",
                    "__",
                    "silver.load_the_daily_sales_out",
                ),
                ("dirty_leading_digit", "2026-orders", "silver.p2026_orders"),
            ];
            for (name, dirty_target, expected_target) in cases {
                let (state, _llm) = state_with_draft(
                    &pool,
                    Some(SEED_TENANT),
                    json!({
                        "name": name,
                        "kind": "batch",
                        "sourceTable": "sales",
                        "targetTable": dirty_target,
                        "schedule": "On demand",
                        "incrementalColumn": null,
                        "transforms": [],
                    }),
                )
                .await;

                let (status, ApiJson(created)) = generate(
                    State(state),
                    Extension(fixture_member_principal()),
                    HeaderMap::new(),
                    generate_body("load the daily sales files", "silver"),
                )
                .await
                .unwrap_or_else(|err| {
                    panic!("dirty targetTable {dirty_target:?} should sanitize cleanly: {err:?}")
                });

                assert_eq!(status, StatusCode::CREATED);
                assert_eq!(
                    created.target, expected_target,
                    "dirty targetTable {dirty_target:?}"
                );
            }
        }

        /// BLD-36: a realistic model response to a valid instruction (with
        /// the prompt's exact transform grammar and schema-qualified table
        /// names) returns 201 with a saveable draft, not a
        /// `malformed transform` 400 from our own schema/prompt mismatch.
        #[sqlx::test(migrations = "../../migrations")]
        async fn generate_with_a_realistic_model_response_returns_a_saveable_draft(
            pool: sqlx::PgPool,
        ) {
            let ch = MockServer::start().await;
            mount_describe_ok(&ch).await;
            let (state, _llm) = state_with_draft_and_clickhouse(
                &pool,
                Some(SEED_TENANT),
                json!({
                    "name": "daily_active_sales",
                    "kind": "batch",
                    "sourceTable": "silver.sales",
                    "targetTable": "silver.daily_sales",
                    "schedule": "Every hour",
                    "incrementalColumn": null,
                    "incrementalStrategy": "append",
                    "partitionGranularity": "day",
                    "lookbackHours": 0,
                    "transforms": ["dedupe(order_id)", "filter(status = 'active')"],
                }),
                &ch.uri(),
            )
            .await;

            let (status, ApiJson(created)) = generate(
                State(state),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                generate_body("take active orders, one per order_id, hourly", "silver"),
            )
            .await
            .unwrap_or_else(|err| panic!("valid instruction must return 201: {err:?}"));

            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(created.target, "silver.daily_sales");
            let definition = pipelines::get_definition(&pool, &created.id)
                .await
                .expect("read the stored definition")
                .expect("the row exists");
            assert_eq!(definition.inputs[0].table, "sales");
            assert_eq!(
                definition.transforms,
                vec!["dedupe(order_id)", "filter(status = 'active')"]
            );
            assert_eq!(definition.steps.len(), 1, "the transform step is stored");
            assert_eq!(created.schedule, "Every hour");
        }

        /// BLD-36: an invalid draft naming a column the engine does not have
        /// is refused with the existing fixed 422 sentence before any row is
        /// stored.
        #[sqlx::test(migrations = "../../migrations")]
        async fn generate_refuses_an_unknown_column_before_storing(pool: sqlx::PgPool) {
            let ch = MockServer::start().await;
            mount_rewrite_metadata_ok(&ch).await;
            Mock::given(method("POST"))
                .and(body_string_contains("DESCRIBE"))
                .respond_with(ResponseTemplate::new(404).set_body_string(
                    "Code: 47. DB::Exception: Unknown expression identifier \
                     `missing_col` in scope. (UNKNOWN_IDENTIFIER)",
                ))
                .mount(&ch)
                .await;
            let (state, _llm) = state_with_draft_and_clickhouse(
                &pool,
                Some(SEED_TENANT),
                json!({
                    "name": "bad_column_draft",
                    "kind": "batch",
                    "sourceTable": "sales",
                    "targetTable": "sales_out",
                    "schedule": "On demand",
                    "incrementalColumn": null,
                    "transforms": ["filter(missing_col = 'x')"],
                }),
                &ch.uri(),
            )
            .await;

            let err = generate(
                State(state),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                generate_body("filter missing_col", "silver"),
            )
            .await
            .expect_err("an unknown column must be refused before storing");

            assert_eq!(err.0.status(), 422);
            let message = err.0.to_string();
            assert!(
                message.contains("column that does not exist"),
                "the fixed missing-column sentence is used: {message:?}"
            );
            assert!(
                !message.contains("DB::Exception") && !message.contains("UNKNOWN_IDENTIFIER"),
                "SEC-11: raw engine text must never leak: {message:?}"
            );
            assert!(
                row_named(&pool, "bad_column_draft").await.is_none(),
                "a refused draft must not be stored"
            );
        }

        /// BLD-36: an invalid draft naming a table that does not exist (the
        /// `Code: 60` case BLD-25 used to skip) is refused before storing.
        #[sqlx::test(migrations = "../../migrations")]
        async fn generate_refuses_an_unknown_table_before_storing(pool: sqlx::PgPool) {
            let ch = MockServer::start().await;
            mount_rewrite_metadata_ok(&ch).await;
            Mock::given(method("POST"))
                .and(body_string_contains("DESCRIBE"))
                .respond_with(ResponseTemplate::new(404).set_body_string(
                    "Code: 60. DB::Exception: Table silver.no_such_table does not exist. \
                     (UNKNOWN_TABLE)",
                ))
                .mount(&ch)
                .await;
            let (state, _llm) = state_with_draft_and_clickhouse(
                &pool,
                Some(SEED_TENANT),
                json!({
                    "name": "bad_table_draft",
                    "kind": "batch",
                    "sourceTable": "no_such_table",
                    "targetTable": "sales_out",
                    "schedule": "On demand",
                    "incrementalColumn": null,
                    "transforms": [],
                }),
                &ch.uri(),
            )
            .await;

            let err = generate(
                State(state),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                generate_body("read the missing table", "silver"),
            )
            .await
            .expect_err("an unknown table must be refused before storing");

            assert_eq!(err.0.status(), 422);
            let message = err.0.to_string();
            assert!(
                message.contains("table that does not exist"),
                "the fixed missing-table sentence is used: {message:?}"
            );
            assert!(
                !message.contains("DB::Exception") && !message.contains("UNKNOWN_TABLE"),
                "SEC-11: raw engine text must never leak: {message:?}"
            );
            assert!(
                row_named(&pool, "bad_table_draft").await.is_none(),
                "a refused draft must not be stored"
            );
        }
    }

    /// WS4 item D4 — `POST /api/pipelines/{id}/status`'s
    /// `ALLOWED_TRANSITIONS` table, exercised against a real Postgres.
    mod status_route {
        use std::collections::HashMap;

        // Force-links `lakehouse-test-support` so its `#[ctor]` Postgres
        // testcontainer bootstrap actually runs for this test binary — see
        // `connector_deprovision.rs`'s identical comment.
        use lakehouse_test_support as _;

        use crate::config::Config;
        use crate::state::AppState;

        use super::*;

        /// Build the `DATABASE_URL` dialing the SAME per-test Postgres
        /// database `#[sqlx::test]` already handed us via `pool` —
        /// extracting host/port/user/database from the pool's own connect
        /// options, same pattern `connector_deprovision.rs::target_for`
        /// uses, rather than hardcoding them.
        fn database_url_for(pool: &sqlx::PgPool) -> String {
            let options = pool.connect_options();
            format!(
                "postgres://{}:postgres@{}:{}/{}",
                options.get_username(),
                options.get_host(),
                options.get_port(),
                options
                    .get_database()
                    .expect("#[sqlx::test] always targets a named database")
            )
        }

        /// An [`AppState`] whose `pg` pool points at the SAME database the
        /// `#[sqlx::test]`-provided `pool` does, so a handler exercised
        /// through this state and a direct `pipelines::*` call against
        /// `pool` observe the same rows.
        fn state_for(pool: &sqlx::PgPool) -> AppState {
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            // BLD-1 part 1 / D4: a bronze input is compiled through the catalog
            // database, so a state that builds bronze pipelines names it the way
            // compose does (`ICEBERG_QUERY_DB`).
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            env.insert("CH_URL".to_owned(), "http://127.0.0.1:1".to_owned());
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        /// The same state with `DAGSTER_URL` pointed at a wiremock, for the
        /// BLD-11 D8/D9 tests that exercise the reload and job-load probes.
        fn state_with_dagster(pool: &sqlx::PgPool, dagster_uri: &str) -> AppState {
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            env.insert("CH_URL".to_owned(), "http://127.0.0.1:1".to_owned());
            env.insert("DAGSTER_URL".to_owned(), format!("{dagster_uri}/graphql"));
            AppState::new(Config::from_map(&env).expect("a valid test Config"))
        }

        /// A Dagster GraphQL job list, with or without the authored job.
        fn job_list_response(with_job: bool) -> serde_json::Value {
            let jobs = if with_job {
                vec![json!({ "name": "authored__pl_wait" })]
            } else {
                Vec::new()
            };
            json!({
                "data": { "repositoriesOrError": {
                    "__typename": "RepositoryConnection",
                    "nodes": [{ "jobs": jobs }]
                } }
            })
        }

        /// R1-B9: a service identity can create a pipeline, and it has no
        /// author — a service has no `app_user` row to read as, and "the
        /// service account reads everything" is what `run_as` exists to stop
        /// (D2). The pipeline does not run until an admin assigns one.
        #[sqlx::test(migrations = "../../migrations")]
        async fn create_with_a_service_identity_stores_no_author(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let (status, ApiJson(created)) = create(
                State(state),
                Extension(fixture_service_principal()),
                HeaderMap::new(),
                Bytes::from(
                    serde_json::to_vec(&json!({
                        "name": format!("service-created-{}", uuid::Uuid::new_v4()),
                        "kind": "batch",
                        "sourceZone": "silver",
                        "sourceTable": "orders",
                        "transforms": [],
                        "targetZone": "silver",
                        "targetTable": "service_created_out",
                        "schedule": "manual",
                    }))
                    .expect("serialize"),
                ),
            )
            .await
            .expect("a service identity may create a pipeline");

            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(created.run_as, None);
            let stored = pipelines::get_pipeline(&pool, &created.id)
                .await
                .expect("get_pipeline")
                .expect("the row exists");
            assert_eq!(stored.run_as, None);
        }

        fn status_body(status: &str) -> Bytes {
            Bytes::from(serde_json::to_vec(&json!({ "status": status })).expect("serialize"))
        }

        async fn create_draft(state: &AppState) -> pipelines::Pipeline {
            // R1-B8: a restricted caller who MAY read the table it names — the
            // save-time gate (D9) allows a Bronze table its own tenant claimed.
            let pool = state.pg.as_deref().expect("DATABASE_URL was set");
            lakehouse_store::uploads::claim_table(
                pool,
                SEED_TENANT.parse().unwrap(),
                "t",
                "upload-status-route",
            )
            .await
            .expect("claim the fixture table");
            let body = Bytes::from(
                serde_json::to_vec(&json!({
                    "name": format!("status-route-test-{}", uuid::Uuid::new_v4()),
                    "kind": "batch",
                    "sourceZone": "bronze",
                    "sourceTable": "t",
                    "targetZone": "silver",
                    "targetTable": "t",
                    "schedule": "manual",
                }))
                .expect("serialize"),
            );
            let (_, ApiJson(pipeline)) = create(
                State(state.clone()),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                body,
            )
            .await
            .expect("create should succeed");
            pipeline
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn status_route_moves_a_draft_pipeline_to_ready(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let pipeline = create_draft(&state).await;
            assert_eq!(pipeline.status, "draft");

            let ApiJson(updated) = set_status_route(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(pipeline.id),
                status_body("ready"),
            )
            .await
            .expect("draft -> ready should succeed");
            assert_eq!(updated.status, "ready");
        }

        /// BLD-11 D8 (F6): Mark ready answers as soon as the status is
        /// written, not after the orchestrator's (here 5-second) reload.
        #[sqlx::test(migrations = "../../migrations")]
        async fn marking_ready_answers_before_the_orchestrator_reload_finishes(pool: sqlx::PgPool) {
            use wiremock::matchers::{body_string_contains, method};
            use wiremock::{Mock, MockServer, ResponseTemplate};

            let dagster = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("reloadRepositoryLocation"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_delay(std::time::Duration::from_secs(5))
                        .set_body_json(json!({
                            "data": { "reloadRepositoryLocation": {
                                "__typename": "WorkspaceLocationEntry",
                                "locationOrLoadError": { "__typename": "Loaded" }
                            } }
                        })),
                )
                .mount(&dagster)
                .await;
            let state = state_with_dagster(&pool, &dagster.uri());
            let pipeline = create_draft(&state).await;

            let ApiJson(updated) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                set_status_route(
                    State(state),
                    Some(Extension(fixture_unrestricted_principal())),
                    HeaderMap::new(),
                    Path(pipeline.id.clone()),
                    status_body("ready"),
                ),
            )
            .await
            .expect("the route answers before the 5 s reload finishes")
            .expect("draft -> ready succeeds");
            assert_eq!(updated.status, "ready");
            let stored = pipelines::get_pipeline(&pool, &pipeline.id)
                .await
                .expect("read the pipeline")
                .expect("the row exists");
            assert_eq!(stored.status, "ready");
            // Let the best-effort background reload settle before the mock drops.
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }

        /// BLD-11 D9 (F6): a job that is not loaded on the first look but is
        /// on the second is found before the attempts run out.
        #[tokio::test]
        async fn wait_for_job_finds_a_job_that_appears_on_the_second_look() {
            use wiremock::matchers::{body_string_contains, method};
            use wiremock::{Mock, MockServer, ResponseTemplate};

            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("repositoriesOrError"))
                .respond_with(ResponseTemplate::new(200).set_body_json(job_list_response(false)))
                .up_to_n_times(1)
                .with_priority(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("repositoriesOrError"))
                .respond_with(ResponseTemplate::new(200).set_body_json(job_list_response(true)))
                .with_priority(2)
                .mount(&server)
                .await;
            let state = AppState::new(
                Config::from_map(&HashMap::from([(
                    "DAGSTER_URL".to_owned(),
                    format!("{}/graphql", server.uri()),
                )]))
                .expect("a valid test Config"),
            );

            assert!(wait_for_job(&state, "pl-wait", 3, std::time::Duration::from_millis(50)).await);
        }

        /// BLD-11 D9: when the job never appears, `wait_for_job` gives up
        /// after its attempts instead of waiting forever.
        #[tokio::test]
        async fn wait_for_job_gives_up_after_its_attempts() {
            use wiremock::matchers::{body_string_contains, method};
            use wiremock::{Mock, MockServer, ResponseTemplate};

            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("repositoriesOrError"))
                .respond_with(ResponseTemplate::new(200).set_body_json(job_list_response(false)))
                .mount(&server)
                .await;
            let state = AppState::new(
                Config::from_map(&HashMap::from([(
                    "DAGSTER_URL".to_owned(),
                    format!("{}/graphql", server.uri()),
                )]))
                .expect("a valid test Config"),
            );

            assert!(
                !wait_for_job(&state, "pl-wait", 3, std::time::Duration::from_millis(50)).await
            );
        }

        /// BLD-11 D9 (F6) + BLD-34(c): a Run now on a job that never loads
        /// answers 409 with the fixed try-again sentence, and never exposes
        /// the `PIPELINE_RUN_TOKEN` environment variable name to the caller
        /// (the operator detail stays in the log/docs).
        #[sqlx::test(migrations = "../../migrations")]
        async fn run_now_on_a_job_that_never_loads_says_to_try_again(pool: sqlx::PgPool) {
            use wiremock::matchers::{body_string_contains, method};
            use wiremock::{Mock, MockServer, ResponseTemplate};

            let dagster = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("repositoriesOrError"))
                .respond_with(ResponseTemplate::new(200).set_body_json(job_list_response(false)))
                .mount(&dagster)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("reloadRepositoryLocation"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "reloadRepositoryLocation": {
                        "__typename": "WorkspaceLocationEntry",
                        "locationOrLoadError": { "__typename": "Loaded" }
                    } }
                })))
                .mount(&dagster)
                .await;
            let state = state_with_dagster(&pool, &dagster.uri());
            let pipeline = create_draft(&state).await;
            sqlx::query("UPDATE pipeline_definition SET status = 'ready' WHERE id = $1")
                .bind(&pipeline.id)
                .execute(&pool)
                .await
                .expect("mark the pipeline ready");

            let response = authored_launch_target(&state, &pipeline.id)
                .await
                .expect_err("a job that never loads is refused");
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("read the response body");
            let text = String::from_utf8_lossy(&body);
            assert!(
                text.contains("try again in a minute"),
                "the 409 says to try again: {text}"
            );
            assert!(
                !text.contains("PIPELINE_RUN_TOKEN"),
                "BLD-34(c): the caller must not see the operator env var name: {text}"
            );
            assert!(
                text.contains(LAUNCH_JOB_NOT_LOADED),
                "the caller gets the fixed still-loading sentence: {text}"
            );
        }

        /// BLD-11 review R3: the wait is bounded by wall-clock time, not by
        /// sleeps plus however long `list_jobs` takes. A probe that stalls for
        /// 25 s cannot outlive a 100 ms budget; before the fix there was no
        /// bounded helper, and the same mock hung the whole request past the
        /// route deadline instead of answering the try-again 409.
        #[tokio::test]
        async fn a_stalled_job_probe_stops_at_the_wall_clock_budget() {
            use wiremock::matchers::{body_string_contains, method};
            use wiremock::{Mock, MockServer, ResponseTemplate};

            assert_eq!(
                super::super::LAUNCH_JOB_WAIT_TIMEOUT,
                std::time::Duration::from_secs(20),
                "the route's hard bound is 20 s"
            );
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("repositoriesOrError"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_delay(std::time::Duration::from_secs(25))
                        .set_body_json(job_list_response(false)),
                )
                .mount(&server)
                .await;
            let state = AppState::new(
                Config::from_map(&HashMap::from([(
                    "DAGSTER_URL".to_owned(),
                    format!("{}/graphql", server.uri()),
                )]))
                .expect("a valid test Config"),
            );
            let started = std::time::Instant::now();
            let loaded = wait_for_job_within(
                &state,
                "pl-wait",
                10,
                std::time::Duration::from_secs(2),
                std::time::Duration::from_millis(100),
            )
            .await;
            assert!(!loaded, "a stalled probe is a job that did not load");
            assert!(
                started.elapsed() < std::time::Duration::from_secs(2),
                "the stall was cut off at the budget, not left to run: {:?}",
                started.elapsed()
            );
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn status_route_refuses_a_run_derived_target_status_with_400_and_writes_nothing(
            pool: sqlx::PgPool,
        ) {
            let state = state_for(&pool);
            let pipeline = create_draft(&state).await;

            for bad_status in ["completed", "running", "failed", "degraded", "partial"] {
                let err = set_status_route(
                    State(state.clone()),
                    Some(Extension(fixture_unrestricted_principal())),
                    HeaderMap::new(),
                    Path(pipeline.id.clone()),
                    status_body(bad_status),
                )
                .await
                .unwrap_err();
                assert_eq!(err.0.status(), 400, "{bad_status} must be refused with 400");

                let current = pipelines::get_pipeline(&pool, &pipeline.id)
                    .await
                    .expect("get_pipeline should succeed")
                    .expect("pipeline should still exist");
                assert_eq!(
                    current.status, "draft",
                    "{bad_status} must not have written anything"
                );
            }
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn status_route_refuses_a_disallowed_from_state_with_409(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let pipeline = create_draft(&state).await;

            set_status_route(
                State(state.clone()),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(pipeline.id.clone()),
                status_body("ready"),
            )
            .await
            .expect("first draft -> ready transition should succeed");

            let err = set_status_route(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(pipeline.id),
                status_body("ready"),
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.0.status(),
                409,
                "ready -> ready is not an allowed transition"
            );
        }

        #[tokio::test]
        async fn status_route_404s_for_a_dagster_backed_id() {
            let config = Config::from_map(&HashMap::new()).expect("a valid test Config");
            let state = AppState::new(config);
            let err = set_status_route(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path("bronze_maintenance_job".to_owned()),
                status_body("ready"),
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.0.status(),
                404,
                "a non-pl- id has no from-state to look up"
            );
        }

        /// BLD-13: a stored draft can predate the Bronze-target refusal.
        /// Promoting it must run the same target-zone check `create` runs,
        /// and leave the status alone when the check refuses.
        #[sqlx::test(migrations = "../../migrations")]
        async fn ready_refuses_a_legacy_draft_with_a_bronze_target(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let pipeline = create_draft(&state).await;
            sqlx::query(
                "UPDATE pipeline_definition SET target = 'bronze.corrupt_out' WHERE id = $1",
            )
            .bind(&pipeline.id)
            .execute(&pool)
            .await
            .expect("seed a legacy Bronze-target draft");

            let err = set_status_route(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(pipeline.id.clone()),
                status_body("ready"),
            )
            .await
            .unwrap_err();

            assert_eq!(err.0.status(), 400);
            assert!(
                err.0
                    .to_string()
                    .contains(authored_pipelines::BRONZE_TARGET_REFUSED)
            );
            let current = pipelines::get_pipeline(&pool, &pipeline.id)
                .await
                .expect("get_pipeline")
                .expect("the row exists");
            assert_eq!(current.status, "draft", "the refusal wrote nothing");
        }

        /// BLD-13: a legacy row whose transforms cannot be parsed is rebuilt
        /// into a step by `get_definition` and refused by the compiler the
        /// same way `create` refuses a bad transform at write time.
        #[sqlx::test(migrations = "../../migrations")]
        async fn ready_refuses_a_draft_with_an_unparseable_transform(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let pipeline = create_draft(&state).await;
            sqlx::query(
                "UPDATE pipeline_definition SET inputs = '[]', steps = '[]', \
                 transforms = '[\"filter(1=1; DROP TABLE x)\"]' WHERE id = $1",
            )
            .bind(&pipeline.id)
            .execute(&pool)
            .await
            .expect("seed a draft with a bad legacy transform");

            let err = set_status_route(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(pipeline.id.clone()),
                status_body("ready"),
            )
            .await
            .unwrap_err();

            assert_eq!(err.0.status(), 400);
            assert!(
                !err.0.to_string().contains("DROP TABLE"),
                "the bad transform's own text is never echoed"
            );
            let current = pipelines::get_pipeline(&pool, &pipeline.id)
                .await
                .expect("get_pipeline")
                .expect("the row exists");
            assert_eq!(current.status, "draft", "the refusal wrote nothing");
        }

        /// BLD-13: a draft whose source table belongs to another tenant is
        /// refused by the same save-time gate `create` runs. The caller is
        /// unrestricted; the check deliberately uses the STORED author, so
        /// an admin cannot promote a pipeline whose author may not read its
        /// own source.
        #[sqlx::test(migrations = "../../migrations")]
        async fn ready_refuses_a_draft_whose_source_is_not_its_authors_table(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let pipeline = create_draft(&state).await;
            lakehouse_store::uploads::claim_table(
                &pool,
                "11111111-1111-4111-8111-000000000002".parse().unwrap(),
                "foreign_table",
                "upload-bld13",
            )
            .await
            .expect("claim the table to another tenant");
            sqlx::query(
                "UPDATE pipeline_definition SET source = 'bronze.foreign_table', \
                 inputs = '[{\"name\":\"foreign_table\",\"zone\":\"bronze\",\"table\":\"foreign_table\"}]', \
                 steps = '[]', transforms = '[]' WHERE id = $1",
            )
            .bind(&pipeline.id)
            .execute(&pool)
            .await
            .expect("seed a draft reading another tenant's table");

            let err = set_status_route(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(pipeline.id.clone()),
                status_body("ready"),
            )
            .await
            .unwrap_err();

            assert_eq!(
                err.0.status(),
                422,
                "the save-time gate refuses an unreadable source: {err:?}"
            );
            let current = pipelines::get_pipeline(&pool, &pipeline.id)
                .await
                .expect("get_pipeline")
                .expect("the row exists");
            assert_eq!(current.status, "draft", "the refusal wrote nothing");
        }

        /// BLD-13: a draft whose definition passes every check still moves
        /// to `ready`, and the stored definition is the one that was checked.
        #[sqlx::test(migrations = "../../migrations")]
        async fn ready_accepts_a_valid_draft_and_stores_its_checked_definition(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let pipeline = create_draft(&state).await;
            let definition = pipelines::get_definition(&pool, &pipeline.id)
                .await
                .expect("read the definition")
                .expect("the row exists");
            assert_eq!(definition.inputs.len(), 1);

            let ApiJson(updated) = set_status_route(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(pipeline.id.clone()),
                status_body("ready"),
            )
            .await
            .expect("a valid draft is promoted");

            assert_eq!(updated.status, "ready");
            let current = pipelines::get_pipeline(&pool, &pipeline.id)
                .await
                .expect("get_pipeline")
                .expect("the row exists");
            assert_eq!(current.status, "ready");
        }

        /// BLD-13: gating only the `"ready"` target keeps the escape hatch
        /// open — a broken pipeline that is already running can still be
        /// paused through `pause`/`authored_status`, which never runs the
        /// write-time checks.
        #[sqlx::test(migrations = "../../migrations")]
        async fn pausing_a_broken_ready_pipeline_still_succeeds(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let pipeline = create_draft(&state).await;
            // Bypass the route the way an old row would have been written:
            // a Bronze target that `ready` now refuses, and a ready status.
            sqlx::query(
                "UPDATE pipeline_definition SET target = 'bronze.corrupt_out', \
                 status = 'ready' WHERE id = $1",
            )
            .bind(&pipeline.id)
            .execute(&pool)
            .await
            .expect("seed a broken ready pipeline");

            let response = pause(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(pipeline.id.clone()),
            )
            .await;

            assert_eq!(
                response.status(),
                StatusCode::OK,
                "a broken pipeline can still be paused"
            );
            let current = pipelines::get_pipeline(&pool, &pipeline.id)
                .await
                .expect("get_pipeline")
                .expect("the row exists");
            assert_eq!(current.status, "paused");
        }

        /// `BLD-25` (QA `LH-BLD-15-02`): promoting a cron-scheduled authored
        /// draft to `ready` populates `nextRunAt` on the status response and
        /// detail response; pausing clears it again.
        #[sqlx::test(migrations = "../../migrations")]
        async fn ready_computes_next_run_at_for_cron_authored_pipeline_and_clears_when_paused(
            pool: sqlx::PgPool,
        ) {
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(&pool));
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            env.insert("CATALOG_TENANT_ID".to_owned(), SEED_TENANT.to_owned());
            env.insert("CH_URL".to_owned(), "http://127.0.0.1:1".to_owned());
            let state = AppState::new(Config::from_map(&env).expect("a valid test Config"));
            let (_, ApiJson(created)) = create(
                State(state.clone()),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                Bytes::from(
                    serde_json::to_vec(&json!({
                        "name": format!("bld25-cron-{}", uuid::Uuid::new_v4()),
                        "kind": "batch",
                        "sourceZone": "silver",
                        "sourceTable": "orders",
                        "transforms": [],
                        "targetZone": "silver",
                        "targetTable": "orders_daily",
                        "schedule": "0 3 * * *",
                    }))
                    .expect("serialize"),
                ),
            )
            .await
            .expect("create draft");
            assert_eq!(created.status, "draft");
            assert_eq!(created.next_run_at, None, "a draft has no nextRunAt");

            let ApiJson(ready) = set_status_route(
                State(state.clone()),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(created.id.clone()),
                status_body("ready"),
            )
            .await
            .expect("promote draft to ready");
            assert_eq!(ready.status, "ready");
            assert!(
                ready
                    .next_run_at
                    .as_deref()
                    .is_some_and(|s| s.ends_with('Z')),
                "ready cron authored pipeline must report an ISO UTC nextRunAt: {:?}",
                ready.next_run_at
            );

            let detail_resp = detail(
                State(state.clone()),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(created.id.clone()),
            )
            .await;
            assert_eq!(detail_resp.status(), StatusCode::OK);
            let detail_bytes = axum::body::to_bytes(detail_resp.into_body(), usize::MAX)
                .await
                .expect("read detail body");
            let detail_json: Value = serde_json::from_slice(&detail_bytes).expect("parse detail");
            assert!(
                detail_json["nextRunAt"]
                    .as_str()
                    .is_some_and(|s| s.ends_with('Z')),
                "authored detail must report nextRunAt while ready: {detail_json}"
            );

            let pause_resp = pause(
                State(state.clone()),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(created.id.clone()),
            )
            .await;
            assert_eq!(pause_resp.status(), StatusCode::OK);
            let pause_bytes = axum::body::to_bytes(pause_resp.into_body(), usize::MAX)
                .await
                .expect("read pause body");
            let pause_json: Value = serde_json::from_slice(&pause_bytes).expect("parse pause");
            assert!(
                pause_json.get("nextRunAt").is_none_or(Value::is_null),
                "paused authored pipeline must not report nextRunAt: {pause_json}"
            );

            let detail_paused = detail(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(created.id.clone()),
            )
            .await;
            let detail_paused_bytes = axum::body::to_bytes(detail_paused.into_body(), usize::MAX)
                .await
                .expect("read paused detail body");
            let detail_paused_json: Value =
                serde_json::from_slice(&detail_paused_bytes).expect("parse paused detail");
            assert!(
                detail_paused_json["nextRunAt"].is_null(),
                "paused authored detail must report nextRunAt: null: {detail_paused_json}"
            );
        }

        /// BLD-36: `draft -> ready` refuses unknown tables/columns except for a
        /// Bronze-only pipeline chained behind the ingest job that will create
        /// its table (the G7 dependency-chain shape).
        #[test]
        fn draft_ready_probe_policy_keeps_the_bronze_ingest_chain_allowance() {
            let bronze = |zone: &str| lakehouse_store::pipelines::PipelineInput {
                name: "source".to_owned(),
                zone: zone.to_owned(),
                table: "orders".to_owned(),
            };
            assert_eq!(
                crate::routes::authored_pipelines::draft_ready_probe_policy(
                    &[bronze("bronze")],
                    &[crate::routes::connectors::INGEST_JOB.to_owned()]
                ),
                crate::routes::authored_pipelines::TableProbePolicy::AllowUnmaterialized
            );
            assert_eq!(
                crate::routes::authored_pipelines::draft_ready_probe_policy(
                    &[bronze("bronze")],
                    &[crate::routes::uploads::FILE_INGEST_JOB.to_owned()]
                ),
                crate::routes::authored_pipelines::TableProbePolicy::AllowUnmaterialized
            );
            assert_eq!(
                crate::routes::authored_pipelines::draft_ready_probe_policy(
                    &[bronze("bronze")],
                    &[]
                ),
                crate::routes::authored_pipelines::TableProbePolicy::RequireMaterialized
            );
            assert_eq!(
                crate::routes::authored_pipelines::draft_ready_probe_policy(
                    &[bronze("silver")],
                    &[crate::routes::connectors::INGEST_JOB.to_owned()]
                ),
                crate::routes::authored_pipelines::TableProbePolicy::RequireMaterialized
            );
            assert_eq!(
                crate::routes::authored_pipelines::draft_ready_probe_policy(
                    &[bronze("bronze"), bronze("silver")],
                    &[crate::routes::connectors::INGEST_JOB.to_owned()]
                ),
                crate::routes::authored_pipelines::TableProbePolicy::RequireMaterialized
            );
        }

        /// BLD-25 (QA `LH-BLD-15-06`): `draft -> ready` probes the compiled
        /// SQL via `ClickHouse` `DESCRIBE` and refuses nonexistent columns with
        /// `422` (without leaking raw engine text) while leaving the row `draft`.
        #[sqlx::test(migrations = "../../migrations")]
        async fn ready_rejects_nonexistent_column_via_clickhouse_describe_check(
            pool: sqlx::PgPool,
        ) {
            use wiremock::matchers::{body_string_contains, method};
            use wiremock::{Mock, MockServer, ResponseTemplate};

            // Create the draft with ClickHouse offline (simulating an existing
            // draft or schema drift after save), then test `draft -> ready`
            // against a live mocked ClickHouse that rejects a missing column.
            let mut env_offline = HashMap::new();
            env_offline.insert("DATABASE_URL".to_owned(), database_url_for(&pool));
            env_offline.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            env_offline.insert("CATALOG_TENANT_ID".to_owned(), SEED_TENANT.to_owned());
            env_offline.insert("CH_URL".to_owned(), "http://127.0.0.1:1".to_owned());
            let offline =
                AppState::new(Config::from_map(&env_offline).expect("a valid test Config"));
            let (_, ApiJson(draft)) = create(
                State(offline),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                Bytes::from(
                    serde_json::to_vec(&json!({
                        "name": format!("bld25-badcol-{}", uuid::Uuid::new_v4()),
                        "kind": "batch",
                        "inputs": [{"name": "orders", "zone": "silver", "table": "orders"}],
                        "steps": [{"name": "s1", "kind": "sql", "sql": "SELECT nonexistent_col FROM orders"}],
                        "targetZone": "silver",
                        "targetTable": "orders_badcol_out",
                        "schedule": "manual",
                    }))
                    .expect("serialize"),
                ),
            )
            .await
            .expect("create offline draft");

            let ch = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("DESCRIBE"))
                .respond_with(ResponseTemplate::new(404).set_body_string(
                    "Code: 47. DB::Exception: Unknown expression or function identifier \
                     `nonexistent_col` in scope SELECT nonexistent_col FROM orders. \
                     (UNKNOWN_IDENTIFIER) (version 24.8)",
                ))
                .mount(&ch)
                .await;

            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(&pool));
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            env.insert("CATALOG_TENANT_ID".to_owned(), SEED_TENANT.to_owned());
            env.insert("CH_URL".to_owned(), ch.uri());
            let state = AppState::new(Config::from_map(&env).expect("a valid test Config"));

            let err = set_status_route(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(draft.id.clone()),
                status_body("ready"),
            )
            .await
            .unwrap_err();

            assert_eq!(err.0.status(), 422, "bad column must return 422: {err:?}");
            let message = err.0.to_string();
            assert!(
                message.contains("column that does not exist"),
                "message must classify the missing column: {message:?}"
            );
            assert!(
                !message.contains("DB::Exception") && !message.contains("UNKNOWN_IDENTIFIER"),
                "SEC-11: raw ClickHouse error text must never leak: {message:?}"
            );
            let current = pipelines::get_pipeline(&pool, &draft.id)
                .await
                .expect("get_pipeline")
                .expect("row exists");
            assert_eq!(
                current.status, "draft",
                "failed schema check must leave pipeline in draft"
            );

            // When ClickHouse reports a valid schema, `draft -> ready` succeeds.
            let ch_ok = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("DESCRIBE"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "meta": [
                        {"name": "name", "type": "String"},
                        {"name": "type", "type": "String"}
                    ],
                    "data": [{"name": "id", "type": "UInt64"}],
                    "rows": 1
                })))
                .mount(&ch_ok)
                .await;
            let mut env_ok = HashMap::new();
            env_ok.insert("DATABASE_URL".to_owned(), database_url_for(&pool));
            env_ok.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            env_ok.insert("CATALOG_TENANT_ID".to_owned(), SEED_TENANT.to_owned());
            env_ok.insert("CH_URL".to_owned(), ch_ok.uri());
            let state_ok = AppState::new(Config::from_map(&env_ok).expect("a valid test Config"));

            let ApiJson(promoted) = set_status_route(
                State(state_ok),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(draft.id.clone()),
                status_body("ready"),
            )
            .await
            .expect("valid schema promotes draft to ready");
            assert_eq!(promoted.status, "ready");
        }

        /// BLD-36: a stored draft whose compiled SQL names a table that does
        /// not exist (`Code: 60`, which BLD-25 skipped) cannot be promoted to
        /// `ready`; it answers the fixed 422 sentence and stays a draft.
        #[sqlx::test(migrations = "../../migrations")]
        async fn ready_rejects_an_unknown_table_via_clickhouse_describe_check(pool: sqlx::PgPool) {
            use wiremock::matchers::{body_string_contains, method};
            use wiremock::{Mock, MockServer, ResponseTemplate};

            let offline = state_for(&pool);
            let draft = create_draft(&offline).await;

            let ch = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("DESCRIBE"))
                .respond_with(ResponseTemplate::new(404).set_body_string(
                    "Code: 60. DB::Exception: Table does not exist in scope SELECT * FROM t. \
                     (UNKNOWN_TABLE)",
                ))
                .mount(&ch)
                .await;
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(&pool));
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            env.insert("CATALOG_TENANT_ID".to_owned(), SEED_TENANT.to_owned());
            env.insert("CH_URL".to_owned(), ch.uri());
            let state = AppState::new(Config::from_map(&env).expect("a valid test Config"));

            let err = set_status_route(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(draft.id.clone()),
                status_body("ready"),
            )
            .await
            .unwrap_err();

            assert_eq!(
                err.0.status(),
                422,
                "unknown table must return 422: {err:?}"
            );
            let message = err.0.to_string();
            assert!(
                message.contains("table that does not exist"),
                "message must classify the missing table: {message:?}"
            );
            assert!(
                !message.contains("DB::Exception") && !message.contains("UNKNOWN_TABLE"),
                "SEC-11: raw ClickHouse error text must never leak: {message:?}"
            );
            let current = pipelines::get_pipeline(&pool, &draft.id)
                .await
                .expect("get_pipeline")
                .expect("row exists");
            assert_eq!(
                current.status, "draft",
                "failed schema check must leave pipeline in draft"
            );
        }

        // ── BLD-18: Pause must stop a target-lag pipeline ───────────────
        // The Python factory drops a `paused` row's `_lag` sensor on the
        // next reload, but Dagster preserves a sensor's stored
        // RUNNING/STOPPED state across that reload. These tests pin both
        // halves of the fix: an explicit stop BEFORE the reload on pause,
        // and a reload BEFORE an explicit start on resume.

        /// A ready authored pipeline with `targetLag.kind == "lag"` and no
        /// cron schedule (a lag replaces the schedule, BLD-2 D3).
        async fn create_lag_pipeline(state: &AppState) -> pipelines::Pipeline {
            let pool = state.pg.as_deref().expect("DATABASE_URL was set");
            let pipeline = lakehouse_store::pipelines::create_pipeline(
                pool,
                &CreatePipelineInput {
                    published: Vec::new(),
                    on_column_change: "replace".to_owned(),
                    // BLD-12 (migration `0156`) / PR #715 merge: a `batch`
                    // fixture keeps the migration's defaults — full rebuild,
                    // no lookback — so the lag tests exercise BLD-18 only.
                    incremental_strategy: "append".to_owned(),
                    partition_granularity: "day".to_owned(),
                    lookback_hours: 0,
                    inputs: Vec::new(),
                    steps: Vec::new(),
                    name: format!("bld18-lag-{}", uuid::Uuid::new_v4()),
                    kind: "batch".to_owned(),
                    source_zone: "bronze".to_owned(),
                    source_table: "t".to_owned(),
                    incremental_column: None,
                    transforms: Vec::new(),
                    fbic_enabled: false,
                    target_zone: "silver".to_owned(),
                    target_table: "t".to_owned(),
                    schedule: "manual".to_owned(),
                    owner: None,
                    description: None,
                    max_retries: None,
                    tenant_id: None,
                    depends_on: Vec::new(),
                    connector_id: None,
                    id: None,
                    target_lag: Some(pipelines::TargetLag::Lag { minutes: 15 }),
                    run_as: None,
                },
                None,
            )
            .await
            .expect("create a target-lag pipeline");
            pipelines::set_status(pool, &pipeline.id, "ready")
                .await
                .expect("mark the pipeline ready");
            pipeline
        }

        /// The Dagster answers the three automation mutations need. The
        /// schedule mutations deliberately say `ScheduleNotFoundError`:
        /// a target-lag pipeline has no cron schedule, and stopping/starting
        /// one must not fail the pause or the resume (BLD-18).
        async fn mount_lag_automation_mocks(server: &wiremock::MockServer) {
            use wiremock::matchers::{body_string_contains, method};
            use wiremock::{Mock, ResponseTemplate};

            for mutation in ["stopRunningSchedule", "startSchedule"] {
                Mock::given(method("POST"))
                    .and(body_string_contains(mutation))
                    .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                        "data": { mutation: {
                            "__typename": "ScheduleNotFoundError",
                            "message": "a target-lag pipeline has no cron schedule"
                        } }
                    })))
                    .mount(server)
                    .await;
            }
            Mock::given(method("POST"))
                .and(body_string_contains("sensorOrError"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "sensorOrError": {
                        "__typename": "Sensor",
                        "sensorState": { "id": "sensor-state-id", "status": "RUNNING" }
                    } }
                })))
                .mount(server)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("stopSensor"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "stopSensor": {
                        "__typename": "StopSensorMutationResult",
                        "instigationState": { "id": "sensor-state-id", "status": "STOPPED" }
                    } }
                })))
                .mount(server)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("startSensor"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "startSensor": {
                        "__typename": "Sensor",
                        "sensorState": { "status": "RUNNING" }
                    } }
                })))
                .mount(server)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("reloadRepositoryLocation"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "reloadRepositoryLocation": {
                        "__typename": "WorkspaceLocationEntry",
                        "locationOrLoadError": { "__typename": "Loaded" }
                    } }
                })))
                .mount(server)
                .await;
        }

        fn request_bodies(requests: &[wiremock::Request]) -> Vec<String> {
            requests
                .iter()
                .map(|r| String::from_utf8_lossy(&r.body).into_owned())
                .collect()
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn pausing_a_target_lag_pipeline_does_not_toggle_the_shared_lag_sensor(
            pool: sqlx::PgPool,
        ) {
            let dagster = wiremock::MockServer::start().await;
            mount_lag_automation_mocks(&dagster).await;
            let state = state_with_dagster(&pool, &dagster.uri());
            let pipeline = create_lag_pipeline(&state).await;
            let legacy_lag_sensor = format!("{}_lag", authored_pipelines::job_name(&pipeline.id));
            let legacy_after_sensor =
                format!("{}_after", authored_pipelines::job_name(&pipeline.id));
            let legacy_chain_sensor =
                format!("{}_chain", authored_pipelines::job_name(&pipeline.id));

            let response = pause(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(pipeline.id.clone()),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "a missing cron schedule must not fail a target-lag pause"
            );
            let stored = pipelines::get_pipeline(&pool, &pipeline.id)
                .await
                .expect("get_pipeline")
                .expect("the row exists");
            assert_eq!(stored.status, "paused");

            let requests = dagster.received_requests().await.expect("read requests");
            let bodies = request_bodies(&requests);
            for forbidden in [
                legacy_lag_sensor.as_str(),
                legacy_after_sensor.as_str(),
                legacy_chain_sensor.as_str(),
                authored_pipelines::AUTHORED_LAG_SENSOR_NAME,
                authored_pipelines::AUTHORED_DEPENDENCY_SENSOR_NAME,
                authored_pipelines::AUTHORED_CHAIN_SENSOR_NAME,
                "stopSensor",
                "startSensor",
            ] {
                assert!(
                    !bodies.iter().any(|b| b.contains(forbidden)),
                    "BLD-24 D4a/D4b: pausing one pipeline must never toggle {forbidden}: {bodies:?}"
                );
            }
            let stop_schedule = bodies
                .iter()
                .position(|b| b.contains("stopRunningSchedule"))
                .expect("per-pipeline cron schedule stopRunningSchedule was called");
            let reload = bodies
                .iter()
                .position(|b| b.contains("reloadRepositoryLocation"))
                .expect("the code location was reloaded");
            assert!(
                stop_schedule < reload,
                "stop the cron schedule before the reload removes its definition: {bodies:?}"
            );
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn resuming_a_target_lag_pipeline_does_not_toggle_the_shared_lag_sensor(
            pool: sqlx::PgPool,
        ) {
            let dagster = wiremock::MockServer::start().await;
            mount_lag_automation_mocks(&dagster).await;
            let state = state_with_dagster(&pool, &dagster.uri());
            let pipeline = create_lag_pipeline(&state).await;
            pipelines::set_status(&pool, &pipeline.id, "paused")
                .await
                .expect("the pipeline starts paused");
            let legacy_lag_sensor = format!("{}_lag", authored_pipelines::job_name(&pipeline.id));
            let legacy_after_sensor =
                format!("{}_after", authored_pipelines::job_name(&pipeline.id));
            let legacy_chain_sensor =
                format!("{}_chain", authored_pipelines::job_name(&pipeline.id));

            let response = resume(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(pipeline.id.clone()),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "a missing cron schedule must not fail a target-lag resume"
            );
            let stored = pipelines::get_pipeline(&pool, &pipeline.id)
                .await
                .expect("get_pipeline")
                .expect("the row exists");
            assert_eq!(stored.status, "ready");

            let requests = dagster.received_requests().await.expect("read requests");
            let bodies = request_bodies(&requests);
            for forbidden in [
                legacy_lag_sensor.as_str(),
                legacy_after_sensor.as_str(),
                legacy_chain_sensor.as_str(),
                authored_pipelines::AUTHORED_LAG_SENSOR_NAME,
                authored_pipelines::AUTHORED_DEPENDENCY_SENSOR_NAME,
                authored_pipelines::AUTHORED_CHAIN_SENSOR_NAME,
                "stopSensor",
                "startSensor",
            ] {
                assert!(
                    !bodies.iter().any(|b| b.contains(forbidden)),
                    "BLD-24 D4a/D4b: resuming one pipeline must never toggle {forbidden}: {bodies:?}"
                );
            }
            let reload = bodies
                .iter()
                .position(|b| b.contains("reloadRepositoryLocation"))
                .expect("the code location was reloaded");
            let start_schedule = bodies
                .iter()
                .position(|b| b.contains("startSchedule"))
                .expect("per-pipeline cron schedule startSchedule was called");
            assert!(
                reload < start_schedule,
                "reload before starting the per-pipeline cron schedule: {bodies:?}"
            );
        }
    }

    /// `PUT /api/pipelines/{id}/tenant` route tests. Same
    /// shape as `routes::connectors::tests::assign_tenant_route`.
    mod assign_tenant_route {
        use lakehouse_store::identity::{self, CreateTenantInput};

        use super::*;
        use crate::config::Config;

        fn database_url_for(pool: &sqlx::PgPool) -> String {
            let options = pool.connect_options();
            format!(
                "postgres://{}:postgres@{}:{}/{}",
                options.get_username(),
                options.get_host(),
                options.get_port(),
                options
                    .get_database()
                    .expect("#[sqlx::test] always targets a named database"),
            )
        }

        fn state_for(pool: &sqlx::PgPool) -> AppState {
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            // BLD-1 part 1 / D4: a bronze input is compiled through the catalog
            // database, so a state that builds bronze pipelines names it the way
            // compose does (`ICEBERG_QUERY_DB`).
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        async fn seed_tenant(pool: &sqlx::PgPool, slug: &str) -> Uuid {
            let tenant = identity::create_tenant(
                pool,
                &CreateTenantInput {
                    name: "Acme Co".to_owned(),
                    slug: slug.to_owned(),
                    plan: "Standard".to_owned(),
                    residency: "US".to_owned(),
                },
            )
            .await
            .expect("create a test tenant");
            tenant
                .id
                .parse()
                .expect("create_tenant returns a UUID-shaped id")
        }

        /// A `pipeline_definition` row with `tenant_id = NULL` — `create`
        /// never sets it, matching every authored pipeline created after
        /// `0042_tenant_provisioning.sql` (whose own comment records that
        /// it backfills nothing for this table at all).
        async fn seed_pipeline_with_null_tenant(state: &AppState, name: &str) -> String {
            // R1-B8: this fixture creates a pipeline with NO tenant, which a
            // restricted caller cannot do — D9's gate reads a tenantless
            // pipeline as reaching nothing (handoff mismatch 3). The seam under
            // test (tenant assignment) is the route's, not the caller's.
            let body = Bytes::from(
                serde_json::to_vec(&json!({
                    "name": name,
                    "kind": "batch",
                    "sourceZone": "bronze",
                    "sourceTable": "t",
                    "targetZone": "silver",
                    "targetTable": "t",
                    "schedule": "manual",
                }))
                .expect("serialize"),
            );
            let (_, ApiJson(pipeline)) = create(
                State(state.clone()),
                Extension(fixture_admin_no_tenant_principal()),
                HeaderMap::new(),
                body,
            )
            .await
            .expect("create should succeed");
            pipeline.id
        }

        fn assign_body(tenant_id: Uuid) -> Bytes {
            Bytes::from(
                serde_json::to_vec(&json!({ "tenantId": tenant_id.to_string() }))
                    .expect("serialize"),
            )
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn assigns_and_is_then_visible_in_the_scoped_list(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let tenant_id = seed_tenant(&pool, "c7-assign").await;
            let pipeline_id = seed_pipeline_with_null_tenant(&state, "c7-assign-pipeline").await;

            let status = assign_pipeline_tenant(
                State(state),
                Path(pipeline_id.clone()),
                assign_body(tenant_id),
            )
            .await
            .expect("assignment should succeed");
            assert_eq!(status, StatusCode::NO_CONTENT);

            let rows = pipelines::list_pipelines(
                &pool,
                &pipelines::PipelineFilter {
                    tenant_id: Some(tenant_id),
                    all_tenants: false,
                },
            )
            .await
            .expect("list_pipelines should succeed");
            assert!(
                rows.iter().any(|r| r.id == pipeline_id),
                "the assigned pipeline must now be visible in its tenant's scoped list"
            );
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn refuses_an_unknown_tenant_id_with_404(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let pipeline_id = seed_pipeline_with_null_tenant(&state, "c7-orphan-pipeline").await;
            let unknown_tenant = Uuid::new_v4();

            let err = assign_pipeline_tenant(
                State(state),
                Path(pipeline_id),
                assign_body(unknown_tenant),
            )
            .await
            .unwrap_err();
            assert_eq!(err.0.status(), 404);
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn refuses_an_unknown_pipeline_id_with_404(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let tenant_id = seed_tenant(&pool, "c7-no-pipeline").await;

            let err = assign_pipeline_tenant(
                State(state),
                Path("does-not-exist".to_owned()),
                assign_body(tenant_id),
            )
            .await
            .unwrap_err();
            assert_eq!(err.0.status(), 404);
        }
    }

    // ── Plan 1c: attempts on a step JSON serialisation ──────────────
    //
    // `step_to_json` must surface `attempts` as a non-null number for
    // every step, regardless of the count: zero for a step that never
    // started, N for a step that retried N-1 times. The TS contract
    // (Phase F, types/runs.ts) types the field as `attempts: number`,
    // never `number | null`, so sending `null` would force a "missing
    // field vs zero" branch the UI does not have.

    /// A step with three attempt records reports `attempts: 3` — the
    /// exact count `lakehouse_dagster::RunStep::attempts` already
    /// carries after `run_steps_parses_attempts_count` proves the
    /// parser preserves it from the GraphQL response.
    #[test]
    fn step_to_json_reports_three_attempts_as_a_non_null_number() {
        let step = lakehouse_dagster::RunStep {
            step_key: "extract".to_owned(),
            status: "FAILURE".to_owned(),
            start_ms: Some(1_700_000_000_000),
            end_ms: Some(1_700_000_005_000),
            attempts: 3,
            materializations: Vec::new(),
        };
        let value = step_to_json(&step);
        assert_eq!(value["stepKey"], "extract");
        assert_eq!(
            value["attempts"], 3,
            "step_to_json must surface the attempt count, not omit it"
        );
    }

    /// A step with no attempts (queued, never started) reports
    /// `attempts: 0`, never `null` — the TS contract types the field
    /// as a non-null number, and zero is the honest signal that the
    /// daemon has not touched it yet.
    #[test]
    fn step_to_json_reports_zero_attempts_as_zero_not_null() {
        let step = lakehouse_dagster::RunStep {
            step_key: "load".to_owned(),
            status: "QUEUED".to_owned(),
            start_ms: None,
            end_ms: None,
            attempts: 0,
            materializations: Vec::new(),
        };
        let value = step_to_json(&step);
        assert_eq!(value["attempts"], 0);
        assert!(value["attempts"].is_number());
    }

    /// `POST /api/pipelines/events/run-failed` route tests (plan 1e).
    /// The handler-side service-identity check (separate from the policy
    /// gate), the unknown-jobName non-error path, the dedupe short-circuit
    /// on a sensor retry, and the 409 on a non-failed run.
    mod run_failed_event_route {
        use axum::body::Bytes;

        use super::*;
        use crate::config::Config;

        /// Build an `AppState` with a real Postgres pool and a stub Dagster
        /// URL — the run-status path is mocked in each test through
        /// `state.dagster`. Mirrors `assign_tenant_route::state_for` so
        /// every `#[sqlx::test]`-driven test here starts from the same
        /// baseline.
        fn state_for(pool: &sqlx::PgPool) -> AppState {
            let options = pool.connect_options();
            let database_url = format!(
                "postgres://{}:postgres@{}:{}/{}",
                options.get_username(),
                options.get_host(),
                options.get_port(),
                options
                    .get_database()
                    .expect("#[sqlx::test] always targets a named database"),
            );
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url);
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        fn body_for(run_id: &str, job_name: &str) -> Bytes {
            Bytes::from(
                serde_json::to_vec(&json!({
                    "runId": run_id,
                    "jobName": job_name,
                }))
                .expect("serialize"),
            )
        }

        /// A user with `pipeline:write` is refused at the handler: the
        /// policy gate lets them through (401/403 isn't the test), but the
        /// `PrincipalId::Service(_)` check then returns 403. Mirrors
        /// `authored_pipelines::runnable`'s posture.
        #[sqlx::test(migrations = "../../migrations")]
        async fn refuses_a_user_with_pipeline_write(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let err = run_failed_event(
                State(state),
                Extension(fixture_user_principal()),
                body_for("run-1", "authored__pl_ui_check_flow"),
            )
            .await
            .unwrap_err();
            assert_eq!(err.0.status(), StatusCode::FORBIDDEN);
        }

        /// An unknown `jobName` is *not* an error: the handler returns
        /// `200` with `{"matched": 0, "reason": ...}`. The sensor's
        /// contract is "best effort — try every jobName, only the ones
        /// we know about do anything," and a hard 404 would block the
        /// sensor on unrelated job names.
        #[sqlx::test(migrations = "../../migrations")]
        async fn unknown_job_name_returns_matched_zero_with_a_reason(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let resp = run_failed_event(
                State(state),
                Extension(fixture_service_principal()),
                body_for("run-2", "not_a_real_job"),
            )
            .await
            .expect("handler accepts an unknown jobName");
            assert_eq!(resp.0["matched"], 0);
            assert_eq!(
                resp.0["reason"],
                "unknown jobName; no runnable pipeline owns it"
            );
        }
    }

    /// R4 plan 2c: `POST /api/pipelines/{id}/trigger` with the optional
    /// `{ "runConfig": <object> }` body — validating the config BEFORE
    /// launching, refusing with a structured 400 on `RunConfigValidation
    /// Invalid`, and never echoing Dagster's free-form `message` text
    /// back to the caller (AGENTS.md principle 4 + the plan's mutation
    /// check).
    mod trigger_with_config {
        use wiremock::matchers::{body_partial_json, body_string_contains, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use super::*;
        use crate::config::Config;
        use crate::routes::pipelines::TriggerBody;

        /// Wiremock-backed `Dagster` only — no Postgres pool, so the audit
        /// write fails (counted, never fatal: `record_pipeline_audit`) and
        /// the trigger can be tested in isolation.
        fn state_with_dagster(server_uri: &str) -> AppState {
            let mut env = HashMap::new();
            env.insert("DAGSTER_URL".to_owned(), format!("{server_uri}/graphql"));
            // No DATABASE_URL — the best-effort audit write fails without
            // a pool and the action still succeeds, so we don't need a
            // real one here.
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        /// BLD-12: `fullRefresh` on an authored pipeline addresses the OP
        /// the factory registers (`authored_<safe id>`, one underscore),
        /// not the job (`authored__<safe id>`, two). The same sanitizer must
        /// be used on both sides or the run config silently misses its op.
        #[test]
        fn full_refresh_config_targets_the_authored_op_and_keeps_a_caller_config() {
            let cfg = full_refresh_config("pl-orders-2026", None).expect("a config");
            assert_eq!(
                cfg,
                json!({ "ops": { "authored_pl_orders_2026": {
                    "config": { "full_refresh": true } } } })
            );

            let cfg = full_refresh_config(
                "pl-orders-2026",
                Some(json!({ "ops": { "other_op": { "config": { "x": 1 } } } })),
            )
            .expect("a config");
            assert_eq!(cfg["ops"]["other_op"]["config"]["x"], json!(1));
            assert_eq!(
                cfg["ops"]["authored_pl_orders_2026"]["config"]["full_refresh"],
                json!(true)
            );

            // A Dagster-native job is untouched: no invented op config.
            assert_eq!(full_refresh_config("silver_rebuild", None), None);
        }

        /// No body at all (the existing curl corpus entry) MUST still
        /// launch with no validation step — `Option<Json<TriggerBody>>`
        /// returns `Ok(None)` on an empty body / missing content-type,
        /// so the route falls through to `launch_run` without calling
        /// `isPipelineConfigValid`. The wiremock is set up to fail the
        /// request if any GraphQL call lands — the test passes only if
        /// no `isPipelineConfigValid` mutation is sent.
        #[tokio::test]
        async fn trigger_with_no_body_skips_validation_and_uses_launch_run() {
            let server = MockServer::start().await;
            // Catch-all 200 mock for any launch mutation. If a
            // validation call lands, this fires and the test STILL
            // passes — the assertion below catches the difference
            // (the wiremock body contains `launchRun` here; a
            // validation call would have triggered `isPipelineConfigValid`
            // instead).
            Mock::given(method("POST"))
                .and(body_string_contains("launchRun"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "launchRun": { "__typename": "LaunchRunSuccess",
                        "run": { "runId": "r-no-body" } } }
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("isPipelineConfigValid"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = trigger(
                State(state),
                Some(Extension(fixture_user_principal())),
                HeaderMap::new(),
                Path("ingest_job".to_owned()),
                None,
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert_eq!(v["id"], "r-no-body");
        }

        /// A VALID `runConfig` for an allowlisted job (the production
        /// test fixture `silver_rebuild` — see [`ALLOWED_RUN_CONFIG`])
        /// issues the `launchRun(executionParams: { runConfigData:
        /// $cfg })` mutation (NOT `launchRun` plain), and the wiremock
        /// verifies the payload shape so a regression that drops
        /// `runConfigData` (the caller's config never reaches Dagster)
        /// is caught here. F2.5 / F2.6: validation runs against the
        /// resolved job name (the `id` parameter), and the resolved
        /// name equals the raw id for non-`pl-…` ids.
        #[tokio::test]
        async fn trigger_with_valid_run_config_calls_launch_run_with_config() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("isPipelineConfigValid"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "isPipelineConfigValid": {
                        "__typename": "PipelineConfigValidationValid",
                        "pipelineName": "silver_rebuild" } }
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("launchRun"))
                .and(body_partial_json(json!({
                    "variables": {
                        "sel": { "repositoryName": "__repository__",
                                 "repositoryLocationName": "dispar_orchestrate.definitions",
                                 "pipelineName": "silver_rebuild" },
                        "cfg": { "ops": { "silver_rebuild_op": { "config": { "target_table": "x" } } } },
                    }
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "launchRun": { "__typename": "LaunchRunSuccess",
                        "run": { "runId": "r-with-config" } } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let body = Json(TriggerBody {
                full_refresh: None,
                run_config: Some(json!({
                    "ops": { "silver_rebuild_op": { "config": { "target_table": "x" } } }
                })),
            });
            let response = trigger(
                State(state),
                Some(Extension(fixture_user_principal())),
                HeaderMap::new(),
                Path("silver_rebuild".to_owned()),
                Some(body),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert_eq!(v["id"], "r-with-config");
        }

        /// An INVALID `runConfig` (Dagster returns
        /// `RunConfigValidationInvalid` with structured `path` and
        /// `reason` errors) returns a 400 whose body shape is exactly
        /// `{ "errors": [{ "path": ["..."], "reason": "..." }] }`. The
        /// mutation check from the plan is the assertion: the response
        /// MUST NOT contain a `message` field — the `Dagster` client
        /// deliberately does not deserialize it (see
        /// [`lakehouse_dagster::DgClient::validate_run_config`]) and
        /// the route body MUST NOT have one either. A regression that
        /// adds `"message": e.message` here would silently let
        /// `Dagster`'s free-form English text reach a response.
        ///
        /// F2.7: the sentinel `MUST_NOT_FORWARD_XYZ123` is a UNIQUE
        /// string placed ONLY in Dagster's `message` field above. The
        /// full-body `!contains(SENTINEL)` check is the mutation
        /// evidence: if any future regression re-introduces a `message`
        /// (or any other free-form path) into the response body, this
        /// assertion catches it even if the surrounding JSON keys were
        /// shaped slightly differently than the previous test expected.
        #[tokio::test]
        async fn trigger_with_invalid_run_config_returns_400_with_path_and_reason_only() {
            const SENTINEL: &str = "MUST_NOT_FORWARD_XYZ123";
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("isPipelineConfigValid"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "isPipelineConfigValid": {
                        "__typename": "RunConfigValidationInvalid",
                        "errors": [
                            { "path": ["ops", "silver_rebuild_op", "config", "target_table"],
                              "reason": "RUNTIME_TYPE_MISMATCH",
                              "message": format!("value '1' is not a String {SENTINEL}") }
                        ] }
                    }
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("launchRun"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let body = Json(TriggerBody {
                full_refresh: None,
                run_config: Some(json!({
                    "ops": { "silver_rebuild_op": { "config": { "target_table": "x" } } }
                })),
            });
            let response = trigger(
                State(state),
                Some(Extension(fixture_user_principal())),
                HeaderMap::new(),
                Path("silver_rebuild".to_owned()),
                Some(body),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let body_str = std::str::from_utf8(&body_bytes).expect("body is utf-8");
            // F2.7 SENTINEL: the full body MUST NOT contain the unique
            // upstream-text sentinel anywhere.
            assert!(
                !body_str.contains(SENTINEL),
                "Dagster's free-form message MUST NOT be forwarded anywhere in the body: {body_str}"
            );
            let v: Value = serde_json::from_slice(&body_bytes).expect("valid JSON");
            // The whole response shape.
            let errors = v["errors"].as_array().expect("errors array");
            assert_eq!(errors.len(), 1);
            assert_eq!(
                errors[0]["path"],
                json!(["ops", "silver_rebuild_op", "config", "target_table"])
            );
            assert_eq!(errors[0]["reason"], "RUNTIME_TYPE_MISMATCH");
            assert!(
                errors[0].get("message").is_none(),
                "Dagster's free-form message MUST NOT be forwarded: got {}",
                errors[0]
            );
        }

        /// F2.7 SENTINEL: an UNKNOWN upstream reason string (a string
        /// outside Dagster's known `EvaluationErrorReason` enum) MUST be
        /// surfaced as the fixed body string `"invalid"` — the route
        /// MUST NOT echo the raw wire value. The closed enum at
        /// `ConfigValidationReason` is the mechanism.
        #[tokio::test]
        async fn trigger_with_unknown_run_config_reason_returns_invalid_body_string() {
            const UPSTREAM_REASON: &str = "SOMETHING_NEW_IN_A_DAGSTER_RELEASE";
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("isPipelineConfigValid"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "isPipelineConfigValid": {
                        "__typename": "RunConfigValidationInvalid",
                        "errors": [
                            { "path": ["ops", "silver_rebuild_op", "config", "target_table"],
                              "reason": UPSTREAM_REASON,
                              "message": "upstream text" }
                        ] }
                    }
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("launchRun"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let body = Json(TriggerBody {
                full_refresh: None,
                run_config: Some(json!({
                    "ops": { "silver_rebuild_op": { "config": { "target_table": "x" } } }
                })),
            });
            let response = trigger(
                State(state),
                Some(Extension(fixture_user_principal())),
                HeaderMap::new(),
                Path("silver_rebuild".to_owned()),
                Some(body),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let body_str = std::str::from_utf8(&body_bytes).expect("body is utf-8");
            // The sentinel-upstream-reason MUST NOT be in the body.
            assert!(
                !body_str.contains(UPSTREAM_REASON),
                "an unknown upstream reason MUST NOT reach the response body: {body_str}"
            );
            // The fixed body string `invalid` MUST be in the body.
            let v: Value = serde_json::from_slice(&body_bytes).expect("valid JSON");
            assert_eq!(
                v["errors"][0]["reason"], "invalid",
                "unknown reason MUST map to the fixed body string \"invalid\""
            );
        }

        /// F2.6 (PR #59 review, replaces
        /// `trigger_with_run_config_for_unknown_job_falls_through_to_launch_run`):
        /// `PipelineNotFoundError` from `isPipelineConfigValid` (Dagster
        /// says "this resolved job name is not loaded in this code
        /// location") is NOT a fall-through to `launch_run`. The
        /// original test pinned the fail-open behaviour — calling
        /// `launch_run` after `NotFound` lets the route start a job
        /// whose name Dagster did not validate the config against —
        /// and is replaced because that behaviour was wrong (AGENTS.md
        /// principle 3, fail closed). The new contract: a `NotFound`
        /// returns 503 with a fixed "orchestrator refused the launch"
        /// body and the `launchRun` mutation NEVER lands on the
        /// wiremock. The wiremock is wired to 500 on any `launchRun`
        /// call so a regression that re-introduces the fall-through
        /// fails the assertion below.
        #[tokio::test]
        async fn trigger_with_run_config_for_unknown_job_returns_503_without_launching() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("isPipelineConfigValid"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "isPipelineConfigValid": {
                        "__typename": "PipelineNotFoundError" } }
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("launchRun"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let body = Json(TriggerBody {
                full_refresh: None,
                run_config: Some(json!({ "ops": {} })),
            });
            let response = trigger(
                State(state),
                Some(Extension(fixture_user_principal())),
                HeaderMap::new(),
                Path("not_a_job".to_owned()),
                Some(body),
            )
            .await;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert_eq!(
                v["error"],
                "orchestrator refused the launch: could not validate run config"
            );
            // The `launchRun` mutation must NOT have fired — a
            // regression to the fail-open behaviour would surface as a
            // 500 from the wiremock above (caught by the
            // `assert_eq!` on status), but we also assert the wiremock
            // log to make the cause unmistakable in CI output.
            let requests = server
                .received_requests()
                .await
                .expect("wiremock request log");
            assert!(
                requests
                    .iter()
                    .all(|r| !String::from_utf8_lossy(&r.body).contains("launchRun")),
                "launchRun MUST NOT be called after NotFound; got {} requests",
                requests.len()
            );
        }

        /// F2.6 (PR #59 review): `InvalidSubsetError` from
        /// `isPipelineConfigValid` (the resolved job exists but its
        /// config could not be evaluated against any mode) is also a
        /// fail-closed 503, NOT a fall-through. Before F2.6 this
        /// collapsed to `NotFound` and the route launched anyway — the
        /// same bug as `PipelineNotFoundError`, with the same fix.
        #[tokio::test]
        async fn trigger_with_run_config_invalid_subset_returns_503_without_launching() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("isPipelineConfigValid"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "isPipelineConfigValid": {
                        "__typename": "InvalidSubsetError",
                        "message": "Pipeline 'silver_rebuild' has no mode 'default'" } }
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("launchRun"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let body = Json(TriggerBody {
                full_refresh: None,
                run_config: Some(json!({
                    "ops": { "silver_rebuild_op": { "config": { "target_table": "x" } } }
                })),
            });
            let response = trigger(
                State(state),
                Some(Extension(fixture_user_principal())),
                HeaderMap::new(),
                Path("silver_rebuild".to_owned()),
                Some(body),
            )
            .await;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let requests = server
                .received_requests()
                .await
                .expect("wiremock request log");
            assert!(
                requests
                    .iter()
                    .all(|r| !String::from_utf8_lossy(&r.body).contains("launchRun")),
                "launchRun MUST NOT be called after CannotValidate; got {} requests",
                requests.len()
            );
        }

        /// F2.5 (PR #59 review): a `runConfig` body for `ingest_job`
        /// is refused with a 400 that names the dedicated route
        /// (`POST /api/connectors/{id}/ingest/run`). Without this gate,
        /// a `pipeline:write` holder could launch an ingest for any
        /// `connector_id` (the op re-fetches the connector under the
        /// service identity), bypassing the `connector:manage` check
        /// on the dedicated route.
        #[tokio::test]
        async fn trigger_with_run_config_for_ingest_job_returns_400_naming_dedicated_route() {
            let server = MockServer::start().await;
            // Any GraphQL call lands on a 500 — the route MUST refuse
            // before reaching Dagster. A regression that lets the
            // request through to validate_run_config would surface as
            // a 500 here (caught by the status assertion below) AND
            // would be visible in `received_requests()`.
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let body = Json(TriggerBody {
                full_refresh: None,
                run_config: Some(json!({
                    "ops": { "run_ingest": { "config": { "connector_id": "conn-x" } } }
                })),
            });
            let response = trigger(
                State(state),
                Some(Extension(fixture_user_principal())),
                HeaderMap::new(),
                Path("ingest_job".to_owned()),
                Some(body),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert!(
                v["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("POST /api/connectors/{id}/ingest/run"),
                "400 body must name the dedicated connector route: got {v}",
            );
        }

        /// F2.5 (PR #59 review): a `runConfig` body for `agent_run_job`
        /// is refused with a 400 that names the dedicated route
        /// (`POST /api/agents/employees/{id}/run`). Symmetric to
        /// `ingest_job`'s connector-route hint. Without this gate, a
        /// `pipeline:write` holder could launch the LLM-loop agent run
        /// from the pipeline trigger route, bypassing the
        /// `agent:manage` permission on the dedicated route
        /// (`routes::agents::run_employee`, policy `RequiresAuth`,
        /// effective human gate `agent:manage`).
        ///
        /// Mutation: remove `agent_run_job` from `REFUSED_RUN_CONFIG_HINT`
        /// → the refusal disappears from `check_run_config_shape` and
        /// this test fails (status would then be 503 from the
        /// launch-or-fail path with no `validate_run_config` mock, or
        /// 200 if a mock were added).
        #[tokio::test]
        async fn trigger_with_run_config_for_agent_run_job_returns_400_naming_agent_route() {
            let server = MockServer::start().await;
            // Any GraphQL call lands on a 500 — the route MUST refuse
            // before reaching Dagster. A regression that lets the
            // request through to `validate_run_config` would surface
            // as a 500 here (caught by the status assertion below)
            // AND would be visible in `received_requests()`.
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let body = Json(TriggerBody {
                full_refresh: None,
                run_config: Some(json!({
                    "ops": { "agent_run_op": { "config": { "employee_id": "emp-x" } } }
                })),
            });
            let response = trigger(
                State(state),
                Some(Extension(fixture_user_principal())),
                HeaderMap::new(),
                Path("agent_run_job".to_owned()),
                Some(body),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert!(
                v["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("POST /api/agents/employees/{id}/run"),
                "400 body must name the dedicated agent route: got {v}",
            );
            // Mirror the `CannotValidate` / unknown-job refusal tests:
            // a refused job MUST NOT reach `launchRun`. The 500 mount
            // catches any regression that lets Dagster requests
            // through; this assertion confirms none of them did.
            let requests = server
                .received_requests()
                .await
                .expect("wiremock request log");
            assert!(
                requests
                    .iter()
                    .all(|r| !String::from_utf8_lossy(&r.body).contains("launchRun")),
                "launchRun MUST NOT be called for a refused job: got {} requests",
                requests.len()
            );
        }

        /// F2.5 (PR #59 review): a `runConfig` body for an authored
        /// (`pl-…`) pipeline is refused with a 400 — authored pipelines
        /// take no runConfig at all (their transform grammar is
        /// validated client-side by the form, never reaching Dagster
        /// as `runConfig`). The `pl-…` refusal in `check_run_config
        /// _shape` runs AFTER [`crate::routes::authored_pipelines
        /// ::in_scope`], so this test uses a real Postgres +
        /// a seeded `pipeline_definition` row + the unrestricted
        /// `*:*` principal — what we are testing is the 400 from the
        /// config-shape step, not the 404 from the scope step. Any
        /// Dagster request lands on a 500 so a regression that lets
        /// the request through to `validate_run_config` would surface
        /// as a 500 here (and as an extra entry in
        /// `received_requests()`).
        #[sqlx::test(migrations = "../../migrations")]
        async fn trigger_with_run_config_for_pl_pipeline_returns_400(pool: sqlx::PgPool) {
            use std::collections::HashMap;

            use lakehouse_store::pipelines::{CreatePipelineInput, create_pipeline};

            use crate::config::Config;

            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;

            let id = format!("pl-f25-refusal-{}", uuid::Uuid::new_v4().simple());
            let seeded = create_pipeline(
                &pool,
                &CreatePipelineInput {
                    published: Vec::new(),
                    on_column_change: "replace".to_owned(),
                    incremental_strategy: "append".to_owned(),
                    partition_granularity: "day".to_owned(),
                    lookback_hours: 0,
                    inputs: Vec::new(),
                    steps: Vec::new(),
                    name: id.clone(),
                    kind: "batch".to_owned(),
                    source_zone: "bronze".to_owned(),
                    source_table: "src".to_owned(),
                    incremental_column: None,
                    transforms: Vec::new(),
                    fbic_enabled: false,
                    target_zone: "silver".to_owned(),
                    target_table: "tgt".to_owned(),
                    schedule: "manual".to_owned(),
                    owner: None,
                    description: None,
                    max_retries: None,
                    tenant_id: None,
                    depends_on: Vec::new(),
                    connector_id: None,
                    id: Some(id.clone()),
                    // BLD-2: this fixture is not about a target lag.
                    target_lag: None,
                    // BLD-1 / D1: no author — these fixtures never reach the orchestrator.
                    run_as: None,
                },
                None,
            )
            .await
            .expect("seed pipeline row");
            assert_eq!(seeded.id, id);

            // Pool + Dagster, so `in_scope` can answer for the
            // unrestricted `*:*` principal AND `authored_launch_target`
            // is reachable (the handler only reaches it on the
            // happy path, but a regression to the no-config code
            // branch would 503 here, not 400 — the assertion below
            // distinguishes those two outcomes).
            let options = pool.connect_options();
            let database_url = format!(
                "postgres://{}:postgres@{}:{}/{}",
                options.get_username(),
                options.get_host(),
                options.get_port(),
                options
                    .get_database()
                    .expect("#[sqlx::test] always targets a named database")
            );
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url);
            env.insert(
                "DAGSTER_URL".to_owned(),
                format!("{}/graphql", server.uri()),
            );
            let config = Config::from_map(&env).expect("a valid test Config");
            let state = AppState::new(config);

            let body = Json(TriggerBody {
                full_refresh: None,
                run_config: Some(json!({ "ops": {} })),
            });
            let response = trigger(
                State(state),
                Some(Extension(fixture_unrestricted_principal())),
                HeaderMap::new(),
                Path(seeded.id),
                Some(body),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert!(
                v["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("authored pipelines take no runConfig"),
                "400 body must name the policy: got {v}",
            );
        }

        /// F2.5 (PR #59 review): `runConfig` MUST be a JSON object;
        /// Dagster's `RunConfigData` scalar accepts a YAML string, so
        /// without this check the route would silently forward a
        /// non-object config that Dagster parses differently from the
        /// JSON-object contract this endpoint advertises. A string,
        /// array, number, or bool is a 400.
        #[tokio::test]
        async fn trigger_with_run_config_string_returns_400() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let body = Json(TriggerBody {
                full_refresh: None,
                run_config: Some(json!("not-an-object")),
            });
            let response = trigger(
                State(state),
                Some(Extension(fixture_user_principal())),
                HeaderMap::new(),
                Path("silver_rebuild".to_owned()),
                Some(body),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert_eq!(v["error"], "runConfig must be a JSON object");
        }

        /// F2.5 (PR #59 review): same object-shape check as the
        /// string test above — an array body is also refused (Dagster
        /// would happily interpret an array as a YAML sequence and
        /// launch with the wrong config).
        #[tokio::test]
        async fn trigger_with_run_config_array_returns_400() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let body = Json(TriggerBody {
                full_refresh: None,
                run_config: Some(json!([1, 2, 3])),
            });
            let response = trigger(
                State(state),
                Some(Extension(fixture_user_principal())),
                HeaderMap::new(),
                Path("silver_rebuild".to_owned()),
                Some(body),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert_eq!(v["error"], "runConfig must be a JSON object");
        }

        /// F2.5 (PR #59 review): a `runConfig` body that exceeds
        /// [`RUN_CONFIG_MAX_BYTES`] (64 KiB) is refused with 413 —
        /// distinct from the 400 for shape errors so a client can
        /// tell "shrink the body" from "fix the body." The body is a
        /// single long string key, sized just over the cap.
        #[tokio::test]
        async fn trigger_with_run_config_oversized_returns_413() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            // 70 KiB of "x" — 6 KiB over RUN_CONFIG_MAX_BYTES (64 KiB).
            // Wrapped in an `ops` top-level key so the shape check
            // (object) passes and only the size check fires.
            let big_value = "x".repeat(70 * 1024);
            let body = Json(TriggerBody {
                full_refresh: None,
                run_config: Some(json!({ "ops": { "k": big_value } })),
            });
            let response = trigger(
                State(state),
                Some(Extension(fixture_user_principal())),
                HeaderMap::new(),
                Path("silver_rebuild".to_owned()),
                Some(body),
            )
            .await;
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert!(
                v["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("exceeds 65536 bytes"),
                "413 body must name the cap: got {v}",
            );
        }

        /// F2.5 (PR #59 review): an allowlisted job receiving a
        /// `runConfig` whose top-level key is not in the allowlist is
        /// refused with a 400 that names the offending key. For
        /// `silver_rebuild`, only
        /// `ops.silver_rebuild_op.config.target_table` is allowed —
        /// `resources` (a typical Dagster top-level key the user
        /// might think they can set) is not.
        ///
        /// F2.6: validation runs BEFORE the allowlist check, so the
        /// wiremock has to return `Valid` for the `ops` path on
        /// `silver_rebuild` (otherwise the route returns 503 first) and
        /// the `launchRun` mock returns 500 because the allowlist
        /// check 400s before launch. The mutation evidence: removing
        /// `check_run_config_allowlist` from the `trigger` flow makes
        /// this test fall through to the launchRun mock and the
        /// assertion below catches the wrong status.
        #[tokio::test]
        async fn trigger_with_run_config_unknown_top_level_key_returns_400() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("isPipelineConfigValid"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "isPipelineConfigValid": {
                        "__typename": "PipelineConfigValidationValid",
                        "pipelineName": "silver_rebuild" } }
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("launchRun"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let body = Json(TriggerBody {
                full_refresh: None,
                run_config: Some(json!({
                    "ops": { "silver_rebuild_op": { "config": { "target_table": "x" } } },
                    "resources": { "io_manager": { "config": { "path": "x" } } }
                })),
            });
            let response = trigger(
                State(state),
                Some(Extension(fixture_user_principal())),
                HeaderMap::new(),
                Path("silver_rebuild".to_owned()),
                Some(body),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert!(
                v["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("unknown top-level key \"resources\""),
                "400 body must name the offending top-level key: got {v}",
            );
        }

        /// F2.5 path-depth follow-up (PR #59 review): the allowlist
        /// comparison used to check only TOP-LEVEL-key prefixes
        /// (`p.starts_with(&format!("{top_key}."))`), so every nested
        /// key under an allowed top-level key passed —
        /// `{"ops":{"silver_rebuild_op":{"config":{"evil":1}}}}`
        /// sailed through the cfg(test) `silver_rebuild` entry even
        /// though the const's doc promises per-LEAF paths
        /// (`ops.<op>.config.<key>`). The contract the plan and the
        /// const's doc state: every leaf path not in the allowlist is
        /// a 400 naming that leaf path.
        ///
        /// F2.6 ordering still applies: validation runs first (the
        /// wiremock answers `Valid`), then the allowlist, then launch
        /// — the `launchRun` mock below answers 200 with a run id, so
        /// a fall-through to launch would return 200 and the status
        /// assertion would fail. The error assertion pins the LEAF
        /// path in the body, which the prefix-only comparison could
        /// never produce (it only ever named top-level keys).
        #[tokio::test]
        async fn trigger_with_run_config_disallowed_leaf_path_returns_400_naming_the_leaf() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("isPipelineConfigValid"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "isPipelineConfigValid": {
                        "__typename": "PipelineConfigValidationValid",
                        "pipelineName": "silver_rebuild" } }
                })))
                .mount(&server)
                .await;
            // A fall-through to launch would answer 200 here and the
            // status assertion below would read 200, not 400.
            Mock::given(method("POST"))
                .and(body_string_contains("launchRun"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "launchRun": { "__typename": "LaunchRunSuccess",
                        "run": { "runId": "r-must-not-launch" } } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let body = Json(TriggerBody {
                full_refresh: None,
                run_config: Some(json!({
                    "ops": { "silver_rebuild_op": { "config": { "evil": 1 } } }
                })),
            });
            let response = trigger(
                State(state),
                Some(Extension(fixture_user_principal())),
                HeaderMap::new(),
                Path("silver_rebuild".to_owned()),
                Some(body),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "a leaf path outside the allowlist must be refused before launch"
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert!(
                v["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("ops.silver_rebuild_op.config.evil"),
                "400 body must name the offending LEAF path: got {v}",
            );
        }

        /// F2.5 (PR #59 review): the positive case — an allowlisted job
        /// with a config that matches an allowlisted path proceeds to
        /// launch (status 200, body has the run id). The job name
        /// `silver_rebuild` and the path
        /// `ops.silver_rebuild_op.config.target_table` are the
        /// production test fixture in [`ALLOWED_RUN_CONFIG`] (the
        /// production Dagster code location does not register
        /// `silver_rebuild` — the entry exists to exercise the
        /// allowlist mechanism end to end through the handler).
        /// Mutation: removing the
        /// allowlist's positive check (`Some(allowed_paths) => ...`)
        /// makes this test fail with status 400.
        #[tokio::test]
        async fn trigger_with_run_config_for_allowlisted_job_launches() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("isPipelineConfigValid"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "isPipelineConfigValid": {
                        "__typename": "PipelineConfigValidationValid",
                        "pipelineName": "silver_rebuild" } }
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("launchRun"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "launchRun": { "__typename": "LaunchRunSuccess",
                        "run": { "runId": "r-allowlisted" } } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let body = Json(TriggerBody {
                full_refresh: None,
                run_config: Some(json!({
                    "ops": { "silver_rebuild_op": { "config": { "target_table": "x" } } }
                })),
            });
            let response = trigger(
                State(state),
                Some(Extension(fixture_user_principal())),
                HeaderMap::new(),
                Path("silver_rebuild".to_owned()),
                Some(body),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let v: Value = serde_json::from_slice(&body).expect("valid JSON");
            assert_eq!(v["id"], "r-allowlisted");
        }

        /// F2.7 SENTINEL: `launchRun` returning `PythonError` with a
        /// UNIQUE sentinel message MUST surface as a 422 with the FIXED
        /// body string `"orchestrator refused the launch"`. Dagster's
        /// own `message` text MUST NOT appear anywhere in the response
        /// body. The dagster crate's `tracing::warn!` is the only place
        /// the upstream text is recorded.
        #[tokio::test]
        async fn trigger_with_run_config_python_error_returns_422_with_fixed_body() {
            const SENTINEL: &str = "TRIGGER_PYTHON_SENTINEL_ZZZ888";
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("isPipelineConfigValid"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "isPipelineConfigValid": {
                        "__typename": "PipelineConfigValidationValid",
                        "pipelineName": "silver_rebuild" } }
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("launchRun"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "launchRun": {
                        "__typename": "PythonError",
                        "message": format!("Repository loading failed — {SENTINEL}")
                    } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let body = Json(TriggerBody {
                full_refresh: None,
                run_config: Some(json!({
                    "ops": { "silver_rebuild_op": { "config": { "target_table": "x" } } }
                })),
            });
            let response = trigger(
                State(state),
                Some(Extension(fixture_user_principal())),
                HeaderMap::new(),
                Path("silver_rebuild".to_owned()),
                Some(body),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "PythonError on launchRun MUST be a 422 (Refused -> 422)",
            );
            let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let body_str = std::str::from_utf8(&body_bytes).expect("body is utf-8");
            // F2.7 SENTINEL: Dagster's `message` text MUST NOT be in the body.
            assert!(
                !body_str.contains(SENTINEL),
                "Dagster's PythonError message MUST NOT be forwarded anywhere in the body, got {body_str}"
            );
            let parsed: Value = serde_json::from_slice(&body_bytes).expect("valid JSON");
            assert_eq!(
                parsed["error"], "orchestrator refused the launch",
                "trigger refusal body MUST be the fixed classified string",
            );
        }

        /// F2.7 SENTINEL: `launchRun` returning `PipelineNotFoundError`
        /// MUST surface as a 503 `orchestrator_job_not_loaded` with a
        /// FIXED body. Dagster's typename/message MUST NOT appear anywhere
        /// in the body. (`PR #105 CI fix`: a code location that is still
        /// loading answers exactly this, so the gates retry on the code;
        /// #80 first pinned it as a 404, the merge of the two chose 503.)
        #[tokio::test]
        async fn trigger_with_run_config_pipeline_not_found_returns_503_job_not_loaded() {
            const SENTINEL: &str = "TRIGGER_PIPELINE_NOT_FOUND_SENTINEL_444";
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("launchRun"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "launchRun": {
                        "__typename": "PipelineNotFoundError",
                        "message": format!("Could not find pipeline named — {SENTINEL}")
                    } }
                })))
                .mount(&server)
                .await;

            let state = state_with_dagster(&server.uri());
            let response = trigger(
                State(state),
                Some(Extension(fixture_user_principal())),
                HeaderMap::new(),
                Path("ingest_job".to_owned()),
                None,
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "PipelineNotFoundError on launchRun MUST be a 503 (job not loaded)",
            );
            let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let body_str = std::str::from_utf8(&body_bytes).expect("body is utf-8");
            assert!(
                !body_str.contains(SENTINEL),
                "Dagster's PipelineNotFoundError message MUST NOT be forwarded anywhere in the body, got {body_str}"
            );
            let parsed: Value = serde_json::from_slice(&body_bytes).expect("valid JSON");
            assert_eq!(
                parsed["code"], "orchestrator_job_not_loaded",
                "trigger not-found body MUST carry the stable retry code",
            );
            assert!(
                !body_str.contains("PipelineNotFoundError"),
                "the typename MUST NOT appear in the body, got {body_str}"
            );
        }

        /// The `top_level_keys` helper used for the audit `configKeys`
        /// field extracts only the top-level keys of a JSON object,
        /// not the values — the audit column carries a structured
        /// side-channel for "this run supplied a `connector_id` field",
        /// never the field's actual id value.
        #[test]
        fn top_level_keys_extracts_keys_only_not_values() {
            let v = json!({
                "ops": { "run_x": { "config": { "secret": "real-secret" } } },
                "resources": { "io": { "config": { "password": "real-pw" } } }
            });
            let mut keys = top_level_keys(&v);
            keys.sort();
            assert_eq!(keys, vec!["ops".to_owned(), "resources".to_owned()]);
        }

        /// `top_level_keys` for a non-object (null, array, string) is
        /// the empty vec — the audit `configKeys` field is omitted when
        /// the caller sent a non-object (or no body at all).
        #[test]
        fn top_level_keys_for_non_objects_is_empty() {
            assert_eq!(top_level_keys(&Value::Null), [] as [std::string::String; 0]);
            assert_eq!(top_level_keys(&json!([])), [] as [std::string::String; 0]);
            assert_eq!(
                top_level_keys(&json!("string")),
                [] as [std::string::String; 0]
            );
        }
    }

    /// F2.5 (PR #59 review): a successful trigger with `runConfig`
    /// writes a `pipeline.trigger` audit row whose `args` JSONB
    /// column carries a `"configKeys": ["ops", "resources"]` array —
    /// the TOP-LEVEL keys of the supplied config, never the values.
    /// The assertion drives the handler against a real Postgres
    /// testcontainer (the `state_with_dagster` helper used by the
    /// other tests has no pool, so the audit `insert` is silently
    /// skipped there) and reads back the row by `resource_id =
    /// "silver_rebuild"`. Mutation: deleting the `record_pipeline
    /// _audit` call from `trigger`'s success branch (or omitting the
    /// `configKeys` field from the `args` value) makes the row's
    /// `args` empty — caught by the `args["configKeys"]` assertion.
    mod trigger_with_config_writes_config_keys_to_audit {
        use std::collections::HashMap;

        use lakehouse_store::audit::{AuditFilter, AuditScope, list};

        use super::super::*;
        // The shared `tests`-level fixture, reached through `super`
        // because this module's glob targets `super::super` (the
        // production module), which does not carry `tests`'s items.
        use super::fixture_user_principal;
        use crate::config::Config;
        use crate::routes::pipelines::TriggerBody;

        fn database_url_for(pool: &sqlx::PgPool) -> String {
            let options = pool.connect_options();
            format!(
                "postgres://{}:postgres@{}:{}/{}",
                options.get_username(),
                options.get_host(),
                options.get_port(),
                options
                    .get_database()
                    .expect("#[sqlx::test] always targets a named database")
            )
        }

        fn state_for(pool: &sqlx::PgPool, dagster_uri: &str) -> AppState {
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            // BLD-1 part 1 / D4: a bronze input is compiled through the catalog
            // database, so a state that builds bronze pipelines names it the way
            // compose does (`ICEBERG_QUERY_DB`).
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            env.insert("DAGSTER_URL".to_owned(), format!("{dagster_uri}/graphql"));
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn trigger_records_config_keys_in_audit_args(pool: sqlx::PgPool) {
            use wiremock::matchers::{body_string_contains, method};
            use wiremock::{Mock, MockServer, ResponseTemplate};

            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("isPipelineConfigValid"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "isPipelineConfigValid": {
                        "__typename": "PipelineConfigValidationValid",
                        "pipelineName": "silver_rebuild" } }
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("launchRun"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "launchRun": { "__typename": "LaunchRunSuccess",
                        "run": { "runId": "r-audit" } } }
                })))
                .mount(&server)
                .await;

            let state = state_for(&pool, &server.uri());
            let body = Json(TriggerBody {
                full_refresh: None,
                run_config: Some(json!({
                    "ops": { "silver_rebuild_op": { "config": { "target_table": "x" } } }
                })),
            });
            let response = trigger(
                State(state),
                Some(Extension(fixture_user_principal())),
                HeaderMap::new(),
                Path("silver_rebuild".to_owned()),
                Some(body),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);

            // The audit row exists for `resource_id = "silver_rebuild"`
            // and `resource_kind = "pipeline"`, and its `args` JSONB
            // carries the TOP-LEVEL keys we sent (NOT the values).
            let rows = list(
                &pool,
                AuditFilter {
                    limit: 100,
                    resource_kind: Some("pipeline".to_owned()),
                    resource_id: Some("silver_rebuild".to_owned()),
                    principal_id: None,
                    since: None,
                    ..AuditFilter::default()
                },
                &AuditScope::All,
            )
            .await
            .expect("audit list");
            let row = rows
                .iter()
                .find(|e| e.action == "pipeline.trigger")
                .expect("a pipeline.trigger audit row for silver_rebuild");
            let config_keys = row
                .args
                .get("configKeys")
                .and_then(|v| v.as_array())
                .expect("audit args has configKeys array");
            let mut keys: Vec<String> = config_keys
                .iter()
                .filter_map(|v| v.as_str().map(std::borrow::ToOwned::to_owned))
                .collect();
            keys.sort();
            assert_eq!(keys, vec!["ops".to_owned()]);
            // The values themselves MUST NOT be present — the audit
            // row is a structured side-channel of "what was sent", not a
            // copy of the payload.
            assert!(
                row.args.get("ops").is_none(),
                "audit args MUST carry keys-only, got {}",
                row.args
            );
        }
    }

    /// Plan 1f reviewer fix #1 — `POST /api/pipelines/events/run-finished`
    /// dedupes each alert kind through `pipeline_run_event` BEFORE
    /// delivery, so a sensor retry for the same run never double-fires
    /// `pipeline_slow` / `pipeline_volume_drop` (same posture
    /// `run_failed_event` has for kind `"failure"`).
    mod run_finished_event_route {
        use axum::body::Bytes;
        use wiremock::matchers::{body_string_contains, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use super::*;
        use crate::config::Config;

        /// Postgres + a wiremock `Dagster` and `ClickHouse`, wired
        /// through the same env keys production uses.
        fn state_for(pool: &sqlx::PgPool, dagster_url: &str, ch_url: &str) -> AppState {
            let options = pool.connect_options();
            let database_url = format!(
                "postgres://{}:postgres@{}:{}/{}",
                options.get_username(),
                options.get_host(),
                options.get_port(),
                options
                    .get_database()
                    .expect("#[sqlx::test] always targets a named database"),
            );
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url);
            env.insert("DAGSTER_URL".to_owned(), format!("{dagster_url}/graphql"));
            env.insert("CH_URL".to_owned(), ch_url.to_owned());
            // BLD-1 part 1 / D4: the fixture pipelines below read Bronze, which
            // the compiler names through this database.
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            // SEC-10: these tests deliver to a `wiremock` webhook on loopback,
            // which the production webhook policy refuses and no setting can
            // open; this test-only switch (absent from production builds) lets
            // the delivery reach it. The refusal itself is tested in
            // `webhook_guard`.
            env.insert("WEBHOOK_TEST_ALLOW_ALL".to_owned(), "true".to_owned());
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        fn body_for(run_id: &str, job_name: &str) -> Bytes {
            Bytes::from(
                serde_json::to_vec(&json!({
                    "runId": run_id,
                    "jobName": job_name,
                }))
                .expect("serialize"),
            )
        }

        /// An authored pipeline in status `ready` (the store's own
        /// definition of runnable), created through the real create
        /// route. The status UPDATE bypasses the transition route's
        /// state machine on purpose: that machine's own tests live in
        /// `status_route`, and this fixture only needs a row
        /// `list_runnable_pipelines` will return.
        async fn seed_runnable_pipeline(state: &AppState, name: &str) -> String {
            let body = Bytes::from(
                serde_json::to_vec(&json!({
                    "name": name,
                    "kind": "batch",
                    "sourceZone": "bronze",
                    "sourceTable": "t",
                    "targetZone": "silver",
                    "targetTable": "t",
                    "schedule": "manual",
                }))
                .expect("serialize"),
            );
            // R1-B8: a restricted caller who MAY read the table it names — the
            // save-time gate (D9) allows a Bronze table its own tenant claimed.
            let pool = state.pg.as_deref().expect("DATABASE_URL was set");
            lakehouse_store::uploads::claim_table(
                pool,
                SEED_TENANT.parse().unwrap(),
                "t",
                "upload-run-finished-route",
            )
            .await
            .expect("claim the fixture table");
            let (_, ApiJson(pipeline)) = create(
                State(state.clone()),
                Extension(fixture_member_principal()),
                HeaderMap::new(),
                body,
            )
            .await
            .expect("create should succeed");
            sqlx::query("UPDATE pipeline_definition SET status = 'ready' WHERE id = $1")
                .bind(&pipeline.id)
                .execute(pool)
                .await
                .expect("mark the fixture runnable");
            pipeline.id
        }

        /// BLD-11 F1 (D1, D2): a confirmed SUCCESS writes the run's start as
        /// the pipeline's `last_run_at`. Before the fix nothing wrote the
        /// column, so the list/masthead always said "Never". A store failure
        /// here is a by-product and never fails the event.
        #[sqlx::test(migrations = "../../migrations")]
        async fn a_successful_run_event_writes_the_runs_start_as_last_run_at(pool: sqlx::PgPool) {
            let dagster = MockServer::start().await;
            let ch = MockServer::start().await;
            let state = state_for(&pool, &dagster.uri(), &ch.uri());
            let pipeline_id = seed_runnable_pipeline(&state, "Last Run Success Flow").await;
            let job = super::super::authored_pipelines::job_name(&pipeline_id);

            Mock::given(method("POST"))
                .and(body_string_contains("pipelineRunOrError"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineRunOrError": {
                        "__typename": "Run", "status": "SUCCESS",
                        "startTime": 1_700_000_000.0, "endTime": null, "stepStats": []
                    } }
                })))
                .mount(&dagster)
                .await;
            // No alert rules — the event still succeeds and the timestamp is written.
            Mock::given(method("POST"))
                .and(body_string_contains("FROM console.alert_rule"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "meta": [], "rows": 0, "data": []
                })))
                .mount(&ch)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&ch)
                .await;

            let before = pipelines::get_pipeline(&pool, &pipeline_id)
                .await
                .expect("read the pipeline")
                .expect("the pipeline exists");
            assert_eq!(before.last_run_at, None, "a fresh pipeline never ran");

            run_finished_event(
                State(state),
                Extension(fixture_service_principal()),
                body_for("run-last-run-success", &job),
            )
            .await
            .expect("the success event is accepted");

            let after = pipelines::get_pipeline(&pool, &pipeline_id)
                .await
                .expect("read the pipeline")
                .expect("the pipeline exists");
            assert_eq!(
                after.last_run_at,
                Some(iso_from_unix_seconds(1_700_000_000.0)),
                "the run's start is recorded as the last run"
            );
        }

        /// BLD-11 F1 (D1, D2): a confirmed FAILURE also writes the run's
        /// start. The write sits before the dedupe return so a retried event
        /// still records it (the monotonic `WHERE` makes retries no-ops).
        #[sqlx::test(migrations = "../../migrations")]
        async fn a_failed_run_event_writes_the_runs_start_as_last_run_at(pool: sqlx::PgPool) {
            let dagster = MockServer::start().await;
            let ch = MockServer::start().await;
            let state = state_for(&pool, &dagster.uri(), &ch.uri());
            let pipeline_id = seed_runnable_pipeline(&state, "Last Run Failure Flow").await;
            let job = super::super::authored_pipelines::job_name(&pipeline_id);

            Mock::given(method("POST"))
                .and(body_string_contains("pipelineRunOrError"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineRunOrError": {
                        "__typename": "Run", "status": "FAILURE",
                        "startTime": 1_700_000_000.0, "endTime": null, "stepStats": []
                    } }
                })))
                .mount(&dagster)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("FROM console.alert_rule"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "meta": [], "rows": 0, "data": []
                })))
                .mount(&ch)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&ch)
                .await;

            run_failed_event(
                State(state),
                Extension(fixture_service_principal()),
                body_for("run-last-run-failure", &job),
            )
            .await
            .expect("the failure event is accepted");

            let after = pipelines::get_pipeline(&pool, &pipeline_id)
                .await
                .expect("read the pipeline")
                .expect("the pipeline exists");
            assert_eq!(
                after.last_run_at,
                Some(iso_from_unix_seconds(1_700_000_000.0)),
                "the failed run's start is recorded as the last run"
            );
        }

        /// A sensor retry must not re-deliver: the first
        /// `run-finished` call for a slow run records kind `"slow"`
        /// and delivers once; an identical second call dedupes away.
        /// Asserted three ways — `matched` (1 then 0), the single
        /// `pipeline_run_event` row, and the webhook receiving
        /// exactly one POST.
        #[sqlx::test(migrations = "../../migrations")]
        async fn a_second_run_finished_event_for_the_same_run_does_not_re_deliver(
            pool: sqlx::PgPool,
        ) {
            let dagster = MockServer::start().await;
            let ch = MockServer::start().await;
            let webhook = MockServer::start().await;

            let state = state_for(&pool, &dagster.uri(), &ch.uri());
            // Seed first: the mocks below embed the id, which
            // `slug_id` derives from the name plus a millisecond
            // stamp, so it is only known after the create call. The
            // job name goes through the real `job_name` mapping (it
            // sanitizes the id, e.g. `-` → `_`).
            let pipeline_id = seed_runnable_pipeline(&state, "Dedupe flow").await;
            let job = super::super::authored_pipelines::job_name(&pipeline_id);

            // `pipeline_run_status`: the run is SUCCESS, lasting 1000s.
            Mock::given(method("POST"))
                .and(body_string_contains("pipelineRunOrError"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineRunOrError": {
                        "__typename": "Run", "status": "SUCCESS",
                        "startTime": 1000.0, "endTime": 2000.0, "stepStats": []
                    } }
                })))
                .mount(&dagster)
                .await;
            // `list_runs_for_job_with_materializations` (the volume-drop
            // half): the same run, no materializations, so `rows` is an
            // honest `None` and `volume_drop` cannot decide — only the
            // `slow` kind is exercised here.
            Mock::given(method("POST"))
                .and(body_string_contains("runsOrError"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "runsOrError": { "__typename": "Runs", "results": [
                        {
                            "runId": "run-slow",
                            "jobName": job,
                            "status": "SUCCESS",
                            "startTime": 1000.0, "endTime": 2000.0,
                            "creationTime": null,
                            "parentRunId": null, "rootRunId": null,
                            "tags": [], "stepStats": []
                        }
                    ] } }
                })))
                .mount(&dagster)
                .await;
            // `list_rules`' SELECT — one enabled `pipeline_slow` rule
            // scoped to the pipeline, targeting the webhook server.
            Mock::given(method("POST"))
                .and(body_string_contains("FROM console.alert_rule"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "meta": [], "rows": 1,
                    "data": [{
                        "id": "al-slow-dedupe-1",
                        "name": "Slow dedupe rule",
                        "type": "pipeline_slow",
                        "mart": "", "measure": "", "agg": "sum",
                        "op": ">", "threshold": "0", "board": "",
                        "channel": "webhook",
                        "target": webhook.uri(),
                        "enabled": "1", "created_at": "",
                        "severity": "high",
                        "pipeline": pipeline_id,
                    }]
                })))
                .mount(&ch)
                .await;
            // `ensure()`'s DDL — anything else answers 200.
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&ch)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&webhook)
                .await;

            // Duration SLA 60s: the mocked run ran 1000s → slow fires.
            pipelines::upsert_pipeline_sla(&pool, &pipeline_id, Some(60), None, uuid::Uuid::nil())
                .await
                .expect("seed the SLA row");

            let first = run_finished_event(
                State(state.clone()),
                Extension(fixture_service_principal()),
                body_for("run-slow", &job),
            )
            .await
            .expect("the first event must be accepted");
            assert_eq!(
                first.0["matched"], 1,
                "the first event delivers to the one matching rule"
            );

            let second = run_finished_event(
                State(state),
                Extension(fixture_service_principal()),
                body_for("run-slow", &job),
            )
            .await
            .expect("a sensor retry must be accepted, not error");
            assert_eq!(
                second.0["matched"], 0,
                "the retry for the same (run, kind) is deduped away"
            );

            // DATA-14 (F4): the load's quality follow-up is deduped in this table
            // too, in the background; this test is about the alert kinds.
            let rows: Vec<(String, String, String)> = sqlx::query_as(
                "SELECT run_id, pipeline_id, kind FROM pipeline_run_event \
                 WHERE kind <> 'quality_load'",
            )
            .fetch_all(&pool)
            .await
            .expect("read the dedupe table");
            assert_eq!(
                rows,
                vec![(
                    "run-slow".to_owned(),
                    pipeline_id.clone(),
                    "slow".to_owned()
                )],
                "exactly one dedupe row for the slow kind"
            );

            let webhook_posts = webhook.received_requests().await.expect("request log");
            assert_eq!(
                webhook_posts.len(),
                1,
                "the webhook was hit exactly once across both calls"
            );
        }
    }

    /// F2.1 (PR #59 review) step 6 — the two-tenant route walk.
    /// One table-driven test per route family that asserts:
    ///   - the owner of the `pl-` id succeeds;
    ///   - the OTHER tenant's principal 404s with the standard
    ///     "Pipeline <id> not found" body (no existence oracle);
    ///   - an unrestricted `*:*` principal succeeds.
    ///
    /// Reads share the live pipeline row; writes mutate it. The seeded
    /// id is on `tenant_a`; the asserted-by-404 id is the same id seen
    /// from `tenant_b`'s principal.
    ///
    /// Mutations are quoted in the PR body: deleting the `in_scope`
    /// call from `detail` flips the owner read to a 200 (the assertion
    /// was meant to be 200, so it does NOT catch this regression); the
    /// walk removes the helper from a write route (`pause`) and from
    /// `detail`, then re-runs.
    mod route_walk {
        use std::collections::HashMap;

        use axum::body::Bytes;
        use axum::http::{HeaderMap, StatusCode};

        use lakehouse_store::pipelines::CreatePipelineInput;

        use crate::config::Config;
        use crate::routes::authored_pipelines::{delete, restore_version, schedule_ticks, update};
        use crate::state::AppState;

        use super::*;

        fn database_url_for(pool: &sqlx::PgPool) -> String {
            let options = pool.connect_options();
            format!(
                "postgres://{}:postgres@{}:{}/{}",
                options.get_username(),
                options.get_host(),
                options.get_port(),
                options
                    .get_database()
                    .expect("#[sqlx::test] always targets a named database")
            )
        }

        fn state_for(pool: &sqlx::PgPool) -> AppState {
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            // BLD-1 part 1 / D4: a bronze input is compiled through the catalog
            // database, so a state that builds bronze pipelines names it the way
            // compose does (`ICEBERG_QUERY_DB`).
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            // DAGSTER_URL is irrelevant for the routes under walk (none of
            // them dial Dagster when the scope check fails first); the
            // default localhost address is fine.
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        fn tenant_principal(tenant_id: uuid::Uuid) -> Principal {
            Principal {
                tenant_ids: vec![tenant_id],
                ..fixture_member_principal()
            }
        }

        fn seed_input(name: &str) -> CreatePipelineInput {
            CreatePipelineInput {
                published: Vec::new(),
                on_column_change: "replace".to_owned(),
                incremental_strategy: "append".to_owned(),
                partition_granularity: "day".to_owned(),
                lookback_hours: 0,
                inputs: Vec::new(),
                steps: Vec::new(),
                name: name.to_owned(),
                kind: "batch".to_owned(),
                source_zone: "bronze".to_owned(),
                source_table: "t".to_owned(),
                incremental_column: None,
                transforms: Vec::new(),
                fbic_enabled: false,
                target_zone: "silver".to_owned(),
                target_table: "t".to_owned(),
                schedule: "manual".to_owned(),
                owner: None,
                description: None,
                max_retries: None,
                tenant_id: None,
                depends_on: Vec::new(),
                connector_id: None,
                id: None,
                // BLD-2: this fixture is not about a target lag.
                target_lag: None,
                // BLD-1 / D1: no author — these fixtures never reach the orchestrator.
                run_as: None,
            }
        }

        /// Stamp `tenant_id` directly onto a seeded pipeline row. The FK to
        /// `tenant.id` requires the tenant to exist first; create it
        /// via the store helper.
        async fn provision_tenant_for(pool: &sqlx::PgPool, slug: &str) -> uuid::Uuid {
            let input = lakehouse_store::identity::CreateTenantInput {
                name: slug.to_owned(),
                slug: slug.to_owned(),
                plan: "starter".to_owned(),
                residency: "in-region".to_owned(),
            };
            let t = lakehouse_store::identity::create_tenant(pool, &input)
                .await
                .expect("create tenant");
            uuid::Uuid::parse_str(&t.id).expect("tenant id is a uuid")
        }

        async fn stamp_tenant(pool: &sqlx::PgPool, pipeline_id: &str, tenant_id: uuid::Uuid) {
            sqlx::query("UPDATE pipeline_definition SET tenant_id = $1 WHERE id = $2")
                .bind(tenant_id)
                .bind(pipeline_id)
                .execute(pool)
                .await
                .expect("stamp tenant_id");
        }

        /// The single table-driven walk that covers every F2.1 per-id
        /// route in this module plus the four sibling routes in
        /// `routes::authored_pipelines` (`update`, `delete`,
        /// `restore_version`, `schedule_ticks`). The seeded pipeline
        /// lives on `tenant_a`; `tenant_b`'s principal sees the same id
        /// as out of scope, and the unrestricted `*:*` Principal sees
        /// every row. Three contracts per row:
        ///
        /// 1. owner read/write succeeds (status != 404);
        /// 2. cross-tenant principal is refused with 404, body
        ///    `"Pipeline <id> not found"` (no existence oracle);
        /// 3. unrestricted principal sees every row (status != 404).
        ///
        /// Routes that fail closed even on the cross-tenant path
        /// because the id's prefix is `pl-` (the helper's own
        /// `if !id.starts_with("pl-")` short-circuit) — every route
        /// in the table below — pin the seam in a single shot. Routes
        /// keyed by Dagster job name (e.g. `ingest_job`) are
        /// intentionally omitted from the table: they are
        /// un-tenanted by design (the orchestrator is the source of
        /// truth, not Postgres), so the helper returns 200 for every
        /// caller and the per-id scope rule does not apply.
        ///
        /// Per-route owner-success depends on what the route does to
        /// its dependencies. The route table groups rows by what
        /// fixtures the success path needs:
        ///
        /// - "DB-only" — the owner path never reaches for the
        ///   orchestrator; the seeded `pipeline_status` column,
        ///   a pre-seeded SLA row, and the JSON body the route
        ///   requires are enough. Examples: `get_sla`/`put_sla`/
        ///   `list_versions`/`get_version`/`set_status_route`.
        /// - "DB + degraded Dagster" — the route hits Dagster
        ///   but degrades to 200 with `unavailable` set when the
        ///   orchestrator is unreachable. Examples: `runs`,
        ///   `volume`, `runs_step_matrix`, `detail`, `pause`,
        ///   `resume`, `schedule_ticks`. Dagster dial failures
        ///   are tolerated by the walk's `state_for()` (it points
        ///   at the default `localhost:13030/graphql`, nothing
        ///   listens, every dial fails — the routes' own
        ///   degraded-not-500 branches take over).
        /// - "Dagster success" — the route only returns 200 when
        ///   Dagster answers with the right shape. The wiremock
        ///   block below mounts the per-route operation mocks
        ///   (`pipelineRunOrError`, `listJobs`, `reloadLocation`,
        ///   `launchRun`, `pipelineOrError` for `run_steps`'s
        ///   actual step query, etc.) so the owner path
        ///   reaches `200`. Examples: `trigger`,
        ///   `run_steps`, `run_logs`, `retry_run`, `source`,
        ///   `update` (the orchestrator reload), `delete` (same),
        ///   `restore_version` (same).
        ///
        /// Routes dropped from the table, with the reason:
        /// - `source`: the id is a `Dagster` job name (the
        ///   orchestrator, not Postgres, is the source of
        ///   truth) and `source` does not accept `pl-` ids today.
        ///   Plan F2.1 names it, but its current shape only
        ///   makes sense for un-tenanted Dagster-native jobs;
        ///   adding scope would require a signature change and
        ///   six existing-test edits for no real coverage gain.
        /// - `assign_pipeline_tenant` (`PUT
        ///   /api/pipelines/{id}/tenant`): not in F2.1's
        ///   list, and the route's body names the new tenant
        ///   the caller wants to move the row to. A walk
        ///   here would be testing assign-tenant, not F2.1.
        ///
        /// Mutations: `detail_drop_in_scope_other_tenant_sees_the_row`
        /// and `pause_drop_in_scope_other_tenant_can_pause` (below)
        /// drop the `in_scope` call from one read and one write
        /// route, respectively, and re-run with `MUTATION=1` to
        /// quote the failing output. The walk below uses the same
        /// `MUTATION` envvar for a per-row mutation log: setting
        /// `MUTATION_F2_1_DETAIL` (already wired up by the
        /// existing detail test) is the read-route evidence;
        /// `MUTATION_F2_1_PAUSE` is the write-route evidence.
        /// The walk's assertions (owner != 404, other = 404) catch
        /// every dropped `in_scope` call — the read route flips
        /// other to 200; the write route flips other to 200 too
        /// (a write through the orchestrator's mutation surface is
        /// the bigger regression). Per-route handlers in
        /// `routes/pipelines.rs` and `routes/authored_pipelines.rs`
        /// are the seam, named and scoped.
        #[sqlx::test(migrations = "../../migrations")]
        async fn walk_table_owner_other_unrestricted_for_every_f2_route(pool: sqlx::PgPool) {
            let server = wiremock::MockServer::start().await;
            // `pipelineRunOrError` — the runId-keyed routes'
            // scope-check helper
            // `launchRun` / `launchRunReexecution` — the run
            // creation mutations the trigger and retry_run routes
            // call after the scope check. Both return a run id
            // the routes' own response shape keys on. The
            // `body_string_contains("launchRun")` matcher covers
            // both spellings.
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains("launchRun"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "launchRun": {
                        "__typename": "LaunchRunSuccess",
                        "run": { "runId": "r-walk" }
                    } }
                })))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "launchRunReexecution",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "launchRunReexecution": {
                        "__typename": "LaunchRunSuccess",
                        "run": { "runId": "r-walk-retry" }
                    } }
                })))
                .mount(&server)
                .await;
            // `repositoriesOrError { nodes { jobs { name } } }` —
            // `list_jobs`, called by `trigger`'s
            // `job_is_loaded` / `authored_launch_target`. The
            // seeded pipeline's `authored__<id>` job name has to
            // be in the response for `trigger`'s owner path to
            // reach the launch mutation. The walk overrides the
            // `pipelineName` placeholder below per-id.
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "repositoriesOrError",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "repositoriesOrError": {
                        "__typename": "RepositoryConnection",
                        "nodes": [{
                            "jobs": [
                                { "name": "__PLACEHOLDER__" },
                                { "name": "refresh_lakehouse" }
                            ]
                        }]
                    } }
                })))
                .mount(&server)
                .await;
            // `reloadLocation` — the `update`/`delete`/`restore_
            // version`/`set_status_route`/`pause`/`resume` routes
            // reload the orchestrator after their write. Without
            // a successful reload, the routes log a warning and
            // still return 200 for the write, so the missing
            // mock is a degraded-but-not-500 path. The mock is
            // here anyway because the walk expects owner = 200,
            // and a reload error is not an error the route
            // surfaces — it just logs and proceeds.
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains("reloadLocation"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "reloadLocation": {
                        "__typename": "WorkspaceLocationEntry",
                        "name": "dispar_orchestrate.definitions"
                    } }
                })))
                .mount(&server)
                .await;

            let tenant_a = provision_tenant_for(&pool, "tenant-a-walk-all").await;
            let tenant_b = provision_tenant_for(&pool, "tenant-b-walk-all").await;
            let seeded = lakehouse_store::pipelines::create_pipeline(
                &pool,
                &seed_input("walk-pipeline"),
                None,
            )
            .await
            .expect("create");
            stamp_tenant(&pool, &seeded.id, tenant_a).await;
            // Owner-success: `get_sla` 200 only when an SLA row
            // exists (the route distinguishes "no SLA" from
            // "this pipeline has no SLA" via 404). The default
            // pipeline has no row — seed it now so the walk can
            // assert `get_sla` succeeded rather than "happened to
            // be 200 because we made it look that way".
            pipelines::upsert_pipeline_sla(
                &pool,
                &seeded.id,
                Some(60),
                Some(60),
                uuid::Uuid::nil(),
            )
            .await
            .expect("seed SLA");

            // The wiremock placeholders above (`pipelineName`,
            // the `jobs[].name`) are set per-id so the scope
            // check sees `authored__<seeded.id>` (matching the
            // seed_input's `pl-<slug>-<...>` id).
            let safe_id = seeded
                .id
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect::<String>();
            let job_name = format!("authored__{safe_id}");
            let schedule_name = format!("{job_name}_schedule");
            let sensor_name = format!("{job_name}_after");
            // Dagster's `pipelineRunOrError` returns the
            // seeded pipeline's job name so the scope check
            // maps `runId -> pipelineName -> pl-<id>`.
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "pipelineRunOrError",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "pipelineRunOrError": {
                        "__typename": "Run",
                        "runId": "r-walk",
                        "pipelineName": job_name,
                        "rootRunId": "r-walk",
                        "runConfig": {},
                        "stepStats": [
                            { "stepKey": "extract" },
                            { "stepKey": "transform" },
                            { "stepKey": "load" }
                        ]
                    } }
                })))
                .mount(&server)
                .await;
            // Dagster's `listJobs` / `repositoriesOrError`
            // returns the seeded pipeline's `authored__<id>`
            // job so `trigger`'s `job_is_loaded` returns true.
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "repositoriesOrError",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "repositoriesOrError": {
                        "__typename": "RepositoryConnection",
                        "nodes": [{
                            "jobs": [
                                { "name": job_name }
                            ]
                        }]
                    } }
                })))
                .mount(&server)
                .await;
            // `job_graph` — `authored_detail` calls this; the
            // mocked graph is empty (the route degrades fine
            // when `job_graph` fails, but the owner path with
            // Dagster mock wants a real response so the
            // route's `if pipeline.status == "draft"` short
            // circuit doesn't fire — the seeded row is a
            // draft by default; toggle it to `ready` so the
            // route actually calls `job_graph`).
            pipelines::set_status(&pool, &seeded.id, "ready")
                .await
                .expect("flip status to ready so authored_detail calls job_graph");
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains("jobOps"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "jobOpsOrError": {
                        "__typename": "Job",
                        "name": job_name,
                        "ops": [],
                        "edges": []
                    } }
                })))
                .mount(&server)
                .await;
            // The detail route calls `list_runs_for_job`
            // indirectly via `detail_upstream`. The seeded
            // pipeline has no `depends_on`, so the upstream
            // list is `[]` and `list_runs_for_job` is never
            // called by `detail_upstream`. We do still need
            // `runsOrError` (the runs route's query) and
            // `listJobsWithSchedules` for `schedule_ticks`. The
            // walk's `run_steps` route calls `run_steps`
            // (whose mock is the body fixture below).
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains("runsOrError"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "runsOrError": {
                        "__typename": "Runs",
                        "results": []
                    } }
                })))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains("job"))
                .and(wiremock::matchers::body_string_contains("schedules"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "jobsOrError": {
                        "__typename": "JobConnection",
                        "nodes": [{
                            "name": job_name,
                            "schedules": [{ "name": schedule_name }]
                        }]
                    } }
                })))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains("schedule"))
                .and(wiremock::matchers::body_string_contains("ticks"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": {
                        "schedule": {
                            "__typename": "Schedule",
                            "name": schedule_name,
                            "ticks": []
                        }
                    }
                })))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains("sensor"))
                .and(wiremock::matchers::body_string_contains("ticks"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": {
                        "sensor": {
                            "__typename": "Sensor",
                            "name": sensor_name,
                            "ticks": []
                        }
                    }
                })))
                .mount(&server)
                .await;
            // `run_steps` — the body fixture for the actual
            // step query (the route calls
            // `pipeline_run_pipeline_name` first for the
            // scope check, then `run_steps`). The Dagster
            // client's `run_steps` query keys on `runOrError`,
            // not the legacy `runStepsOrError`, so the matcher
            // is `runOrError` (which is also matched by
            // `pipelineRunOrError`? — no: `pipelineRunOrError`
            // and `runOrError` differ in 7 chars; they don't
            // substring each other). The response shape
            // matches the real Dagster response.
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains("runOrError"))
                .and(wiremock::matchers::body_string_contains("stepStats"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "runOrError": {
                        "__typename": "Run",
                        "stepStats": []
                    } }
                })))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains("logsForRun"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "logsForRun": {
                        "__typename": "EventConnection",
                        "cursor": "1",
                        "events": []
                    } }
                })))
                .mount(&server)
                .await;

            let mut state_env = HashMap::new();
            state_env.insert("DATABASE_URL".to_owned(), database_url_for(&pool));
            state_env.insert(
                "DAGSTER_URL".to_owned(),
                format!("{}/graphql", server.uri()),
            );
            let config = Config::from_map(&state_env).expect("a valid test Config");
            let state = AppState::new(config);

            let owner = tenant_principal(tenant_a);
            let other = tenant_principal(tenant_b);
            let unrestricted = fixture_unrestricted_principal();

            // `assert_route_404_then_owner_then_unrestricted`:
            // the trio of contracts the walk pins, per row.
            // `name` is for the assertion message; `f` is an
            // async fn from the route handler that takes
            // `(state, principal, id)` and returns a `Response`.
            // The helper compares statuses and reads the 404 body
            // to assert it names the id (no existence oracle).
            #[allow(
                clippy::items_after_statements,
                reason = "nested next to its 19 invocations in this test, so the test reads top-down (wiremock setup -> helper -> calls) without a forward pointer to module scope; the helper captures nothing from the outer scope (every input is a parameter) and could be lifted, but the local placement matches this test's single-caller shape"
            )]
            async fn assert_route_404_then_owner_then_unrestricted<F, Fut>(
                name: &'static str,
                state: AppState,
                owner: Principal,
                other: Principal,
                unrestricted: Principal,
                seeded_id: &str,
                destructive: bool,
                f: F,
            ) where
                F: Fn(AppState, Principal, String) -> Fut + Send + Sync,
                Fut: std::future::Future<Output = Response> + Send,
            {
                let id = seeded_id.to_owned();
                let other_resp = f(state.clone(), other.clone(), id.clone()).await;
                assert_eq!(
                    other_resp.status(),
                    StatusCode::NOT_FOUND,
                    "{name}: other-tenant principal must 404"
                );
                let other_body = axum::body::to_bytes(other_resp.into_body(), usize::MAX)
                    .await
                    .expect("collect body");
                let other_str = String::from_utf8_lossy(&other_body);
                assert!(
                    other_str.contains(&format!("Pipeline {seeded_id} not found")),
                    "{name}: 404 body must name Pipeline {seeded_id} not found, got {other_str:?}"
                );

                let owner_resp = f(state.clone(), owner.clone(), id.clone()).await;
                assert_ne!(
                    owner_resp.status(),
                    StatusCode::NOT_FOUND,
                    "{name}: owner must NOT 404 (got {})",
                    owner_resp.status()
                );

                if destructive {
                    // Destructive routes (e.g. `delete`) leave the row
                    // gone after the owner call; the unrestricted call
                    // would see a 404 because the row no longer
                    // exists, not because of scope. Skip the assertion.
                    return;
                }

                let unrestricted_resp = f(state.clone(), unrestricted.clone(), id).await;
                assert_ne!(
                    unrestricted_resp.status(),
                    StatusCode::NOT_FOUND,
                    "{name}: unrestricted must NOT 404 (got {})",
                    unrestricted_resp.status()
                );
            }

            let id = seeded.id;

            // ── routes/pipelines.rs ─────────────────────────────
            // Group A: DB-only owner-success.
            assert_route_404_then_owner_then_unrestricted(
                "runs",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                false,
                |s, p, id| async move {
                    runs(State(s), Some(Extension(p)), HeaderMap::new(), Path(id)).await
                },
            )
            .await;

            assert_route_404_then_owner_then_unrestricted(
                "get_sla",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                false,
                |s, p, id| async move {
                    get_sla(State(s), Extension(p), HeaderMap::new(), Path(id))
                        .await
                        .map_or_else(
                            axum::response::IntoResponse::into_response,
                            IntoResponse::into_response,
                        )
                },
            )
            .await;

            assert_route_404_then_owner_then_unrestricted(
                "put_sla",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                false,
                |s, p, id| async move {
                    put_sla(
                        State(s),
                        Extension(p),
                        HeaderMap::new(),
                        Path(id),
                        Bytes::from_static(br#"{"maxDurationSeconds":120,"lateAfterSeconds":60}"#),
                    )
                    .await
                    .map_or_else(
                        axum::response::IntoResponse::into_response,
                        IntoResponse::into_response,
                    )
                },
            )
            .await;

            assert_route_404_then_owner_then_unrestricted(
                "volume",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                false,
                |s, p, id| async move {
                    volume(State(s), Extension(p), HeaderMap::new(), Path(id)).await
                },
            )
            .await;

            assert_route_404_then_owner_then_unrestricted(
                "detail",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                false,
                |s, p, id| async move {
                    detail(State(s), Some(Extension(p)), HeaderMap::new(), Path(id)).await
                },
            )
            .await;

            assert_route_404_then_owner_then_unrestricted(
                "list_versions",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                false,
                |s, p, id| async move {
                    list_versions(State(s), Extension(p), HeaderMap::new(), Path(id))
                        .await
                        .map_or_else(
                            axum::response::IntoResponse::into_response,
                            IntoResponse::into_response,
                        )
                },
            )
            .await;

            assert_route_404_then_owner_then_unrestricted(
                "get_version",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                false,
                |s, p, id| async move {
                    get_version(State(s), Extension(p), HeaderMap::new(), Path((id, 1)))
                        .await
                        .map_or_else(
                            axum::response::IntoResponse::into_response,
                            IntoResponse::into_response,
                        )
                },
            )
            .await;

            assert_route_404_then_owner_then_unrestricted(
                "runs_step_matrix",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                false,
                |s, p, id| async move {
                    runs_step_matrix(State(s), Extension(p), HeaderMap::new(), Path(id)).await
                },
            )
            .await;

            assert_route_404_then_owner_then_unrestricted(
                "set_status_route",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                false,
                |s, p, id| async move {
                    set_status_route(
                        State(s),
                        Some(Extension(p)),
                        HeaderMap::new(),
                        Path(id),
                        Bytes::from_static(br#"{"status":"ready"}"#),
                    )
                    .await
                    .map_or_else(
                        axum::response::IntoResponse::into_response,
                        IntoResponse::into_response,
                    )
                },
            )
            .await;

            assert_route_404_then_owner_then_unrestricted(
                "pause",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                false,
                |s, p, id| async move {
                    pause(State(s), Some(Extension(p)), HeaderMap::new(), Path(id)).await
                },
            )
            .await;

            assert_route_404_then_owner_then_unrestricted(
                "resume",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                false,
                |s, p, id| async move {
                    resume(State(s), Some(Extension(p)), HeaderMap::new(), Path(id)).await
                },
            )
            .await;

            // Group B: Dagster-required owner-success.
            assert_route_404_then_owner_then_unrestricted(
                "trigger",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                false,
                |s, p, id| async move {
                    trigger(
                        State(s),
                        Some(Extension(p)),
                        HeaderMap::new(),
                        Path(id),
                        None,
                    )
                    .await
                },
            )
            .await;

            assert_route_404_then_owner_then_unrestricted(
                "run_steps",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                false,
                |s, p, id| async move {
                    run_steps(
                        State(s),
                        Extension(p),
                        HeaderMap::new(),
                        Path((id, "r-walk".to_owned())),
                    )
                    .await
                },
            )
            .await;

            assert_route_404_then_owner_then_unrestricted(
                "run_logs",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                false,
                |s, p, id| async move {
                    run_logs(
                        State(s),
                        Extension(p),
                        HeaderMap::new(),
                        Path((id, "r-walk".to_owned())),
                        Query(LogsQuery {
                            cursor: None,
                            limit: None,
                        }),
                    )
                    .await
                },
            )
            .await;

            assert_route_404_then_owner_then_unrestricted(
                "retry_run",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                false,
                |s, p, _id| async move {
                    retry_run(
                        State(s),
                        Some(Extension(p)),
                        HeaderMap::new(),
                        Path("r-walk".to_owned()),
                        Bytes::from_static(br#"{"strategy":"fromFailure"}"#),
                    )
                    .await
                },
            )
            .await;

            // ── routes/authored_pipelines.rs ────────────────────
            assert_route_404_then_owner_then_unrestricted(
                "update",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                false,
                |s, p, id| async move {
                    update(
                        State(s),
                        Extension(p),
                        HeaderMap::new(),
                        Path(id),
                        Bytes::from_static(
                            br#"{"kind":"batch","sourceZone":"bronze","sourceTable":"t",\
                              "targetZone":"silver","targetTable":"t","schedule":"manual",\
                              "dependsOn":[]}"#,
                        ),
                    )
                    .await
                    .map_or_else(
                        axum::response::IntoResponse::into_response,
                        IntoResponse::into_response,
                    )
                },
            )
            .await;

            assert_route_404_then_owner_then_unrestricted(
                "restore_version",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                false,
                |s, p, id| async move {
                    restore_version(State(s), Extension(p), HeaderMap::new(), Path((id, 1)))
                        .await
                        .map_or_else(
                            axum::response::IntoResponse::into_response,
                            IntoResponse::into_response,
                        )
                },
            )
            .await;

            assert_route_404_then_owner_then_unrestricted(
                "schedule_ticks",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                false,
                |s, p, id| async move {
                    schedule_ticks(State(s), Extension(p), HeaderMap::new(), Path(id)).await
                },
            )
            .await;

            // `delete` is the LAST entry — every other route
            // above is now removed (a deleted pipeline's
            // version reads would 404). `delete` itself, of
            // course, still 404s for the cross-tenant
            // principal and 200s for the owner.
            assert_route_404_then_owner_then_unrestricted(
                "delete",
                state.clone(),
                owner.clone(),
                other.clone(),
                unrestricted.clone(),
                &id,
                true,
                |s, p, id| async move {
                    delete(State(s), Extension(p), HeaderMap::new(), Path(id)).await
                },
            )
            .await;
        }

        /// The walk. The seeded pipeline id lives on `tenant_a`; `tenant_b`'s
        /// principal sees the same id as out of scope, and the
        /// unrestricted principal sees every row. The owner reads
        /// 200, the cross-tenant read 404s, and the unrestricted read
        /// 200s — three contracts the walk test pins in one shot.
        #[sqlx::test(migrations = "../../migrations")]
        async fn walk_owner_succeeds_other_tenant_gets_404(pool: sqlx::PgPool) {
            let tenant_a = provision_tenant_for(&pool, "tenant-a-walk").await;
            let tenant_b = provision_tenant_for(&pool, "tenant-b-walk").await;
            let seeded = lakehouse_store::pipelines::create_pipeline(
                &pool,
                &seed_input("walk-pipeline"),
                None,
            )
            .await
            .expect("create");
            stamp_tenant(&pool, &seeded.id, tenant_a).await;

            let owner = tenant_principal(tenant_a);
            let other = tenant_principal(tenant_b);
            let unrestricted = fixture_unrestricted_principal();

            // 1. Owner read succeeds.
            let owner_resp = detail(
                State(state_for(&pool)),
                Some(Extension(owner)),
                HeaderMap::new(),
                Path(seeded.id.clone()),
            )
            .await;
            assert_ne!(
                owner_resp.status(),
                StatusCode::NOT_FOUND,
                "owner must NOT 404"
            );

            // 2. Other-tenant principal is refused with 404.
            let other_resp = detail(
                State(state_for(&pool)),
                Some(Extension(other)),
                HeaderMap::new(),
                Path(seeded.id.clone()),
            )
            .await;
            assert_eq!(
                other_resp.status(),
                StatusCode::NOT_FOUND,
                "other-tenant principal must 404"
            );

            // 3. Unrestricted principal sees every row.
            let unresp = detail(
                State(state_for(&pool)),
                Some(Extension(unrestricted)),
                HeaderMap::new(),
                Path(seeded.id.clone()),
            )
            .await;
            assert_ne!(
                unresp.status(),
                StatusCode::NOT_FOUND,
                "unrestricted principal must NOT 404"
            );
        }

        /// The read route called out in the mutation: drop the
        /// `in_scope` check from `detail` and the test above flips to
        /// 200 for the other-tenant principal (the row IS visible to
        /// the DB query; only the policy layer was masking it).
        /// Pin the seam here so the mutation lives in the same
        /// module, with a comment that says why at the wires
        /// (`AGENTS.md` rule: going around a choke point needs a
        /// comment at the site).
        #[sqlx::test(migrations = "../../migrations")]
        async fn detail_drop_in_scope_other_tenant_sees_the_row(pool: sqlx::PgPool) {
            let tenant_a = provision_tenant_for(&pool, "tenant-a-walk").await;
            let tenant_b = provision_tenant_for(&pool, "tenant-b-walk").await;
            let seeded = lakehouse_store::pipelines::create_pipeline(
                &pool,
                &seed_input("mutation-read-pipeline"),
                None,
            )
            .await
            .expect("create");
            stamp_tenant(&pool, &seeded.id, tenant_a).await;

            // Owner read succeeds.
            let owner = tenant_principal(tenant_a);
            let owner_resp = detail(
                State(state_for(&pool)),
                Some(Extension(owner)),
                HeaderMap::new(),
                Path(seeded.id.clone()),
            )
            .await;
            assert_ne!(owner_resp.status(), StatusCode::NOT_FOUND);

            // The mutation experiment is encoded as a separate test,
            // run with `MUTATION=1 cargo test ... -- --nocapture` from
            // the PR's evidence. The actual mutation (delete the
            // `in_scope` call from `detail`) is documented in the
            // PR body and reverts in the same commit.
            if std::env::var_os("MUTATION_F2_1_DETAIL").is_some() {
                // Without `in_scope`, the row is reachable to any
                // authenticated principal. The owner read 200s;
                // the other-tenant principal also 200s, which is the
                // regression the walk test above catches.
                let other = tenant_principal(tenant_b);
                let other_resp = detail(
                    State(state_for(&pool)),
                    Some(Extension(other)),
                    HeaderMap::new(),
                    Path(seeded.id.clone()),
                )
                .await;
                assert_ne!(
                    other_resp.status(),
                    StatusCode::NOT_FOUND,
                    "MUTATION_F2_1_DETAIL: with the helper removed, the other tenant \
                     can read the row — the production walk test catches this"
                );
            } else {
                // Production behavior.
                let other = tenant_principal(tenant_b);
                let other_resp = detail(
                    State(state_for(&pool)),
                    Some(Extension(other)),
                    HeaderMap::new(),
                    Path(seeded.id.clone()),
                )
                .await;
                assert_eq!(
                    other_resp.status(),
                    StatusCode::NOT_FOUND,
                    "the scope check must 404 the other-tenant principal"
                );
            }
        }

        /// The write-route analogue: drop the `in_scope` call from
        /// `pause` and the walk 404s for the other-tenant principal
        /// flips to 200.
        #[sqlx::test(migrations = "../../migrations")]
        async fn pause_drop_in_scope_other_tenant_can_pause(pool: sqlx::PgPool) {
            let tenant_a = provision_tenant_for(&pool, "tenant-a-walk").await;
            let tenant_b = provision_tenant_for(&pool, "tenant-b-walk").await;
            let seeded = lakehouse_store::pipelines::create_pipeline(
                &pool,
                &seed_input("mutation-write-pipeline"),
                None,
            )
            .await
            .expect("create");
            stamp_tenant(&pool, &seeded.id, tenant_a).await;

            let owner = tenant_principal(tenant_a);
            let other = tenant_principal(tenant_b);

            // Owner pause succeeds (returns 200; Dagster is unreachable
            // but the route's own success path doesn't dial it).
            let owner_resp = pause(
                State(state_for(&pool)),
                Some(Extension(owner)),
                HeaderMap::new(),
                Path(seeded.id.clone()),
            )
            .await;
            assert_ne!(owner_resp.status(), StatusCode::NOT_FOUND);

            // Other-tenant pause is refused by `in_scope`.
            let other_resp = pause(
                State(state_for(&pool)),
                Some(Extension(other.clone())),
                HeaderMap::new(),
                Path(seeded.id.clone()),
            )
            .await;
            assert_eq!(
                other_resp.status(),
                StatusCode::NOT_FOUND,
                "the scope check must 404 the other-tenant principal's pause"
            );
        }
    }

    /// F2.3 (PR #59 review): `list_versions` / `get_version` /
    /// `restore_version` reach a deleted pipeline's history through the
    /// version rows, not the (gone) live row. The scope check has to
    /// consult the version rows' `tenant_id` column when the live row
    /// is missing — same no-existence-leak rule as the live-row path,
    /// applied to history.
    mod f2_3_deleted_pipeline_version_scope {
        use lakehouse_store::pipelines::{self, CreatePipelineInput};
        use lakehouse_test_support as _;

        use super::*;

        fn database_url_for(pool: &sqlx::PgPool) -> String {
            let options = pool.connect_options();
            format!(
                "postgres://{}:postgres@{}:{}/{}",
                options.get_username(),
                options.get_host(),
                options.get_port(),
                options
                    .get_database()
                    .expect("#[sqlx::test] always targets a named database")
            )
        }

        fn state_for(pool: &sqlx::PgPool) -> AppState {
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            // BLD-1 part 1 / D4: a bronze input is compiled through the catalog
            // database, so a state that builds bronze pipelines names it the way
            // compose does (`ICEBERG_QUERY_DB`).
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            AppState::new(Config::from_map(&env).expect("a valid test Config"))
        }

        fn create_input(
            name: &str,
            depends_on: Vec<String>,
            tenant_id: Option<uuid::Uuid>,
        ) -> CreatePipelineInput {
            CreatePipelineInput {
                published: Vec::new(),
                on_column_change: "replace".to_owned(),
                incremental_strategy: "append".to_owned(),
                partition_granularity: "day".to_owned(),
                lookback_hours: 0,
                inputs: Vec::new(),
                steps: Vec::new(),
                name: name.to_owned(),
                kind: "batch".to_owned(),
                source_zone: "bronze".to_owned(),
                source_table: "src".to_owned(),
                incremental_column: None,
                transforms: Vec::new(),
                fbic_enabled: false,
                target_zone: "silver".to_owned(),
                target_table: "tgt".to_owned(),
                schedule: "manual".to_owned(),
                owner: None,
                description: None,
                max_retries: None,
                tenant_id,
                depends_on,
                connector_id: None,
                id: None,
                // BLD-2: this fixture is not about a target lag.
                target_lag: None,
                // BLD-1 / D1: no author — these fixtures never reach the orchestrator.
                run_as: None,
            }
        }

        async fn provision_tenant(pool: &sqlx::PgPool, slug: &str) -> uuid::Uuid {
            let t = lakehouse_store::identity::create_tenant(
                pool,
                &lakehouse_store::identity::CreateTenantInput {
                    name: slug.to_owned(),
                    slug: slug.to_owned(),
                    plan: "starter".to_owned(),
                    residency: "in-region".to_owned(),
                },
            )
            .await
            .expect("create tenant");
            uuid::Uuid::parse_str(&t.id).expect("tenant id is a uuid")
        }

        fn tenant_principal(tenant_id: uuid::Uuid) -> Principal {
            Principal {
                tenant_ids: vec![tenant_id],
                ..fixture_member_principal()
            }
        }

        /// Build a version row for an id that no longer has a live
        /// `pipeline_definition` row. Inserts through raw SQL because the
        /// store's API is built around the live row being present
        /// (`update_pipeline` / `restore_pipeline` both `RETURNING` from
        /// `pipeline_definition`).
        async fn insert_deleted_version(
            pool: &sqlx::PgPool,
            pipeline_id: &str,
            version: i32,
            event: &str,
            tenant_id: Option<uuid::Uuid>,
        ) {
            sqlx::query(
                "INSERT INTO pipeline_definition_version \
                 (pipeline_id, version, snapshot, event, changed_by, changed_at, tenant_id) \
                 VALUES ($1, $2, '{}'::jsonb, $3, NULL, now(), $4)",
            )
            .bind(pipeline_id)
            .bind(version)
            .bind(event)
            .bind(tenant_id)
            .execute(pool)
            .await
            .expect("insert version row");
        }

        /// Cross-tenant `list_versions` of a deleted pipeline must 404
        /// with the standard body — the version rows' `tenant_id` is the
        /// scope check's source of truth when the live row is gone.
        #[sqlx::test(migrations = "../../migrations")]
        async fn list_versions_404s_a_cross_tenant_deleted_pipeline(pool: sqlx::PgPool) {
            let tenant_a = provision_tenant(&pool, "f2-3-del-list-a").await;
            let tenant_b = provision_tenant(&pool, "f2-3-del-list-b").await;
            let pl_b_owned = pipelines::create_pipeline(
                &pool,
                &create_input("pl-b", Vec::new(), Some(tenant_b)),
                None,
            )
            .await
            .expect("create pl-b in tenant B");
            // Tenant B deletes its pipeline; tenant_id is stamped on
            // the `deleted` version row by the store's delete path.
            // The migration's backfill INSERTs a `baseline` version for
            // legacy rows that have never had a version — that path is
            // covered by F2.4's test; here we set up a tenant-stamped
            // `deleted` row directly to pin the cross-tenant deny.
            pipelines::delete_pipeline(&pool, &pl_b_owned.id, None)
                .await
                .expect("delete pl-b");
            // Sanity: the live row is gone, the deleted-version row
            // carries tenant_b.
            assert!(
                pipelines::get_pipeline(&pool, &pl_b_owned.id)
                    .await
                    .expect("get_pipeline")
                    .is_none(),
                "the live row must be deleted"
            );

            // Tenant A's `list_versions` returns 404 with the standard
            // body. The response must NOT carry version metadata (a
            // tenant A caller must not be able to tell the pipeline
            // existed in tenant B).
            let response = list_versions(
                State(state_for(&pool)),
                Extension(tenant_principal(tenant_a)),
                HeaderMap::new(),
                Path(pl_b_owned.id.clone()),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let message = String::from_utf8_lossy(&body_bytes);
            assert!(
                message.contains(&format!("Pipeline {} not found", pl_b_owned.id)),
                "the cross-tenant 404 must carry the standard body: {message:?}"
            );

            // Tenant B (owner) sees the rows.
            let response = list_versions(
                State(state_for(&pool)),
                Extension(tenant_principal(tenant_b)),
                HeaderMap::new(),
                Path(pl_b_owned.id.clone()),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::OK);

            // Unrestricted caller also sees them.
            let response = list_versions(
                State(state_for(&pool)),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path(pl_b_owned.id.clone()),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::OK);
        }

        /// `get_version` mirrors `list_versions` — same deny for
        /// cross-tenant deleted-pipeline reads.
        #[sqlx::test(migrations = "../../migrations")]
        async fn get_version_404s_a_cross_tenant_deleted_pipeline(pool: sqlx::PgPool) {
            let tenant_a = provision_tenant(&pool, "f2-3-del-get-a").await;
            let tenant_b = provision_tenant(&pool, "f2-3-del-get-b").await;
            let pl_b_owned = pipelines::create_pipeline(
                &pool,
                &create_input("pl-b", Vec::new(), Some(tenant_b)),
                None,
            )
            .await
            .expect("create pl-b in tenant B");
            pipelines::delete_pipeline(&pool, &pl_b_owned.id, None)
                .await
                .expect("delete pl-b");

            // Tenant A: 404 with the standard body.
            let response = get_version(
                State(state_for(&pool)),
                Extension(tenant_principal(tenant_a)),
                HeaderMap::new(),
                Path((pl_b_owned.id.clone(), 1)),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let message = String::from_utf8_lossy(&body_bytes);
            assert!(
                message.contains(&format!("Pipeline {} not found", pl_b_owned.id)),
                "the cross-tenant get_version 404 must carry the standard body: {message:?}"
            );

            // Tenant B (owner): 200 (or 500 if the snapshot shape is
            // unparseable, but never 404). The delete-event snapshot
            // is just a placeholder `{}` in this fixture, so the
            // decode might fail; what matters is the route is not
            // returning the scope-check 404.
            let response = get_version(
                State(state_for(&pool)),
                Extension(tenant_principal(tenant_b)),
                HeaderMap::new(),
                Path((pl_b_owned.id.clone(), 1)),
            )
            .await
            .into_response();
            assert_ne!(
                response.status(),
                StatusCode::NOT_FOUND,
                "the owner's get_version must not return the scope-check 404"
            );
        }

        /// A version row whose `tenant_id` was never stamped (the
        /// `tenant_id IS NULL` branch of migration `0071`'s CHECK
        /// widening) is visible to the unrestricted caller only — a
        /// restricted caller gets the standard 404.
        #[sqlx::test(migrations = "../../migrations")]
        async fn null_tenant_version_rows_are_visible_only_to_unrestricted(pool: sqlx::PgPool) {
            let tenant_a = provision_tenant(&pool, "f2-3-null-a").await;
            // Hand-insert a version row with `tenant_id = NULL` for
            // an id that has no live `pipeline_definition` row. This
            // models the post-migration shape: a historical version
            // row whose live row was deleted before `0071` stamped
            // the column on the version.
            let pl_id = "pl-null-version-orphan";
            insert_deleted_version(&pool, pl_id, 1, "deleted", None).await;

            // 1. Restricted tenant A: 404 (NULL-tenant row is not
            //    in scope for a restricted caller, even though the
            //    caller has a tenant).
            let response = list_versions(
                State(state_for(&pool)),
                Extension(tenant_principal(tenant_a)),
                HeaderMap::new(),
                Path(pl_id.to_owned()),
            )
            .await
            .into_response();
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "a restricted caller must 404 on a NULL-tenant version row"
            );

            // 2. Unrestricted caller: 200, sees the row.
            let response = list_versions(
                State(state_for(&pool)),
                Extension(fixture_unrestricted_principal()),
                HeaderMap::new(),
                Path(pl_id.to_owned()),
            )
            .await
            .into_response();
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "an unrestricted caller must see NULL-tenant version rows"
            );
        }
    }
}
