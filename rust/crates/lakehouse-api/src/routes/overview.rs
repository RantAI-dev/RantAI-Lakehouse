//! `GET /api/overview`, `POST /api/overview` — the lakehouse-wide summary
//! and recent-activity feed.
//!
//! Ports `src/app/api/overview/route.ts`. Both handlers combine
//! `ClickHouse` aggregates with `Dagster` run history (`POST` is
//! read-only despite the verb — it only lists recent runs).

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use lakehouse_auth::Principal;
use lakehouse_clickhouse::{ChClient, ChError};
use lakehouse_core::ApiError;
use lakehouse_store::PgPool;
use lakehouse_store::overview::{self, AlertItem};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::ApiResult;
use crate::json::ApiJson;
use crate::next_run::next_run_at;
use crate::routes::catalog::NOT_IN_PRIMARY;
use crate::routes::support::{num_or_zero, str_col, upstream_message};
use crate::state::AppState;
use lakehouse_dagster::{
    DgClient, DgError, DgJob, DgRun, DgSchedule, iso_from_unix_seconds, map_run_status,
};
use time::OffsetDateTime;

/// Errors surfaced while building the overview: either `ClickHouse` or
/// `Dagster` can fail, and — matching the `TypeScript`'s single `try/catch`
/// around both — either failure produces the same 503 body.
#[derive(Debug, thiserror::Error)]
enum OverviewError {
    /// A `ClickHouse` query failed.
    #[error("{0}")]
    ClickHouse(#[from] ChError),
    /// A `Dagster` call failed.
    #[error("{0}")]
    Dagster(#[from] DgError),
}

/// `GET /api/overview` — aggregate counts across catalog, storage,
/// queries, pipelines, governance and service health.
pub async fn get(State(state): State<AppState>) -> Response {
    let probes = crate::health::cached_probe_all(&state).await;
    let pg = state.pg.as_deref();
    match get_body(&state.clickhouse, &state.dagster, pg, &probes).await {
        Ok(body) => (StatusCode::OK, ApiJson(body)).into_response(),
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            ApiJson(json!({ "error": upstream_message(err) })),
        )
            .into_response(),
    }
}

/// DATA-42 D7: the assets statement of this route, as a named constant, so
/// the test runs the statement this route SHIPS rather than a copy of it.
///
/// `{not_in_primary}` is where the one clause goes: the primary-wins
/// predicate every secondary branch carries (DATA-40 D3, in the ONE place
/// it is defined — [`crate::routes::catalog::NOT_IN_PRIMARY`]). It is a
/// placeholder and not the clause itself because a `const` cannot hold
/// another `const`'s value, and the clause must not be re-typed here
/// (DATA-42 D2).
///
/// DATA-42 D1/D3: the primary registry wins (the secondary branch drops
/// the slugs the primary holds), and every registry table is read with
/// `FINAL` — the registry is a `ReplacingMergeTree ORDER BY slug` that
/// every run of a connector writes again, and `ClickHouse` merges the
/// copies only in the background.
///
/// Each union is deduplicated on its own, so the join below meets one
/// catalog row and one sync row per slug.
const ASSETS_SQL: &str =
    "SELECT toString(count()) n, toString(countIf(coalesce(s.total,0)=0)) stale FROM (
     SELECT slug FROM lake.`bronze_meta.dataset_catalog` FINAL
     UNION ALL SELECT slug FROM lake.`bronze_meta_sec.dataset_catalog` FINAL
     WHERE slug {not_in_primary}) c
   LEFT JOIN (SELECT slug,total FROM lake.`bronze_meta.dataset_sync` FINAL
              UNION ALL SELECT slug,total FROM lake.`bronze_meta_sec.dataset_sync` FINAL
              WHERE slug {not_in_primary}) s ON c.slug=s.slug";

/// DATA-42 D7: the warm-tier asset count, as a named constant. See
/// [`ASSETS_SQL`] for the `{not_in_primary}` placeholder and for the
/// primary-wins rule it carries (DATA-42 D1/D3).
const WARM_ASSETS_SQL: &str = "SELECT toString(count()) assets FROM (
     SELECT total FROM lake.`bronze_meta.dataset_sync` FINAL
     UNION ALL SELECT total FROM lake.`bronze_meta_sec.dataset_sync` FINAL
     WHERE slug {not_in_primary})";

/// [`ASSETS_SQL`] with the primary-wins clause spliced in.
fn assets_sql() -> String {
    ASSETS_SQL.replace("{not_in_primary}", NOT_IN_PRIMARY)
}

/// [`WARM_ASSETS_SQL`] with the primary-wins clause spliced in.
fn warm_assets_sql() -> String {
    WARM_ASSETS_SQL.replace("{not_in_primary}", NOT_IN_PRIMARY)
}

async fn get_body(
    ch: &ChClient,
    dagster: &DgClient,
    pg: Option<&PgPool>,
    probes: &[crate::health::ServiceHealth],
) -> Result<Value, OverviewError> {
    let assets_row = ch.rows(&assets_sql(), None).await?;
    let hot_row = ch
        .rows(
            "SELECT toString(sum(bytes_on_disk)) bytes, toString(uniqExact(table)) assets FROM system.parts WHERE database='serving' AND active",
            None,
        )
        .await?;
    // WS1 task 1.8: only `assets` (the tier's dataset count) is read here.
    // A `rows` column used to feed `warm.bytes` via an invented
    // rows-times-220-bytes constant; that estimate is gone (see below), so
    // the column that only fed it is gone too.
    let warm_row = ch.rows(&warm_assets_sql(), None).await?;
    let q_row = ch
        .rows(
            "SELECT toString(count()) vol, toString(round(quantile(0.95)(query_duration_ms))) p95,
              toString(round(countIf(exception!='')/greatest(count(),1),4)) err, toString(sum(read_bytes)) scan
       FROM system.query_log WHERE type='QueryFinish' AND event_time > now() - INTERVAL 24 HOUR",
            None,
        )
        .await?;

    let runs = dagster.list_runs(100).await?;
    // `jobs` used to be fetched-but-unread, kept only so a `Dagster`
    // outage on this call still 503s like the original TypeScript. Task
    // B1 (WS5) now reads it for real: each `RUNNING` schedule's own
    // latest run, via `list_jobs_with_schedules`/`list_runs_for_job` --
    // never the shared, capped `runs` list above, which a long-stalled
    // schedule can fall out of entirely (WS5 plan review U7).
    let jobs = dagster.list_jobs_with_schedules().await?;
    let delayed = count_delayed_schedules(dagster, &jobs, OffsetDateTime::now_utc()).await;

    // `overview.pendingApprovals`/`agents.activeRuns` (WS5 item B2): `null`
    // both when no Postgres pool is configured and when a configured
    // pool's query fails -- the rest of `/api/overview` is real without
    // Postgres, so a Postgres hiccup degrades these two fields to
    // "not measured," never a 503 for the whole page and never a
    // fabricated `0`.
    let (pending_approvals, active_agent_runs) = match pg {
        Some(pool) => (
            lakehouse_store::agents::count_pending_approvals(pool)
                .await
                .inspect_err(|err| tracing::warn!(%err, "count_pending_approvals failed"))
                .ok(),
            lakehouse_store::agents::count_active_agent_runs(pool)
                .await
                .inspect_err(|err| tracing::warn!(%err, "count_active_agent_runs failed"))
                .ok(),
        ),
        None => (None, None),
    };

    let now_ms = now_unix_millis();
    let recent: Vec<&lakehouse_dagster::DgRun> = runs
        .iter()
        .filter(|r| r.start_time.unwrap_or(0.0) * 1000.0 > now_ms - 864e5)
        .collect();
    let failed = recent.iter().filter(|r| r.status == "FAILURE").count();
    let active = recent
        .iter()
        .filter(|r| matches!(r.status.as_str(), "STARTED" | "STARTING" | "QUEUED"))
        .count();

    let assets_row = assets_row.first();
    let hot_row = hot_row.first();
    let warm_row = warm_row.first();
    let q_row = q_row.first();

    let counts = SummaryCounts {
        active,
        failed,
        delayed,
        pending_approvals,
        active_agent_runs,
    };
    Ok(summary_json(
        assets_row, hot_row, warm_row, q_row, &counts, probes,
    ))
}

/// Builds the `GET /api/overview` summary body from already-fetched rows and
/// counts. Pulled out of `get_body` so the JSON shape — in particular which
/// fields are real measurements versus `null` — is assertable without a
/// `ClickHouse`/`Dagster` connection.
///
/// WS1 task 1.8: `queries.cacheAssistRate`, `policyViolations7d`,
/// `agents.budgetUsedRate`, and the `cold`/`ai` tiers are `null` because
/// nothing in this route measures them today — no cache-hit signal, no
/// policy engine, no agent-run budget accounting. `warm.bytes` is `null`
/// because `rows * 220` was an invented per-row byte size, not a
/// measurement. `services.healthy/degraded/unhealthy` (WS5 item A4) are
/// real, measured counts. `pipelines.delayed` (WS5 item B1) is a real count
/// when every `RUNNING` schedule's run lookup succeeds, `null` when any one
/// of them fails — a failed query and "never ran" are different answers,
/// and folding the former into the latter used to make a `Dagster` outage
/// report a confident `delayed: 0`. `pendingApprovals`/`agents.activeRuns`
/// (WS5 item B2) are real
/// Postgres counts when a pool is configured and the query succeeds,
/// `null` otherwise (no pool, or the query itself failed) — never a
/// fabricated `0`, which would read as "definitely zero waiting" rather
/// than "not measured right now." WS7 owns the policy engine and agent
/// budgets. The `streaming` and `incidents` structures are dropped
/// entirely (not nulled): neither was ever measured, and — apart from the
/// incidents card, removed alongside this — nothing in the `TypeScript`
/// client reads either one.
/// The `pipelines`/`agents` counters `summary_json` needs, grouped into
/// one struct purely to stay under `clippy::too_many_arguments` -- these
/// have no shared invariant beyond "computed once in `get_body`, read
/// once here".
struct SummaryCounts {
    active: usize,
    failed: usize,
    /// `None` when the per-schedule `Dagster` run lookup failed for at
    /// least one `RUNNING` schedule (see `count_delayed_schedules`) — never
    /// a fabricated `0`.
    delayed: Option<usize>,
    pending_approvals: Option<i64>,
    active_agent_runs: Option<i64>,
}

fn summary_json(
    assets_row: Option<&serde_json::Map<String, Value>>,
    hot_row: Option<&serde_json::Map<String, Value>>,
    warm_row: Option<&serde_json::Map<String, Value>>,
    q_row: Option<&serde_json::Map<String, Value>>,
    counts: &SummaryCounts,
    probes: &[crate::health::ServiceHealth],
) -> Value {
    json!({
        "assetsTotal": num_or_zero(assets_row, "n"),
        "staleAssets": num_or_zero(assets_row, "stale"),
        "assetsByTier": {
            "hot": { "count": num_or_zero(hot_row, "assets"), "bytes": num_or_zero(hot_row, "bytes") },
            "warm": { "count": num_or_zero(warm_row, "assets"), "bytes": Value::Null },
            "cold": { "count": Value::Null, "bytes": Value::Null },
            "ai": { "count": Value::Null, "bytes": Value::Null },
        },
        "pipelines": { "active": counts.active, "failed": counts.failed, "delayed": counts.delayed },
        "queries": {
            "volume24h": num_or_zero(q_row, "vol"),
            "p95Ms": num_or_zero(q_row, "p95"),
            "failureRate": q_row.and_then(|r| str_col(r, "err").parse::<f64>().ok()).unwrap_or(0.0),
            "cacheAssistRate": Value::Null,
            "scannedBytes24h": num_or_zero(q_row, "scan"),
        },
        "policyViolations7d": Value::Null,
        "pendingApprovals": counts.pending_approvals,
        // `budgetUsedRate` stays `Value::Null` -- WS7 owns budget
        // accounting; no code updates `budget_consumed`/`budget_reserved`
        // yet, and WS5 does not add a writer for it, only a reader would
        // be dishonest without one.
        "agents": { "activeRuns": counts.active_agent_runs, "budgetUsedRate": Value::Null },
        "services": {
            "healthy": probes.iter().filter(|h| h.health_label() == "healthy").count(),
            // OPS-42: `degraded` is now a first-class state produced by the
            // `Dagster` orchestrator probe (e.g. code location stuck loading
            // or authored pipeline drift past the grace window).
            "degraded": probes.iter().filter(|h| h.health_label() == "degraded").count(),
            "unhealthy": probes.iter().filter(|h| h.health_label() == "unhealthy").count(),
        },
    })
}

/// A `RUNNING`-state schedule is delayed when its most recent run started
/// before the fire time immediately preceding `now` — i.e. it missed its
/// last expected occurrence. Computed via [`next_run_at`] (WS4 item G2,
/// `croner`-backed) run repeatedly: `croner` only exposes "next after," so
/// "the expected fire time just before now" is derived by walking forward
/// from a 48h-ago probe until the next occurrence is no longer before
/// `now` — matching the grace-window idiom WS5 plan review U7 asks for
/// ("late when the last run started before the previous expected fire
/// time"). A schedule with no run yet (`last_run: None`) is never delayed
/// — no baseline to be late against, and a freshly created schedule must
/// not immediately show red. A cron expression [`next_run_at`] cannot
/// parse (malformed, or a non-5-field shape) also never flags delayed —
/// this build does not guess at an interval it cannot compute.
fn is_schedule_delayed(
    schedule: &DgSchedule,
    last_run: Option<&DgRun>,
    now: OffsetDateTime,
) -> bool {
    if schedule.schedule_state.status != "RUNNING" {
        return false;
    }
    let Some(last_run) = last_run else {
        return false;
    };
    let Some(last_start) = last_run.start_time else {
        return false;
    };
    #[allow(
        clippy::cast_possible_truncation,
        reason = "start_time is Unix seconds as f64; truncation to i64 seconds is inconsequential \
                  at any real-world timestamp magnitude"
    )]
    let last_start_secs = last_start as i64;
    let Ok(last_start) = OffsetDateTime::from_unix_timestamp(last_start_secs) else {
        return false;
    };
    let probe_start = now - time::Duration::hours(48);
    let Some(first_after_probe) = next_run_at(&schedule.cron_schedule, probe_start) else {
        return false; // cron_schedule not parseable -- never guess
    };
    // Walk forward from the 48h-ago probe until the next occurrence is no
    // longer before `now` -- that last "before now" occurrence is the
    // most recent expected fire time.
    let mut candidate = first_after_probe;
    let previous_expected = loop {
        match next_run_at(&schedule.cron_schedule, candidate) {
            Some(next) if next < now => candidate = next,
            _ => break candidate,
        }
    };
    last_start < previous_expected
}

/// Counts every `RUNNING` schedule across `jobs` that [`is_schedule_delayed`]
/// against its own latest run (fetched per-job via `list_runs_for_job`,
/// NEVER the shared, capped `list_runs(100)` window — WS5 plan review U7:
/// a schedule that stopped firing long ago falls out of that window and
/// would otherwise score "no baseline" instead of "delayed").
///
/// `None` when any one `list_runs_for_job` call fails, matching the other
/// WS5 observability metrics (`pendingApprovals`, `ingestLagSeconds`,
/// `cacheHitRate`, `agentSuccessRate`): a failed lookup is "not measured,"
/// never folded into the count as if that schedule had simply never run.
/// Before this fix `.ok()` discarded the error and treated it exactly like
/// "no run yet" — `is_schedule_delayed` correctly calls a schedule with no
/// baseline "not delayed," so a `Dagster` outage silently produced a
/// confident `delayed: 0` instead of "unknown." One failed lookup poisons
/// the whole count: a partial count reported as a total is its own
/// fabrication.
async fn count_delayed_schedules(
    dagster: &DgClient,
    jobs: &[DgJob],
    now: OffsetDateTime,
) -> Option<usize> {
    let mut delayed = 0;
    for job in jobs {
        for schedule in &job.schedules {
            if schedule.schedule_state.status != "RUNNING" {
                continue;
            }
            let runs = dagster
                .list_runs_for_job(&job.name, 1)
                .await
                .inspect_err(|err| {
                    tracing::warn!(%err, job = %job.name, "list_runs_for_job failed");
                })
                .ok()?;
            let last_run = runs.into_iter().next();
            if is_schedule_delayed(schedule, last_run.as_ref(), now) {
                delayed += 1;
            }
        }
    }
    Some(delayed)
}

/// The answer to a feed whose trail could not be read.
///
/// The run list of the orchestrator is not theirs to read, and an empty 200
/// would read as "you have done nothing yet" when the read failed. A fixed
/// message: the database's own text never reaches a response (`AGENTS.md`
/// principle 4).
fn trail_read_failed() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        ApiJson(json!({ "activity": [], "error": "database error" })),
    )
        .into_response()
}

/// `POST /api/overview` — the recent-activity feed, from the audit trail
/// (every console and Copilot action lands there). Despite the verb this
/// reads only; there is no request body and nothing is mutated.
///
/// The route is open to every signed-in person (`Policy::RequiresAuth`), but
/// the feed is a read of the audit trail, and only `audit:read` reads that
/// (`GOV-1` Decision 9). A holder gets the newest rows of everyone; anybody
/// else gets the newest rows of their own. The route is reachable only
/// signed in and nothing calls this function in-process, so a principal is
/// always present: there is no unnarrowed no-principal branch, unlike
/// `governance::read_kind`.
///
/// `SEC-20` (plan 100): the trail is read per tenant, so the feed holds the
/// rows of the caller's own organisation, and the deployment's own rows only
/// for the tenant that owns the shared catalog. The reach is resolved where
/// the trail is read, because it narrows that read and nothing else.
///
/// `Dagster` run history is the fallback for a deployment whose console
/// Postgres is not configured at all, and — after a trail read that failed —
/// for the reach that holds the deployment's own rows. It lists the runs
/// of every pipeline, not the person's own actions, so it is served to a
/// holder of `audit:read` only — plan 98's rule, which plan 100's decision 6
/// keeps ("nothing else changes … gov-dev's plan 98 rule for the feed").
///
/// The run list stands in for the rows of the trail that nobody signed in
/// caused, so it is served inside the reach that holds them (plan D5c): an
/// unrestricted reader, or the tenant that owns the shared catalog. A reach
/// that cannot be resolved is answered with its own error, the way the audit
/// page answers it, and never with the run list — the run list of every
/// pipeline is wider than any reach.
pub async fn refresh(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> Response {
    let reads_everyones = principal.has("audit:read");
    // The audit writers store `principal.id.uuid().to_string()` in
    // `audit_event.principal_id`, so that is the value that names "their own".
    let own_id = principal.id.uuid().to_string();
    let only_principal = (!reads_everyones).then_some(own_id.as_str());
    if let Some(pool) = state.pg.as_deref() {
        // The reach narrows the trail read, so it is resolved here, where the
        // trail is read: a deployment without a console database has no trail
        // to narrow, and the run list below is not a read of the trail.
        let scope =
            match crate::routes::audit_scope::scope_for_principal(&state, &principal, &headers)
                .await
            {
                Ok(scope) => scope,
                // A reach that cannot be resolved is answered with its own
                // error, the way the audit page answers it
                // (`routes/audit_events.rs`): the run list below holds every
                // pipeline of the deployment, which is wider than any reach,
                // so it is not the answer to a call whose reach is unknown.
                Err(err) => {
                    tracing::warn!(error = %err, "audit scope could not be resolved");
                    return crate::error::ApiRejection(err).into_response();
                }
            };
        match overview::recent_activity(pool, 20, only_principal, &scope).await {
            Ok(activity) => {
                return (StatusCode::OK, ApiJson(json!({ "activity": activity }))).into_response();
            }
            // Say so rather than silently falling back to the orchestrator.
            // The run list stands in for the rows of the trail that nobody
            // signed in caused, so it is served only inside the reach that
            // holds them (plan D5c): a holder of `audit:read` of a tenant
            // that does not own the shared catalog is told the read failed.
            Err(err) => {
                tracing::warn!(error = %err, "audit activity read failed");
                if !reads_everyones || !scope.sees_deployment_rows() {
                    return trail_read_failed();
                }
            }
        }
    }
    // Only reached with no console Postgres (the audit read did not run, so
    // there is no failure to report) or by a holder after a failed read, and
    // then only inside the reach that holds the deployment's own rows. The
    // run list below covers every pipeline, not the person's own actions, so
    // a person without `audit:read` gets an empty feed instead of it.
    if !reads_everyones {
        return (StatusCode::OK, ApiJson(json!({ "activity": [] }))).into_response();
    }
    match state.dagster.list_runs(20).await {
        Ok(runs) => {
            let activity: Vec<Value> = runs
                .iter()
                .map(|r| {
                    json!({
                        "id": r.run_id,
                        "at": r.start_time.map_or_else(String::new, iso_from_unix_seconds),
                        "actor": "Dagster",
                        "actorKind": "service",
                        "action": format!("pipeline {}", map_run_status(&r.status)),
                        "target": r.job_name,
                        "category": "pipeline",
                    })
                })
                .collect();
            (StatusCode::OK, ApiJson(json!({ "activity": activity }))).into_response()
        }
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            ApiJson(json!({ "activity": [], "error": upstream_message(err) })),
        )
            .into_response(),
    }
}

/// `Date.now()` — current Unix time in milliseconds, as an `f64` so it can
/// be compared against `startTime * 1000` without overflow concerns.
#[allow(
    clippy::cast_precision_loss,
    reason = "millisecond-precision comparison against a 24h window; \
              precision loss at this magnitude is inconsequential"
)]
fn now_unix_millis() -> f64 {
    time::OffsetDateTime::now_utc().unix_timestamp_nanos() as f64 / 1_000_000.0
}

// ── Alert instances (Task 2.6) ──────────────────────────────────────────
//
// See `lakehouse_store::overview`'s module doc comment for why these live
// in Postgres rather than alongside `lakehouse_alerts`'s rule definitions
// in ClickHouse.

fn pool(state: &AppState) -> Result<&PgPool, ApiError> {
    state.pg.as_deref().ok_or_else(|| {
        ApiError::Unavailable(
            "overview alert store unavailable: no Postgres pool is configured \
             (DATABASE_URL is missing or not a valid Postgres connection string)"
                .to_owned(),
        )
    })
}

/// `SEC-91` (`LH-EXTRA-12`): filter alert incidents through the caller's
/// [`crate::routes::alert_scope::AlertScope`] and redact observed numeric
/// values in `detail` whenever the caller is neither the rule's owner nor a
/// Platform Admin (`*:*`).
///
/// Shared by `GET /api/overview/alerts` and `GET /api/notifications` so both
/// surfaces stay in lockstep.
///
/// # Errors
///
/// 404 when `X-Tenant` names a tenant the caller does not belong to; 503 if
/// `ClickHouse` rules or tenant claims cannot be read; 500 on a store failure.
pub(crate) async fn visible_incidents(
    state: &AppState,
    principal: Option<&Principal>,
    headers: &HeaderMap,
    items: Vec<AlertItem>,
) -> Result<Vec<AlertItem>, ApiError> {
    if items.is_empty() {
        return Ok(items);
    }
    if principal.is_some_and(crate::routes::catalog::is_unrestricted) {
        return Ok(items);
    }
    let needs_rules = items.iter().any(|item| item.rule_id.is_some());
    let rules = if needs_rules {
        lakehouse_alerts::list_rules(&state.clickhouse)
            .await
            .map_err(|err| {
                tracing::warn!(%err, "alert rules could not be read while filtering incidents");
                ApiError::Unavailable("the alert rules could not be read".to_owned())
            })?
    } else {
        Vec::new()
    };
    let extra_tables: Vec<String> = items
        .iter()
        .filter(|item| item.rule_id.is_none())
        .filter_map(|item| crate::routes::alert_scope::incident_affected_table_key(&item.affected))
        .collect();
    let scope = crate::routes::alert_scope::AlertScope::for_request(
        state,
        principal,
        headers,
        &rules,
        &extra_tables,
    )
    .await?;
    let rules_by_id: std::collections::HashMap<&str, &lakehouse_alerts::AlertRule> =
        rules.iter().map(|rule| (rule.id.as_str(), rule)).collect();
    Ok(items
        .into_iter()
        .filter(|item| scope.can_see_incident(item, &rules_by_id))
        .map(|item| scope.sanitize_incident(item, &rules_by_id))
        .collect())
}

/// Outcome of checking whether a caller may act on an incident by `id`.
struct IncidentAuth {
    /// Precomputed redacted `detail` when the caller may act on the incident
    /// but is not permitted to see observed numeric values (`SEC-91`).
    redacted_detail: Option<String>,
}

impl IncidentAuth {
    fn sanitize(self, mut item: AlertItem) -> AlertItem {
        if let Some(detail) = self.redacted_detail {
            item.detail = detail;
        }
        item
    }
}

/// `SEC-91`: verify that alert incident `id` exists and is visible to
/// `principal` BEFORE acknowledging, resolving, or silencing it. Returns
/// `Ok(None)` for both unknown IDs and invisible incidents so the mutation
/// handlers return the exact same 404 body (no oracle).
async fn authorise_incident(
    state: &AppState,
    principal: Option<&Principal>,
    headers: &HeaderMap,
    pg: &PgPool,
    id: &str,
) -> Result<Option<IncidentAuth>, ApiError> {
    let Some(existing) = overview::get_alert(pg, id).await? else {
        return Ok(None);
    };
    if principal.is_some_and(crate::routes::catalog::is_unrestricted) {
        return Ok(Some(IncidentAuth {
            redacted_detail: None,
        }));
    }
    if let Some(rule_id) = existing.rule_id.as_deref() {
        let rule = lakehouse_alerts::get_rule(&state.clickhouse, rule_id)
            .await
            .map_err(|err| {
                tracing::warn!(%err, "alert rule could not be read before modifying an incident");
                ApiError::Unavailable("the alert rules could not be read".to_owned())
            })?;
        let Some(rule) = rule else {
            return Ok(None);
        };
        let scope = crate::routes::alert_scope::AlertScope::for_request(
            state,
            principal,
            headers,
            std::slice::from_ref(&rule),
            &[],
        )
        .await?;
        if !scope.can_see_rule_for_incident(&rule) {
            return Ok(None);
        }
        let redacted_detail = (!scope.can_see_observed_value(&rule))
            .then(|| crate::routes::alert_scope::redacted_detail(&rule));
        Ok(Some(IncidentAuth { redacted_detail }))
    } else {
        let extra_tables: Vec<String> =
            crate::routes::alert_scope::incident_affected_table_key(&existing.affected)
                .into_iter()
                .collect();
        let scope = crate::routes::alert_scope::AlertScope::for_request(
            state,
            principal,
            headers,
            &[],
            &extra_tables,
        )
        .await?;
        let empty = std::collections::HashMap::new();
        if !scope.can_see_incident(&existing, &empty) {
            return Ok(None);
        }
        Ok(Some(IncidentAuth {
            redacted_detail: None,
        }))
    }
}

/// `GET /api/overview/alerts` — every alert instance visible to the caller,
/// most recent first, with observed numeric values redacted for non-owners
/// (`SEC-91` / `LH-EXTRA-12`).
///
/// # Errors
///
/// 503 if no pool is configured or rules cannot be read; 500 on a database
/// failure.
pub async fn list_alerts(
    State(state): State<AppState>,
    headers: HeaderMap,
    principal: Option<Extension<Principal>>,
) -> ApiResult<ApiJson<Vec<AlertItem>>> {
    let items = overview::list_alerts(pool(&state)?).await?;
    let filtered = visible_incidents(
        &state,
        principal.as_ref().map(|Extension(p)| p),
        &headers,
        items,
    )
    .await?;
    Ok(ApiJson(filtered))
}

/// `POST /api/overview/alerts/{id}/acknowledge`.
///
/// # Errors
///
/// 404 if `id` is unknown or not visible to the caller (`SEC-91`); 503/500 as
/// above.
pub async fn acknowledge_alert(
    State(state): State<AppState>,
    headers: HeaderMap,
    principal: Option<Extension<Principal>>,
    Path(id): Path<String>,
) -> Response {
    let pg = match pool(&state) {
        Ok(p) => p,
        Err(err) => return crate::error::ApiRejection(err).into_response(),
    };
    let caller = principal.as_ref().map(|Extension(p)| p);
    let auth = match authorise_incident(&state, caller, &headers, pg, &id).await {
        Ok(Some(auth)) => auth,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                ApiJson(json!({ "error": format!("Alert {id} not found") })),
            )
                .into_response();
        }
        Err(err) => return crate::error::ApiRejection(err).into_response(),
    };
    match overview::acknowledge_alert(pg, &id).await {
        Ok(Some(alert)) => (StatusCode::OK, ApiJson(auth.sanitize(alert))).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            ApiJson(json!({ "error": format!("Alert {id} not found") })),
        )
            .into_response(),
        Err(err) => crate::error::ApiRejection(err.into()).into_response(),
    }
}

/// The `POST /api/overview/alerts/{id}/resolve` body.
#[derive(Debug, Deserialize)]
pub struct ResolveAlertBody {
    #[serde(default)]
    note: String,
}

/// `POST /api/overview/alerts/{id}/resolve`.
///
/// # Errors
///
/// 400 on a malformed body; 404 if `id` is unknown or not visible to the
/// caller (`SEC-91`); 503/500 as above.
pub async fn resolve_alert(
    State(state): State<AppState>,
    headers: HeaderMap,
    principal: Option<Extension<Principal>>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let note: ResolveAlertBody = if body.is_empty() {
        ResolveAlertBody {
            note: String::new(),
        }
    } else {
        match serde_json::from_slice(&body) {
            Ok(b) => b,
            Err(err) => {
                return crate::error::ApiRejection(ApiError::BadRequest(format!(
                    "invalid JSON: {err}"
                )))
                .into_response();
            }
        }
    };
    let pg = match pool(&state) {
        Ok(p) => p,
        Err(err) => return crate::error::ApiRejection(err).into_response(),
    };
    let caller = principal.as_ref().map(|Extension(p)| p);
    let auth = match authorise_incident(&state, caller, &headers, pg, &id).await {
        Ok(Some(auth)) => auth,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                ApiJson(json!({ "error": format!("Alert {id} not found") })),
            )
                .into_response();
        }
        Err(err) => return crate::error::ApiRejection(err).into_response(),
    };
    match overview::resolve_alert(pg, &id, &note.note).await {
        Ok(Some(alert)) => (StatusCode::OK, ApiJson(auth.sanitize(alert))).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            ApiJson(json!({ "error": format!("Alert {id} not found") })),
        )
            .into_response(),
        Err(err) => crate::error::ApiRejection(err.into()).into_response(),
    }
}

/// The `POST /api/overview/alerts/{id}/silence` body: how many minutes
/// from now to silence this alert (and its `rule_id`, if any) for.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SilenceAlertBody {
    until_minutes: i64,
}

/// Upper bound for `untilMinutes`: 30 days.
const MAX_SILENCE_MINUTES: i64 = 43_200;

/// Turns a caller-supplied `untilMinutes` into a validated, checked offset
/// from `now`. WS5 item C1 (blocker): `untilMinutes` used to go straight
/// from the request body into `OffsetDateTime::now_utc() +
/// time::Duration::minutes(until_minutes)` with two caller-reachable
/// defects — a non-positive value produced a `silenced_until` in the past,
/// so `is_rule_silenced`'s `silenced_until > now` check was always false
/// (the alert never silenced), yet the route still answered `200` with the
/// alert marked `acknowledged`; and an out-of-range value (`i64::MAX`, for
/// instance) panicked, since `time` 0.3.55's `SignedDuration::minutes`
/// (`time::Duration` is a type alias for it) does `minutes.checked_mul(60)
/// .expect(...)`, which aborts the process rather than returning an error.
/// This rejects anything outside `1..=MAX_SILENCE_MINUTES` before
/// constructing a `Duration` at all, and then uses `OffsetDateTime`'s own
/// `checked_add` rather than `+` so that even a value inside the accepted
/// range can never panic on the addition.
///
/// # Errors
///
/// 400 if `until_minutes` is not in `1..=MAX_SILENCE_MINUTES`, or if the
/// resulting instant is not representable (defensive: unreachable within
/// the accepted 30-day range on any realistic clock, but checked rather
/// than assumed).
fn until_at_from_minutes(
    now: OffsetDateTime,
    until_minutes: i64,
) -> Result<OffsetDateTime, ApiError> {
    if !(1..=MAX_SILENCE_MINUTES).contains(&until_minutes) {
        return Err(ApiError::BadRequest(format!(
            "untilMinutes must be between 1 and {MAX_SILENCE_MINUTES} (30 days)"
        )));
    }
    now.checked_add(time::Duration::minutes(until_minutes))
        .ok_or_else(|| {
            ApiError::BadRequest(
                "untilMinutes produces a time outside the representable range".to_owned(),
            )
        })
}

/// `POST /api/overview/alerts/{id}/silence` — silence an alert instance
/// (and, if it carries a `rule_id`, that rule's future firings) for
/// `untilMinutes`. WS5 item C1. A silence marks the row `acknowledged`
/// (like [`acknowledge_alert`]) and sets `silenced_until`, which
/// `lakehouse_alerts::SilenceSource`'s real implementation
/// (`routes::alerts::ApiSilenceSource`) consults to suppress both the next
/// `alert_instance` insert and the next webhook/email delivery while the
/// silence is active.
///
/// # Errors
///
/// 400 on a malformed body or an `untilMinutes` outside `1..=43_200` (see
/// [`until_at_from_minutes`]); 404 if `id` is unknown or not visible to the
/// caller (`SEC-91`); 503/500 as above.
pub async fn silence_alert(
    State(state): State<AppState>,
    headers: HeaderMap,
    principal: Option<Extension<Principal>>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let until: SilenceAlertBody = match serde_json::from_slice(&body) {
        Ok(b) => b,
        Err(err) => {
            return crate::error::ApiRejection(ApiError::BadRequest(format!(
                "invalid JSON: {err}"
            )))
            .into_response();
        }
    };
    let until_at = match until_at_from_minutes(OffsetDateTime::now_utc(), until.until_minutes) {
        Ok(t) => t,
        Err(err) => return crate::error::ApiRejection(err).into_response(),
    };
    let pg = match pool(&state) {
        Ok(p) => p,
        Err(err) => return crate::error::ApiRejection(err).into_response(),
    };
    let caller = principal.as_ref().map(|Extension(p)| p);
    let auth = match authorise_incident(&state, caller, &headers, pg, &id).await {
        Ok(Some(auth)) => auth,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                ApiJson(json!({ "error": format!("Alert {id} not found") })),
            )
                .into_response();
        }
        Err(err) => return crate::error::ApiRejection(err).into_response(),
    };
    match overview::silence_alert(pg, &id, until_at).await {
        Ok(Some(alert)) => (StatusCode::OK, ApiJson(auth.sanitize(alert))).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            ApiJson(json!({ "error": format!("Alert {id} not found") })),
        )
            .into_response(),
        Err(err) => crate::error::ApiRejection(err.into()).into_response(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    #![allow(
        clippy::cast_precision_loss,
        reason = "test fixture timestamps are small, real-world Unix seconds; casting to f64 to \
                  match DgRun::start_time's wire shape loses no meaningful precision"
    )]

    use super::*;
    use lakehouse_dagster::{DgRun, DgSchedule, DgScheduleState};
    use time::macros::datetime;

    fn fixture_schedule(cron: &str, status: &str) -> DgSchedule {
        DgSchedule {
            name: "s".to_owned(),
            cron_schedule: cron.to_owned(),
            schedule_state: DgScheduleState {
                status: status.to_owned(),
            },
        }
    }

    fn fixture_run(job_name: &str, start: time::OffsetDateTime) -> DgRun {
        DgRun {
            run_id: "r1".to_owned(),
            job_name: job_name.to_owned(),
            status: "SUCCESS".to_owned(),
            start_time: Some(start.unix_timestamp() as f64),
            end_time: None,
            creation_time: None,
            parent_run_id: None,
            root_run_id: None,
            tags: Vec::new(),
        }
    }

    #[test]
    fn a_running_schedule_is_delayed_when_its_own_latest_run_missed_the_previous_expected_fire_time()
     {
        let now = datetime!(2026 - 09 - 11 03:20:00 UTC); // maintenance.py's "0 3 * * *" fired at 03:00 today
        let schedule = fixture_schedule("0 3 * * *", "RUNNING");
        // last run started yesterday -- the 03:00 fire today never happened.
        let last_run = fixture_run("maintenance_job", datetime!(2026 - 09 - 10 03:00:05 UTC));
        assert!(is_schedule_delayed(&schedule, Some(&last_run), now));
    }

    #[test]
    fn a_running_schedule_that_fired_on_time_is_not_delayed() {
        let now = datetime!(2026 - 09 - 11 03:20:00 UTC);
        let schedule = fixture_schedule("0 3 * * *", "RUNNING");
        let last_run = fixture_run("maintenance_job", datetime!(2026 - 09 - 11 03:00:05 UTC));
        assert!(!is_schedule_delayed(&schedule, Some(&last_run), now));
    }

    #[test]
    fn a_schedule_with_no_run_yet_is_never_delayed() {
        let now = datetime!(2026 - 09 - 11 03:20:00 UTC);
        let schedule = fixture_schedule("*/15 * * * *", "RUNNING");
        assert!(!is_schedule_delayed(&schedule, None, now));
    }

    #[test]
    fn a_stopped_schedule_is_never_counted_regardless_of_its_last_run() {
        let now = datetime!(2026 - 09 - 11 03:20:00 UTC);
        let schedule = fixture_schedule("0 3 * * *", "STOPPED");
        let last_run = fixture_run("maintenance_job", datetime!(2026 - 09 - 01 03:00:00 UTC));
        assert!(!is_schedule_delayed(&schedule, Some(&last_run), now));
    }

    #[test]
    fn now_unix_millis_is_plausible() {
        // Sanity bound: some time after this file was written, well before
        // any realistic clock error.
        assert!(now_unix_millis() > 1_700_000_000_000.0);
    }

    // WS5 item C1: both failing before the fix -- a negative `untilMinutes`
    // used to return 200 while silencing nothing (`silenced_until` landed
    // in the past), and `i64::MAX` used to panic inside
    // `time::Duration::minutes`'s overflow check.

    #[test]
    fn a_negative_until_minutes_is_rejected_rather_than_silencing_nothing() {
        let now = datetime!(2026 - 09 - 11 03:20:00 UTC);

        let result = until_at_from_minutes(now, -5);

        assert!(
            matches!(result, Err(ApiError::BadRequest(_))),
            "a negative untilMinutes must be a 400, not a 200 whose \
             silenced_until is already in the past"
        );
    }

    #[test]
    fn a_zero_until_minutes_is_rejected() {
        let now = datetime!(2026 - 09 - 11 03:20:00 UTC);

        let result = until_at_from_minutes(now, 0);

        assert!(matches!(result, Err(ApiError::BadRequest(_))));
    }

    #[test]
    fn an_i64_max_until_minutes_is_rejected_rather_than_panicking() {
        let now = datetime!(2026 - 09 - 11 03:20:00 UTC);

        let result = until_at_from_minutes(now, i64::MAX);

        assert!(
            matches!(result, Err(ApiError::BadRequest(_))),
            "an out-of-range untilMinutes must be a 400, not a panic inside \
             time::Duration::minutes"
        );
    }

    #[test]
    fn an_in_range_until_minutes_advances_the_clock_by_that_many_minutes() {
        let now = datetime!(2026 - 09 - 11 03:20:00 UTC);

        let until_at = until_at_from_minutes(now, 60).expect("60 is within range");

        assert_eq!(until_at, datetime!(2026 - 09 - 11 04:20:00 UTC));
    }

    #[test]
    fn the_maximum_accepted_until_minutes_is_still_accepted() {
        let now = datetime!(2026 - 09 - 11 03:20:00 UTC);

        assert!(until_at_from_minutes(now, MAX_SILENCE_MINUTES).is_ok());
        assert!(until_at_from_minutes(now, MAX_SILENCE_MINUTES + 1).is_err());
    }

    #[test]
    fn overview_reports_every_unmeasured_tile_as_null_and_drops_fabricated_structures() {
        let counts = SummaryCounts {
            active: 0,
            failed: 0,
            delayed: Some(0),
            pending_approvals: None,
            active_agent_runs: None,
        };
        let v = summary_json(None, None, None, None, &counts, &[]);

        assert!(
            v["assetsByTier"]["warm"]["bytes"].is_null(),
            "rows * 220 is not a measurement"
        );
        for tier in ["cold", "ai"] {
            assert!(v["assetsByTier"][tier]["count"].is_null());
            assert!(v["assetsByTier"][tier]["bytes"].is_null());
        }
        assert_eq!(
            v["pipelines"]["delayed"], 0,
            "delayed is a real, measured count (WS5 item B1) when every \
             lookup succeeds — this fixture's Some(0) must serialize as 0, \
             never null"
        );
        assert!(v["queries"]["cacheAssistRate"].is_null());
        assert!(v["policyViolations7d"].is_null());
        assert!(
            v["pendingApprovals"].is_null(),
            "0 is false whenever approvals are waiting"
        );
        assert!(v["agents"]["activeRuns"].is_null());
        assert!(v["agents"]["budgetUsedRate"].is_null());
        // No probes at all -> zero of each, not null: `services.healthy`/
        // `unhealthy` are real counts over an (empty) probe set, not an
        // unmeasured metric — see the dedicated test below for the
        // unconfigured-exclusion behavior with a non-empty probe set.
        assert_eq!(v["services"]["healthy"], 0);
        assert_eq!(v["services"]["degraded"], 0);
        assert_eq!(v["services"]["unhealthy"], 0);
        assert!(
            v.get("streaming").is_none(),
            "streaming is removed, not nulled"
        );
        assert!(
            v.get("incidents").is_none(),
            "incidents is removed, not nulled"
        );
        // Real values survive.
        assert!(!v["assetsTotal"].is_null());
        assert!(!v["assetsByTier"]["hot"]["bytes"].is_null());
        assert!(!v["assetsByTier"]["warm"]["count"].is_null());
        assert!(!v["pipelines"]["failed"].is_null());
    }

    /// WS5 item A4 -- `services.healthy`/`unhealthy` come from the same
    /// probes `/api/ops/services` reads, and an unconfigured (unchecked)
    /// service counts toward NEITHER bucket -- never miscounted as
    /// unhealthy.
    #[test]
    fn overview_services_counts_exclude_unconfigured_probes() {
        fn fixture(
            id: &'static str,
            checked: bool,
            ok: bool,
            degraded: bool,
        ) -> crate::health::ServiceHealth {
            crate::health::ServiceHealth {
                id,
                name: id,
                ok,
                degraded,
                checked,
                latency_ms: None,
                version: None,
                checked_at: "2026-08-27T04:00:10.075Z".to_owned(),
                error: None,
                reason: None,
            }
        }
        let probes = vec![
            fixture("clickhouse", true, true, false),
            fixture("dagster", true, false, false),
            fixture("trino", false, false, false),
        ];
        let counts = SummaryCounts {
            active: 0,
            failed: 0,
            delayed: Some(0),
            pending_approvals: None,
            active_agent_runs: None,
        };
        let v = summary_json(None, None, None, None, &counts, &probes);
        assert_eq!(v["services"]["healthy"], 1);
        assert_eq!(v["services"]["unhealthy"], 1);
        assert_eq!(v["services"]["degraded"], 0);
    }

    /// OPS-42 -- `services.degraded` reports the real count of degraded
    /// probes without double-counting them under `healthy` or `unhealthy`.
    #[test]
    fn overview_services_counts_degraded_probes_accurately() {
        fn fixture(
            id: &'static str,
            checked: bool,
            ok: bool,
            degraded: bool,
        ) -> crate::health::ServiceHealth {
            crate::health::ServiceHealth {
                id,
                name: id,
                ok,
                degraded,
                checked,
                latency_ms: None,
                version: None,
                checked_at: "2026-08-27T04:00:10.075Z".to_owned(),
                error: None,
                reason: degraded.then(|| "authored pipelines not loaded (0 of 5)".to_owned()),
            }
        }
        let probes = vec![
            fixture("clickhouse", true, true, false),
            fixture("dagster", true, false, true),
            fixture("lakekeeper", true, false, false),
            fixture("trino", false, false, false),
        ];
        let counts = SummaryCounts {
            active: 0,
            failed: 0,
            delayed: Some(0),
            pending_approvals: None,
            active_agent_runs: None,
        };
        let v = summary_json(None, None, None, None, &counts, &probes);
        assert_eq!(v["services"]["healthy"], 1);
        assert_eq!(v["services"]["degraded"], 1);
        assert_eq!(v["services"]["unhealthy"], 1);
    }

    /// WS5 item B2 -- when a Postgres pool is configured and its counts
    /// succeed, `pendingApprovals`/`agents.activeRuns` are the real counts,
    /// never left `null` (the `null` path is only for "no pool" or "the
    /// query failed", asserted above via `None`).
    #[test]
    fn overview_reports_real_pending_approvals_and_active_agent_runs_when_measured() {
        let counts = SummaryCounts {
            active: 0,
            failed: 0,
            delayed: Some(0),
            pending_approvals: Some(3),
            active_agent_runs: Some(2),
        };
        let v = summary_json(None, None, None, None, &counts, &[]);
        assert_eq!(v["pendingApprovals"], 3);
        assert_eq!(v["agents"]["activeRuns"], 2);
    }

    // ── pipelines.delayed: a failed run lookup is "unknown," never "0" ──

    fn fixture_job(name: &str, cron: &str, status: &str) -> DgJob {
        DgJob {
            name: name.to_owned(),
            schedules: vec![fixture_schedule(cron, status)],
        }
    }

    /// The defect this fixes: `.ok()` on a failed `list_runs_for_job`
    /// turned a query failure into `None` ("no run"), which
    /// `is_schedule_delayed` — correctly, for its own job — calls "not
    /// delayed." So an unreachable `Dagster` used to produce a confident
    /// `Some(0)` instead of "unknown." Asserted directly against a
    /// wiremock server that always 500s.
    #[tokio::test]
    async fn count_delayed_schedules_is_none_when_the_run_lookup_fails() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let dagster = DgClient::new(server.uri());
        let jobs = vec![fixture_job("maintenance_job", "0 3 * * *", "RUNNING")];
        let now = datetime!(2026 - 09 - 11 03:20:00 UTC);

        let result = count_delayed_schedules(&dagster, &jobs, now).await;

        assert_eq!(
            result, None,
            "a failed run lookup must poison the whole count, not read as Some(0)"
        );
    }

    /// The companion case this fix must not disturb: when every lookup
    /// succeeds, `count_delayed_schedules` still returns a real `Some`
    /// count.
    #[tokio::test]
    async fn count_delayed_schedules_is_some_when_every_lookup_succeeds() {
        let server = wiremock::MockServer::start().await;
        // last run started yesterday -- the 03:00 fire today never
        // happened, so this schedule counts as delayed.
        let body = json!({
            "data": {
                "runsOrError": {
                    "__typename": "Runs",
                    "results": [{
                        "runId": "r1",
                        "jobName": "maintenance_job",
                        "status": "SUCCESS",
                        "startTime": datetime!(2026 - 09 - 10 03:00:05 UTC).unix_timestamp(),
                        "endTime": Value::Null,
                    }],
                }
            }
        });
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        let dagster = DgClient::new(server.uri());
        let jobs = vec![fixture_job("maintenance_job", "0 3 * * *", "RUNNING")];
        let now = datetime!(2026 - 09 - 11 03:20:00 UTC);

        let result = count_delayed_schedules(&dagster, &jobs, now).await;

        assert_eq!(result, Some(1));
    }

    // ── DATA-42 D1/D3/D7: the primary registry wins. ─────────────────────
    //
    // The overview counts the Bronze datasets from BOTH registries: a slug
    // that is in both was counted TWICE in `assets`, and its sync row
    // twice in `stale`; the warm tier's dataset count counted it twice as
    // well.
    //
    // These tests run against a REAL `ClickHouse` (the compose file's own
    // `26.8` tag, through `testcontainers`), and they run the route's OWN
    // statements -- the named constants of D7 -- so the statement tested
    // is the statement shipped.
    mod registry_clash {
        #![allow(clippy::unwrap_used, clippy::expect_used)]

        use lakehouse_clickhouse::ChClient;

        use super::*;
        use crate::routes::bronze_registry_fixture::{clickhouse, pinned, seed_catalog, seed_sync};

        /// The row the assets statement answers.
        async fn assets_row(ch: &ChClient) -> serde_json::Map<String, Value> {
            let rows = ch.rows(&assets_sql(), None).await.unwrap();
            rows.into_iter()
                .next()
                .expect("the assets statement answers")
        }

        /// The row the warm-assets statement answers.
        async fn warm_assets_row(ch: &ChClient) -> serde_json::Map<String, Value> {
            let rows = ch.rows(&warm_assets_sql(), None).await.unwrap();
            rows.into_iter()
                .next()
                .expect("the warm-assets statement answers")
        }

        /// A slug the two registries both hold: one dataset, counted once,
        /// and the PRIMARY's row count is the one that counts.
        #[tokio::test]
        async fn a_clashing_dataset_is_counted_once_and_follows_the_primary() {
            let (url, _container) = clickhouse().await;
            let ch = ChClient::new(url.clone(), "default".to_owned(), String::new());

            seed_catalog(
                &ch,
                "bronze_meta",
                "clash_overview",
                "Primary overview",
                "clash_overview_raw",
            )
            .await;
            // The primary's dataset has no rows yet: it is the stale one.
            seed_sync(
                &ch,
                "bronze_meta",
                "clash_overview",
                "Primary overview",
                "clash_overview_raw",
                0,
            )
            .await;
            seed_catalog(
                &ch,
                "bronze_meta_sec",
                "clash_overview",
                "Secondary overview",
                "clash_overview_sec_raw",
            )
            .await;
            seed_sync(
                &ch,
                "bronze_meta_sec",
                "clash_overview",
                "Secondary overview",
                "clash_overview_sec_raw",
                99,
            )
            .await;

            let row = assets_row(&ch).await;
            assert_eq!(
                str_col(&row, "n"),
                "1",
                "one dataset, counted once: {row:?}"
            );
            assert_eq!(
                str_col(&row, "stale"),
                "1",
                "the primary's row count (none) is the stale one, not the \
                 secondary's: {row:?}"
            );

            let row = warm_assets_row(&ch).await;
            assert_eq!(
                str_col(&row, "assets"),
                "1",
                "one dataset in the warm tier: {row:?}"
            );
        }

        /// A slug a second run wrote again is counted once, not twice.
        ///
        /// DATA-42 D3: without `FINAL` the two copies of the row are two
        /// rows, so the dataset is counted twice.
        #[tokio::test]
        async fn a_slug_written_twice_to_the_primary_is_counted_once() {
            let (url, _container) = clickhouse().await;
            // `max_threads=1` pins the engine's read order, so WHICH of
            // the two copies `FINAL` keeps is one thing and not a coin
            // toss (a URL setting, so the statement the module sends is
            // the statement that runs).
            let ch = ChClient::new(pinned(&url), "default".to_owned(), String::new());

            // The two copies of the rows stay apart: no merge may collapse
            // them before the statements read them.
            ch.exec(
                "SYSTEM STOP MERGES lake.`bronze_meta.dataset_catalog`",
                None,
            )
            .await
            .expect("stop the merges of the catalog table");
            ch.exec("SYSTEM STOP MERGES lake.`bronze_meta.dataset_sync`", None)
                .await
                .expect("stop the merges of the sync table");

            seed_catalog(
                &ch,
                "bronze_meta",
                "twice_overview",
                "Twice overview",
                "twice_overview_raw",
            )
            .await;
            seed_sync(
                &ch,
                "bronze_meta",
                "twice_overview",
                "Twice overview",
                "twice_overview_raw",
                10,
            )
            .await;
            // The same run again, before `ClickHouse` merged the parts.
            seed_catalog(
                &ch,
                "bronze_meta",
                "twice_overview",
                "Twice overview again",
                "twice_overview_raw",
            )
            .await;
            seed_sync(
                &ch,
                "bronze_meta",
                "twice_overview",
                "Twice overview again",
                "twice_overview_raw",
                20,
            )
            .await;

            let row = assets_row(&ch).await;
            assert_eq!(
                str_col(&row, "n"),
                "1",
                "one dataset, counted once: {row:?}"
            );
            assert_eq!(
                str_col(&row, "stale"),
                "0",
                "the newer row count (20) is not a stale one: {row:?}"
            );

            let row = warm_assets_row(&ch).await;
            assert_eq!(
                str_col(&row, "assets"),
                "1",
                "one dataset in the warm tier: {row:?}"
            );
        }
    }
}

/// `GOV-1` Decision 9: the Dagster run list that `POST /api/overview` falls
/// back on (no console Postgres, or a failed audit read) shows orchestrator
/// activity of every pipeline, so it is served only to a holder of
/// `audit:read`, like the audit rows it stands in for.
///
/// The handler runs behind a one-route router with the principal as a layer,
/// the way the real auth middleware hands it over, and a `wiremock` Dagster
/// records what it was asked. The audit-row half of the rule is in
/// `tests/overview_feed.rs`; the tests that need a console database of their
/// own have one, because a deployment without a console database, a reach
/// that cannot be resolved and a trail read that fails are three different
/// answers.
#[cfg(test)]
mod feed_scope {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;

    use axum::body::{Body, to_bytes};
    use axum::http::{HeaderValue, Request};
    use axum::routing::post;
    use lakehouse_auth::{PermissionSet, PrincipalId};
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;
    use crate::config::Config;

    /// The tenant the seed migration creates that owns the shared catalog in
    /// the tests below.
    const OWNER_TENANT: &str = "11111111-1111-4111-8111-000000000001";
    /// Another tenant of the seed migration, one that owns no shared catalog.
    const OTHER_TENANT: &str = "11111111-1111-4111-8111-000000000002";

    fn principal(permissions: &str) -> Principal {
        Principal {
            id: PrincipalId::User(Uuid::new_v4()),
            tenant_ids: Vec::new(),
            display_name: "Test".to_owned(),
            permissions: PermissionSet::parse(permissions),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    /// A principal who acts as `tenant`.
    fn principal_of(tenant: Uuid, permissions: &str) -> Principal {
        Principal {
            tenant_ids: vec![tenant],
            ..principal(permissions)
        }
    }

    /// The id of a seeded tenant.
    fn tenant_id(raw: &str) -> Uuid {
        raw.parse().expect("a seeded tenant id")
    }

    /// The configuration of a deployment that names no owner of a shared
    /// catalog.
    fn plain_config() -> Config {
        Config::from_map(&HashMap::new()).expect("a test Config")
    }

    /// The configuration of a deployment whose shared catalog is owned by
    /// `owner`.
    fn config_with_catalog_tenant(owner: Uuid) -> Config {
        let mut env = HashMap::new();
        env.insert("CATALOG_TENANT_ID".to_owned(), owner.to_string());
        Config::from_map(&env).expect("a test Config")
    }

    /// A Dagster that answers one run, and the state that points at it.
    /// `pg` is `None` unless `unreachable_pg` is set, which gives the state a
    /// pool whose every read fails.
    async fn state_with_dagster(unreachable_pg: bool) -> (AppState, wiremock::MockServer) {
        state_with_config(plain_config(), unreachable_pg).await
    }

    /// The state of a deployment configured with `config`, and a Dagster that
    /// answers one run. `unreachable_pg` gives the state a pool whose every
    /// read fails.
    async fn state_with_config(
        config: Config,
        unreachable_pg: bool,
    ) -> (AppState, wiremock::MockServer) {
        let server = wiremock::MockServer::start().await;
        let body = json!({
            "data": { "runsOrError": { "__typename": "Runs", "results": [{
                "runId": "run-1",
                "jobName": "orders_job",
                "status": "SUCCESS",
                "startTime": 1_700_000_000,
                "endTime": Value::Null,
            }] } }
        });
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        let mut state = AppState::new(config);
        state.dagster = Arc::new(DgClient::new(server.uri()));
        if unreachable_pg {
            let pool = sqlx::postgres::PgPoolOptions::new()
                .acquire_timeout(Duration::from_secs(2))
                .connect_lazy("postgres://nobody:nothing@127.0.0.1:1/none")
                .expect("a parseable URL");
            state.pg = Some(Arc::new(pool));
        }
        (state, server)
    }

    /// The state of a deployment whose console database is `pool`, and a
    /// Dagster that answers one run.
    async fn state_with_pool(
        config: Config,
        pool: sqlx::PgPool,
    ) -> (AppState, wiremock::MockServer) {
        let (mut state, server) = state_with_config(config, false).await;
        state.pg = Some(Arc::new(pool));
        (state, server)
    }

    /// `POST /` through the handler as `who`: the status and the JSON body.
    async fn post_as(state: AppState, who: Principal) -> (StatusCode, Value) {
        post_as_with_headers(state, who, HeaderMap::new()).await
    }

    /// `POST /` through the handler as `who`, with `headers`: the status and
    /// the JSON body.
    async fn post_as_with_headers(
        state: AppState,
        who: Principal,
        headers: HeaderMap,
    ) -> (StatusCode, Value) {
        let router = axum::Router::new()
            .route("/", post(refresh))
            .layer(Extension(who))
            .with_state(state);
        let mut request = Request::builder().method("POST").uri("/");
        for (name, value) in &headers {
            request = request.header(name.clone(), value.clone());
        }
        let resp = router
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// The tenants of the seed migration are gone, so the deployment holds no
    /// other tenant and the reach of every caller is the whole deployment.
    async fn remove_the_seeded_tenants(pool: &sqlx::PgPool) -> sqlx::Result<()> {
        for raw in [
            OWNER_TENANT,
            OTHER_TENANT,
            "11111111-1111-4111-8111-000000000003",
            "11111111-1111-4111-8111-000000000004",
        ] {
            let id = tenant_id(raw);
            sqlx::query("DELETE FROM app_user_tenant WHERE tenant_id = $1")
                .bind(id)
                .execute(pool)
                .await?;
            sqlx::query("DELETE FROM tenant WHERE id = $1")
                .bind(id)
                .execute(pool)
                .await?;
        }
        Ok(())
    }

    /// The trail cannot be read: the table it lives in is gone. The rest of
    /// the console database is untouched, so the reach of the caller is
    /// still resolved.
    async fn break_the_trail_read(pool: &sqlx::PgPool) -> sqlx::Result<()> {
        sqlx::query("ALTER TABLE audit_event RENAME TO audit_event_hidden")
            .execute(pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn without_a_console_database_a_person_without_audit_read_gets_an_empty_feed_and_dagster_is_not_asked()
     {
        let (state, dagster) = state_with_dagster(false).await;

        let (status, body) = post_as(state, principal("governance:read")).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "activity": [] }));
        assert!(
            dagster.received_requests().await.unwrap().is_empty(),
            "the run list of every pipeline was fetched for a person who may not read it"
        );
    }

    #[tokio::test]
    async fn without_a_console_database_a_holder_of_audit_read_gets_the_dagster_run_list() {
        let (state, _dagster) = state_with_dagster(false).await;

        let (status, body) = post_as(state, principal("audit:read")).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["activity"][0]["target"], "orders_job");
        assert_eq!(body["activity"][0]["actor"], "Dagster");
    }

    /// A console database that cannot be reached is a reach that cannot be
    /// resolved, so it is answered with its own error and the run list of
    /// the deployment is not served to it either: the run list holds every
    /// pipeline of the deployment, which is wider than any reach.
    #[tokio::test]
    async fn a_console_database_that_cannot_be_reached_is_answered_with_its_own_error() {
        let (state, dagster) = state_with_dagster(true).await;

        let (status, body) = post_as(state, principal("audit:read")).await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body, json!({ "error": "could not verify tenant count" }));
        assert!(
            dagster.received_requests().await.unwrap().is_empty(),
            "the run list of the deployment was served to a caller whose reach could not be resolved"
        );
    }

    /// A trail read that failed is said, not replaced by the run list: a
    /// person without `audit:read` is told the read failed, with a fixed
    /// message.
    ///
    /// The console database is there and readable — only the trail read
    /// fails — because a database that cannot be reached at all is a reach
    /// that cannot be resolved, and that is a different answer (plan D5c).
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_failed_audit_read_gives_a_person_without_audit_read_a_503_not_the_dagster_run_list(
        pool: sqlx::PgPool,
    ) -> sqlx::Result<()> {
        use lakehouse_test_support as _;

        let (state, dagster) = state_with_pool(plain_config(), pool.clone()).await;
        break_the_trail_read(&pool).await?;

        let (status, body) = post_as(state, principal("governance:read")).await;

        // An empty 200 would read as "you have done nothing yet"; the failure
        // is said, with a fixed message (never the database's own text).
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, json!({ "activity": [], "error": "database error" }));
        assert!(
            dagster.received_requests().await.unwrap().is_empty(),
            "a failed audit read fell through to the run list for a person who may not read it"
        );
        Ok(())
    }

    /// A trail read that failed leaves a holder of `audit:read` the run
    /// list of the deployment: the run list stands in for the rows nobody
    /// signed in caused, and the reach of this caller holds them.
    ///
    /// The console database is there and readable — only the trail read
    /// fails — because a database that cannot be reached at all is a reach
    /// that cannot be resolved, and that is a different answer (plan D5c).
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_failed_audit_read_still_falls_back_to_dagster_for_a_holder_of_audit_read(
        pool: sqlx::PgPool,
    ) -> sqlx::Result<()> {
        use lakehouse_test_support as _;

        // A deployment with no tenant of its own, so the reach of the
        // caller holds the deployment's own rows.
        remove_the_seeded_tenants(&pool).await?;
        let (state, _dagster) = state_with_pool(plain_config(), pool.clone()).await;
        break_the_trail_read(&pool).await?;

        let (status, body) = post_as(state, principal("audit:read")).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["activity"][0]["target"], "orders_job");
        Ok(())
    }

    /// `SEC-20` (plan 100): a reach that cannot be resolved is answered
    /// with its own error, never with the run list of the deployment.
    ///
    /// The trail here is readable and holds a row, so the row is not served
    /// because the reach is unknown — not because the read failed. The
    /// tests above cannot tell the two apart: their console database
    /// answers nothing at all, so the reach and the read fail together.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_reach_that_cannot_be_resolved_is_answered_with_its_own_error(
        pool: sqlx::PgPool,
    ) -> sqlx::Result<()> {
        use lakehouse_test_support as _;

        // A deployment with no tenant of its own, so the reach of the
        // caller would be "everything" and the row of the trail below
        // would be served.
        remove_the_seeded_tenants(&pool).await?;
        let auditor = principal("audit:read");
        sqlx::query(
            "INSERT INTO audit_event (id, at, principal_id, principal_kind, actor_label, action, \
             resource_kind, resource_id, args, outcome) \
             VALUES ('row-of-the-trail', '2099-01-01T10:00:00Z', $1, 'user', 'someone', \
             'dashboard.update', 'dashboard', 'b-1', '{}'::jsonb, 'executed')",
        )
        .bind(auditor.id.uuid().to_string())
        .execute(&pool)
        .await?;

        let (state, dagster) = state_with_pool(plain_config(), pool.clone()).await;
        // The count of the deployment's tenants cannot be read, so the
        // reach of the caller cannot be resolved.
        sqlx::query("ALTER TABLE tenant RENAME TO tenant_hidden")
            .execute(&pool)
            .await?;

        // The holder of `audit:read` is told that the reach could not be
        // resolved, and the run list of the deployment is not served to it:
        // the run list holds every pipeline of the deployment, which is
        // wider than any reach.
        let (status, body) = post_as(state.clone(), auditor).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body, json!({ "error": "could not verify tenant count" }));
        assert!(
            dagster.received_requests().await.unwrap().is_empty(),
            "the run list of the deployment was served to a caller whose reach could not be resolved"
        );

        // Anybody else is told the same: the reach is unknown, so no row of
        // the trail is read and nothing is served.
        let (status, body) = post_as(state, principal("governance:read")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body, json!({ "error": "could not verify tenant count" }));
        Ok(())
    }

    /// A forged `X-Tenant` is answered with the error the reach failed
    /// with — the 404 every route answers — and the run list of the
    /// deployment is not served to it: the run list holds every pipeline of
    /// the deployment, and the reach of a forged header is unknown.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_forged_tenant_header_is_answered_with_the_scope_error_and_dagster_is_not_asked(
        pool: sqlx::PgPool,
    ) -> sqlx::Result<()> {
        use lakehouse_test_support as _;

        let (state, dagster) = state_with_pool(plain_config(), pool).await;
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-tenant",
            HeaderValue::from_static("22222222-2222-4222-8222-000000000222"),
        );

        let (status, body) = post_as_with_headers(state, principal("audit:read"), headers).await;

        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body, json!({ "error": "tenant not found" }));
        assert!(
            dagster.received_requests().await.unwrap().is_empty(),
            "the run list of the deployment was served to a caller whose reach could not be resolved"
        );
        Ok(())
    }

    /// A holder of `audit:read` whose tenant does not own the shared
    /// catalog reads no row of the deployment, so a failed trail read is
    /// said rather than replaced by the run list of the deployment: that
    /// list holds every pipeline, which is wider than that reach.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_holder_whose_tenant_does_not_own_the_shared_catalog_is_told_the_read_failed(
        pool: sqlx::PgPool,
    ) -> sqlx::Result<()> {
        use lakehouse_test_support as _;

        let owner = tenant_id(OWNER_TENANT);
        let other = tenant_id(OTHER_TENANT);
        let (state, dagster) =
            state_with_pool(config_with_catalog_tenant(owner), pool.clone()).await;
        break_the_trail_read(&pool).await?;

        let (status, body) = post_as(state, principal_of(other, "audit:read")).await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body, json!({ "activity": [], "error": "database error" }));
        assert!(
            dagster.received_requests().await.unwrap().is_empty(),
            "the run list of the deployment was served to a tenant that owns no row of the deployment"
        );
        Ok(())
    }

    /// The tenant that owns the shared catalog reads the deployment's own
    /// rows, so a failed trail read still leaves it the run list of the
    /// deployment.
    #[sqlx::test(migrations = "../../migrations")]
    async fn the_owner_tenant_still_gets_the_run_list_after_a_failed_trail_read(
        pool: sqlx::PgPool,
    ) -> sqlx::Result<()> {
        use lakehouse_test_support as _;

        let owner = tenant_id(OWNER_TENANT);
        let (state, _dagster) =
            state_with_pool(config_with_catalog_tenant(owner), pool.clone()).await;
        break_the_trail_read(&pool).await?;

        let (status, body) = post_as(state, principal_of(owner, "audit:read")).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["activity"][0]["target"], "orders_job");
        assert_eq!(body["activity"][0]["actor"], "Dagster");
        Ok(())
    }
}
