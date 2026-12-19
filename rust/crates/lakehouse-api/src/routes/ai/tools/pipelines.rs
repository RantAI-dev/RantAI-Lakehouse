//! Pipeline tools: `trigger_lakehouse_build`, `get_build_status`. Moved
//! out of `ai.rs` unchanged (T0.1 registry refactor). Also the Tier 1
//! pipeline-operations tools (T1.3 of the copilot-operations-handover
//! plan): `list_pipelines`, `list_pipeline_runs`, `trigger_pipeline`,
//! `retry_pipeline_run`, `pause_pipeline`, `resume_pipeline`,
//! `cancel_pipeline_run`.
//!
//! Every T1.3 function calls the REAL `routes::pipelines::*` handler (via
//! [`super::response_to_value`]) rather than re-implementing the
//! authored-vs-`Dagster`-job branching those handlers already do — see
//! [`super::response_to_value`]'s doc comment for why this is a stronger
//! form of reuse than calling `DgClient` a second, independent way here.

use serde_json::{Map, Value, json};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Json, Path, Query, State};
use axum::http::HeaderMap;
use lakehouse_auth::Principal;
use uuid::Uuid;

use axum::response::IntoResponse;

use super::{api_result_to_value, arg_str, response_to_value};
use crate::routes::pipelines::TriggerBody;
use crate::state::AppState;
use crate::upstream_error;

/// The Dagster job the demo code location builds the whole lakehouse with.
/// The product code location (`dagster/dispar_orchestrate`) has no such
/// job: it ingests per connector, runs authored pipelines as their own
/// jobs, and exports Gold on its own schedule.
const DEMO_BUILD_JOB: &str = "refresh_lakehouse";

/// Rebuilds the lakehouse from what this deployment actually has.
///
/// This tool used to launch `refresh_lakehouse` unconditionally, a job
/// that exists only in the demo code location; on the product stack every
/// call failed. It now launches `refresh_lakehouse` when that job exists,
/// and otherwise runs the product's own steps in layer order:
///
/// 1. **Bronze**: an ingest run for every connector with a batch or
///    stream ingest spec the caller can see (CDC connectors are streamed
///    continuously by Debezium and have nothing to launch). Needs
///    `connector:manage`, like "Run now" in the console.
/// 2. **Silver/Gold**: every authored pipeline job (`authored__*`).
/// 3. **Gold Iceberg**: `gold_export_job`.
///
/// Every step reports what it launched or why it did not; nothing is
/// claimed that was not launched.
pub(super) async fn trigger_build(state: &AppState, principal: Option<&Principal>) -> Value {
    let Ok(jobs) = state.dagster.list_jobs().await else {
        return json!({ "error": "Dagster could not be reached to list its jobs" });
    };
    if jobs.iter().any(|j| j == DEMO_BUILD_JOB) {
        return match state.dagster.launch_run(DEMO_BUILD_JOB).await {
            // F2.7: `outcome.failure` is a typed `LaunchFailure`. The
            // tool body is the FIXED classified string below — Dagster's
            // own text was logged at the dagster crate boundary.
            Ok(outcome) => match outcome.failure {
                Some(_) => json!({ "error": "Dagster did not accept the build run" }),
                None => json!({
                    "launched": true,
                    "runId": outcome.run_id,
                    "note": "The Bronze -> Silver -> Gold build is running. Check it with get_build_status.",
                }),
            },
            Err(_) => json!({ "error": "Dagster did not accept the build run" }),
        };
    }

    let mut launched: Vec<Value> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();

    ingest_step(state, principal, &mut launched, &mut skipped).await;

    // 2 and 3: authored pipelines, then the Gold export.
    let mut ordered: Vec<&String> = jobs
        .iter()
        .filter(|j| j.starts_with("authored__"))
        .collect();
    if ordered.is_empty() {
        skipped
            .push(json!({ "step": "pipelines", "reason": "no authored pipeline is ready to run" }));
    }
    if let Some(export) = jobs.iter().find(|j| *j == "gold_export_job") {
        ordered.push(export);
    } else {
        skipped.push(json!({ "step": "gold_export", "reason": "gold_export_job is not in this code location" }));
    }
    for job in ordered {
        let step = if job == "gold_export_job" {
            "gold_export"
        } else {
            "pipeline"
        };
        match state.dagster.launch_run(job).await {
            Ok(outcome) if outcome.failure.is_none() => {
                launched.push(json!({ "step": step, "job": job, "runId": outcome.run_id }));
            }
            // F2.7: `outcome.failure` is the typed `LaunchFailure`. The
            // tool's "skipped" `error` is the FIXED classified string —
            // Dagster's own text was logged at the dagster crate boundary.
            Ok(_outcome) => {
                skipped.push(
                    json!({ "step": step, "job": job, "error": "Dagster did not accept the run" }),
                );
            }
            Err(_) => skipped.push(
                json!({ "step": step, "job": job, "error": "Dagster did not accept the run" }),
            ),
        }
    }

    let first_run = launched
        .iter()
        .find_map(|l| l.get("runId").and_then(Value::as_str).map(str::to_owned));
    json!({
        "launched": launched,
        "skipped": skipped,
        "runId": first_run,
        "note": "Silver and Gold tables loaded by jobs outside this platform are not rebuilt by this step.",
    })
}

/// Step 1 of [`trigger_build`]: an ingest run for every visible connector
/// with a batch or stream ingest spec.
async fn ingest_step(
    state: &AppState,
    principal: Option<&Principal>,
    launched: &mut Vec<Value>,
    skipped: &mut Vec<Value>,
) {
    let may_ingest = principal.is_some_and(|p| p.has("connector:manage"));
    if may_ingest {
        let visible = super::connectors::list_connectors(state, principal).await;
        let visible_ids: Vec<String> = visible
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        let ingestible = match state.pg.as_deref() {
            Some(pool) => lakehouse_store::connectors::list_ingestible_connectors(pool)
                .await
                .unwrap_or_default(),
            None => Vec::new(),
        };
        let mut any = false;
        for connector in ingestible.iter().filter(|c| visible_ids.contains(&c.id)) {
            any = true;
            if connector.ingest_mode == "cdc" {
                skipped.push(json!({ "step": "ingest", "connector": connector.id,
                    "reason": "CDC connector: Debezium streams it continuously" }));
                continue;
            }
            let result = response_to_value(
                crate::routes::connectors::ingest_run(
                    State(state.clone()),
                    Path(connector.id.clone()),
                )
                .await
                .into_response(),
            )
            .await;
            if result.get("error").is_some() || result.get("supported") == Some(&json!(false)) {
                skipped
                    .push(json!({ "step": "ingest", "connector": connector.id, "result": result }));
            } else {
                launched
                    .push(json!({ "step": "ingest", "connector": connector.id, "result": result }));
            }
        }
        if !any {
            skipped.push(json!({ "step": "ingest", "reason": "no connector has an ingest spec" }));
        }
    } else {
        skipped.push(json!({ "step": "ingest",
            "reason": "running connector ingest needs connector:manage, which this user does not have" }));
    }
}

pub(super) async fn get_build_status(dagster: &lakehouse_dagster::DgClient) -> Value {
    let jobs = dagster.list_jobs().await;
    let runs = dagster.list_runs(10).await;
    match (jobs, runs) {
        (Ok(jobs), Ok(runs)) => {
            let recent: Vec<Value> = runs
                .iter()
                .map(|r| {
                    json!({
                        "job": r.job_name,
                        "status": lakehouse_dagster::map_run_status(&r.status),
                        "startedAt": r.start_time.map(lakehouse_dagster::iso_from_unix_seconds),
                    })
                })
                .collect();
            json!({ "jobs": jobs, "recentRuns": recent })
        }
        (Err(err), _) | (_, Err(err)) => upstream_error::report(
            &upstream_error::SERVICE,
            upstream_error::Class::Failed,
            &err,
        )
        .to_json(),
    }
}

// ── T2.2 Maintenance (see the copilot-operations-handover plan's C2) ────

/// Launches `bronze_maintenance_job` — the SAME job `DgClient::launch_run`
/// call [`trigger_build`] already makes for `refresh_lakehouse`, just a
/// different job name. There is deliberately no run-config here: per C2,
/// `launch_run` accepts a job name only, and the job itself always runs
/// its dry pass then its applied pass in one go — there is no way to ask
/// for only the dry half.
pub(super) async fn run_bronze_maintenance(dagster: &lakehouse_dagster::DgClient) -> Value {
    match dagster.launch_run("bronze_maintenance_job").await {
        Ok(outcome) => {
            // F2.7: `outcome.failure` is the typed `LaunchFailure`. The
            // tool's `error` is the FIXED classified string — Dagster's
            // own text was logged at the dagster crate boundary.
            if outcome.failure.is_some() {
                return json!({ "error": "Dagster did not accept the maintenance run" });
            }
            json!({
                "launched": true,
                "runId": outcome.run_id,
                "note": "Maintenance Bronze dijalankan: file data/manifest Iceberg yatim akan \
                         dihapus. Cek hasilnya dengan get_maintenance_metrics.",
            })
        }
        Err(err) => upstream_error::report(
            &upstream_error::SERVICE,
            upstream_error::Class::Failed,
            &err,
        )
        .to_json(),
    }
}

// ── T1.3 pipeline-operations tools ──────────────────────────────────────

/// `headers: HeaderMap::new()` — no `X-Tenant` selection from the copilot
/// dispatcher today, so `tenant_scope::resolve` falls back to the
/// principal's own first tenant (or `None`/empty list if it belongs to
/// none), the same default an interactive caller gets by omitting the
/// header.
pub(super) async fn list_pipelines(state: &AppState, principal: Option<&Principal>) -> Value {
    let extension = principal.cloned().map(Extension);
    response_to_value(
        crate::routes::pipelines::list(State(state.clone()), extension, HeaderMap::new()).await,
    )
    .await
}

pub(super) async fn list_pipeline_runs(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    let id = arg_str(args, "id");
    if id.is_empty() {
        return json!({ "error": "id is required" });
    }
    // F2.1 (PR #59 review): forward the principal to the route so the
    // F2.1 scope check (`in_scope`) runs — a tool call WITHOUT a
    // principal (e.g. an internal caller that bypasses the AI auth
    // middleware) would see the route fail closed and return 404. Same
    // `principal: Option<&Principal>` shape as `trigger_pipeline` /
    // `pause_pipeline` already take.
    let extension = principal.cloned().map(Extension);
    response_to_value(
        crate::routes::pipelines::runs(State(state.clone()), extension, HeaderMap::new(), Path(id))
            .await,
    )
    .await
}

/// Most log lines the assistant receives from one run log call. The route
/// caps a page at 500; the tool keeps a small, relevant slice so the model's
/// 8,000-character tool-result cap cannot cut the JSON in half.
const MAX_RUN_LOG_LINES: usize = 40;
/// Most `ERROR`/`CRITICAL` lines kept ahead of the latest lines.
const MAX_RUN_LOG_ERROR_LINES: usize = 20;
/// Longest single log message handed to the model, in characters.
const MAX_RUN_LOG_MESSAGE_CHARS: usize = 400;
/// Character budget for the whole `lines` array, keeping the JSON result
/// comfortably below the chat loop's 8,000-character payload cap.
const MAX_RUN_LOG_TOTAL_CHARS: usize = 5_000;

fn truncate_line(text: &str, max: usize) -> (String, bool) {
    if text.chars().count() <= max {
        (text.to_owned(), false)
    } else {
        let mut out: String = text.chars().take(max).collect();
        out.push('…');
        (out, true)
    }
}

/// Turns the route's page of run-log lines into the bounded, redacted slice
/// the assistant receives (`AI-51`, QA `LH-WEB-17-03`). Error lines are kept
/// first (up to [`MAX_RUN_LOG_ERROR_LINES`], newest last) and the newest
/// remaining lines fill the rest of [`MAX_RUN_LOG_LINES`] and
/// [`MAX_RUN_LOG_TOTAL_CHARS`], so a long log still shows why it failed.
/// Every message goes through [`crate::upstream_error::redact`] first (no
/// credentials in a tool result) and is capped at
/// [`MAX_RUN_LOG_MESSAGE_CHARS`].
fn bounded_run_log_lines(raw: &[Value], route_page_full: bool) -> (Vec<Value>, bool) {
    struct Entry {
        value: Value,
        is_error: bool,
        size: usize,
    }
    let mut entries: Vec<Entry> = Vec::new();
    let mut truncated = route_page_full;
    for line in raw {
        let Some(message) = line.get("message").and_then(Value::as_str) else {
            continue;
        };
        if message.trim().is_empty() {
            continue;
        }
        let redacted = crate::upstream_error::redact(message);
        let (message, cut) = truncate_line(&redacted, MAX_RUN_LOG_MESSAGE_CHARS);
        truncated |= cut;
        let level = line
            .get("level")
            .and_then(Value::as_str)
            .unwrap_or("INFO")
            .to_owned();
        let is_error =
            level.eq_ignore_ascii_case("ERROR") || level.eq_ignore_ascii_case("CRITICAL");
        let value = json!({
            "ts": line.get("ts").cloned().unwrap_or(Value::Null),
            "level": level,
            "stepKey": line.get("stepKey").cloned().unwrap_or(Value::Null),
            "message": message,
        });
        let size = serde_json::to_string(&value).map_or(0, |text| text.chars().count());
        entries.push(Entry {
            value,
            is_error,
            size,
        });
    }
    let total = entries.len();
    let mut chosen: Vec<usize> = Vec::new();
    let mut error_count = 0usize;
    let mut total_chars = 0usize;
    for (pos, entry) in entries.iter().enumerate().rev() {
        if !entry.is_error {
            continue;
        }
        if error_count >= MAX_RUN_LOG_ERROR_LINES || chosen.len() >= MAX_RUN_LOG_LINES {
            truncated = true;
            continue;
        }
        if total_chars + entry.size > MAX_RUN_LOG_TOTAL_CHARS {
            truncated = true;
            continue;
        }
        chosen.push(pos);
        error_count += 1;
        total_chars += entry.size;
    }
    for (pos, entry) in entries.iter().enumerate().rev() {
        if entry.is_error || chosen.contains(&pos) {
            continue;
        }
        if chosen.len() >= MAX_RUN_LOG_LINES || total_chars + entry.size > MAX_RUN_LOG_TOTAL_CHARS {
            truncated = true;
            continue;
        }
        chosen.push(pos);
        total_chars += entry.size;
    }
    if chosen.len() < total {
        truncated = true;
    }
    chosen.sort_unstable();
    let lines = chosen
        .into_iter()
        .map(|pos| entries[pos].value.clone())
        .collect();
    (lines, truncated)
}

/// `get_pipeline_run_logs` (`AI-51`, QA `LH-WEB-17-03`): reads one run's
/// log through the real `GET /api/pipelines/{id}/runs/{runId}/logs` handler
/// so the run's pipeline scope check (`enforce_run_id_pipeline_scope`), the
/// 404 for a missing run, and the route's classified upstream failure all
/// apply unchanged. `run_logs`'s response on a `Dagster` failure already
/// carries `upstream_message`'s fixed sentence and reference, never the
/// upstream text. The route's first page is bounded and redacted here before
/// it reaches the model; the browser sees the same bounded slice in the
/// tool step.
pub(super) async fn get_pipeline_run_logs(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    let run_id = arg_str(args, "runId");
    if run_id.is_empty() {
        return json!({ "error": "runId is required" });
    }
    let Some(principal) = principal else {
        return json!({ "error": "reading a pipeline run's log needs a signed-in user" });
    };
    let response = crate::routes::pipelines::run_logs(
        State(state.clone()),
        Extension(principal.clone()),
        HeaderMap::new(),
        Path((String::new(), run_id.clone())),
        Query(crate::routes::pipelines::LogsQuery {
            cursor: None,
            limit: Some(crate::routes::pipelines::MAX_LOG_LINES_PER_PAGE),
        }),
    )
    .await;
    let body = response_to_value(response).await;
    if body.get("error").is_some() {
        return body;
    }
    let raw = body
        .get("lines")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let page_full = raw.len() >= crate::routes::pipelines::MAX_LOG_LINES_PER_PAGE as usize;
    let (lines, truncated) = bounded_run_log_lines(raw, page_full);
    let mut out = json!({
        "runId": run_id,
        "lines": lines,
        "truncated": truncated,
    });
    if truncated && let Some(map) = out.as_object_mut() {
        map.insert(
            "note".to_owned(),
            json!("Showing the error lines and newest lines of the run log here; the full log is on the pipeline run page."),
        );
    }
    out
}

/// `principal` is forwarded as `Option<Extension<Principal>>` — the same
/// re-wrapping `routes::ai::tools::connectors::create_connector` already
/// does for `routes::connectors::create` (WS5 item D3/D4): this internal
/// call bypasses axum's auth middleware, so `routes::pipelines::trigger`
/// (which now writes a real `pipeline.trigger` `audit_event` under the real
/// principal) gets the SAME `Principal` the copilot dispatcher was
/// handed, and 401s honestly when there is none.
///
/// R4 plan 2c: `args["runConfig"]` (optional JSON object) is forwarded
/// to the route unchanged. The route validates the config against the
/// job's schema and either launches (on success) or returns a structured
/// 400 (on `RunConfigValidationInvalid`) — both of which the
/// `response_to_value` wrapper surfaces here as a 200 JSON object with
/// `{ error }` / the route's success body, since the copilot dispatcher
/// turns every `Response` from these tools into the same payload shape.
pub(super) async fn trigger_pipeline(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    let id = arg_str(args, "id");
    if id.is_empty() {
        return json!({ "error": "id is required" });
    }
    let run_config = args.get("runConfig").cloned();
    // BLD-12: `fullRefresh` on a tool call means the same thing as on the
    // console's button — a full atomic rebuild of the authored target.
    let full_refresh = args.get("fullRefresh").and_then(Value::as_bool);
    let body = Json(TriggerBody {
        run_config,
        full_refresh,
    });
    let extension = principal.cloned().map(Extension);
    response_to_value(
        crate::routes::pipelines::trigger(
            State(state.clone()),
            extension,
            HeaderMap::new(),
            Path(id),
            Some(body),
        )
        .await,
    )
    .await
}

pub(super) async fn retry_pipeline_run(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    let run_id = arg_str(args, "runId");
    if run_id.is_empty() {
        return json!({ "error": "runId is required" });
    }
    // F2.9 (PR #59 review, `plans/pipelines/day-1-fixes/
    // f2-tenant-scope-and-run-config.md` Part D): `stepKeys` that is
    // NOT an array of strings used to silently fall through to
    // "re-run every step" — the `Value::as_array()` adapter returned
    // `None` for a string/object/null `stepKeys`, and the body
    // builder then took the empty-body branch (or the `fromFailure`
    // branch, whichever matched first). That is a silent
    // reinterpretation of an obvious caller bug: a model that typed
    // `"stepKeys": "foo"` deserved a 400, not a different run.
    //
    // The check is the same shape the rest of this file uses for
    // argument validation (`{"error": …}` keyed by a stable label,
    // like `id is required` above and `runId is required`).
    // Plan 1c (R2, day-1): the copilot tool can ask for a specific
    // subset of steps via the `stepKeys` array — the route layer
    // builds the body, so the tool cannot drift from the console's
    // own contract for `{"strategy":"selected","stepKeys":[...]}`.
    // `fromFailure: true` keeps its existing meaning (re-runs only
    // the failed steps). When both are present, `stepKeys` wins —
    // it is the more specific request, and a model that names keys
    // is presumed to know what it wants.
    let body = match args.get("stepKeys") {
        Some(Value::Array(step_keys)) => {
            // The route layer's body builder serializes the array
            // verbatim; an array containing a non-string would
            // survive the JSON encode and produce an invalid body
            // downstream. Reject now so the failure shape is the
            // same one the type-level mismatch above gives.
            if !step_keys.iter().all(Value::is_string) {
                return json!({
                    "error": "stepKeys must be an array of strings (e.g. [\"step_a\", \"step_b\"])"
                });
            }
            let keys_json = serde_json::to_string(step_keys).unwrap_or_else(|_| "[]".to_owned());
            Bytes::from(format!(
                r#"{{"strategy":"selected","stepKeys":{keys_json}}}"#
            ))
        }
        Some(_) => {
            return json!({
                "error": "stepKeys must be an array of strings (e.g. [\"step_a\", \"step_b\"])"
            });
        }
        None => {
            if args.get("fromFailure").and_then(Value::as_bool) == Some(true) {
                Bytes::from_static(br#"{"strategy":"fromFailure"}"#)
            } else {
                Bytes::new()
            }
        }
    };
    // F2.1 (PR #59 review): forward the principal so the route's runId
    // scope check (`enforce_run_id_pipeline_scope`) runs. A tool call
    // without a principal returns 404 from the same path it does for
    // a restricted caller — `Restricted(None)` sees nothing.
    let extension = principal.cloned().map(Extension);
    response_to_value(
        crate::routes::pipelines::retry_run(
            State(state.clone()),
            extension,
            HeaderMap::new(),
            Path(run_id),
            body,
        )
        .await,
    )
    .await
}

pub(super) async fn pause_pipeline(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    let id = arg_str(args, "id");
    if id.is_empty() {
        return json!({ "error": "id is required" });
    }
    let extension = principal.cloned().map(Extension);
    response_to_value(
        crate::routes::pipelines::pause(
            State(state.clone()),
            extension,
            HeaderMap::new(),
            Path(id),
        )
        .await,
    )
    .await
}

pub(super) async fn resume_pipeline(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    let id = arg_str(args, "id");
    if id.is_empty() {
        return json!({ "error": "id is required" });
    }
    let extension = principal.cloned().map(Extension);
    response_to_value(
        crate::routes::pipelines::resume(
            State(state.clone()),
            extension,
            HeaderMap::new(),
            Path(id),
        )
        .await,
    )
    .await
}

pub(super) async fn cancel_pipeline_run(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    let run_id = arg_str(args, "runId");
    if run_id.is_empty() {
        return json!({ "error": "runId is required" });
    }
    // F2.1 (PR #59 review): forward the principal so the route's runId
    // scope check runs. Same posture as `retry_pipeline_run` above.
    let extension = principal.cloned().map(Extension);
    response_to_value(
        crate::routes::pipelines::cancel_run(
            State(state.clone()),
            extension,
            HeaderMap::new(),
            Path(run_id),
        )
        .await,
    )
    .await
}

pub(super) async fn create_pipeline(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    let Some(principal) = principal else {
        return json!({ "error": "creating a pipeline needs a signed-in user" });
    };
    let mut body = args.clone();
    body.entry("kind").or_insert(json!("batch"));
    body.entry("schedule").or_insert(json!("manual"));
    api_result_to_value(
        crate::routes::pipelines::create(
            State(state.clone()),
            Extension(principal.clone()),
            // No request headers reach a tool call, so the pipeline lands in
            // the principal's first tenant: `tenant_scope::resolve`'s own
            // fallback when no `x-tenant` header is sent.
            HeaderMap::new(),
            axum::body::Bytes::from(Value::Object(body).to_string()),
        )
        .await,
    )
    .await
}

pub(super) async fn get_pipeline(state: &AppState, args: &Map<String, Value>) -> Value {
    let id = arg_str(args, "id");
    if id.is_empty() {
        return json!({ "error": "id is required" });
    }
    // F2.1 (PR #59 review): tool calls run with no `x-tenant` header
    // and no principal — the helper fails closed and the route returns the
    // standard 404. A principal-bearing tool entry point already runs
    // the F2.1 scope check on the matching path.
    response_to_value(
        crate::routes::pipelines::detail(State(state.clone()), None, HeaderMap::new(), Path(id))
            .await,
    )
    .await
}

pub(super) async fn mark_pipeline_ready(state: &AppState, args: &Map<String, Value>) -> Value {
    let id = arg_str(args, "id");
    if id.is_empty() {
        return json!({ "error": "id is required" });
    }
    api_result_to_value(
        crate::routes::pipelines::set_status_route(
            State(state.clone()),
            None,
            HeaderMap::new(),
            Path(id),
            axum::body::Bytes::from(json!({ "status": "ready" }).to_string()),
        )
        .await,
    )
    .await
}

/// BLD-2 (T5): set or clear an authored pipeline's target lag from an assistant tool call.
/// Resolves `pipeline` as either an authored id (`pl-…`) or by pipeline name / target table,
/// then forwards to [`crate::routes::authored_pipelines::apply_set_target_lag`].
pub(super) async fn set_pipeline_target_lag(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    let Some(principal) = principal else {
        return json!({ "error": "setting pipeline target lag needs a signed-in user" });
    };
    let pipeline_arg = arg_str(args, "pipeline");
    if pipeline_arg.is_empty() {
        return json!({ "error": "pipeline is required" });
    }
    // BLD-2 review R1 SHOULD-FIX 12: require targetLag explicitly
    let Some(target_lag_val) = args.get("targetLag") else {
        return json!({ "error": "targetLag is required (use null to clear)" });
    };
    // QA AI-50 retest: models pass `{}` (or a null/empty `kind`) to mean
    // "clear", just like JSON null. Tolerate that as None; omitted targetLag
    // is still refused above, and any non-empty string or unknown kind still
    // falls through to the strict TargetLag deserializer and is refused.
    let clears_target_lag = target_lag_val.as_object().is_some_and(|obj| {
        obj.get("kind").is_none_or(|kind| {
            kind.is_null() || kind.as_str().is_some_and(|value| value.trim().is_empty())
        })
    });
    let target_lag: Option<lakehouse_store::pipelines::TargetLag> =
        if target_lag_val.is_null() || clears_target_lag {
            None
        } else {
            match serde_json::from_value(target_lag_val.clone()) {
                Ok(tl) => Some(tl),
                Err(err) => return json!({ "error": format!("invalid targetLag: {err}") }),
            }
        };
    let pool = match crate::routes::pipelines::pool(state) {
        Ok(pool) => pool,
        // Through `api_result_to_value`'s choke point, the same way the
        // `apply_set_target_lag` error below it is returned: the rejection's
        // own classified body, never this error value's text copied by hand.
        Err(err) => return api_result_to_value::<()>(Err(crate::error::ApiRejection(err))).await,
    };
    // BLD-2 review R1 BLOCKER 1: the name/target lookup is scoped to the
    // caller's own scope, and a database failure is propagated instead of
    // being folded into "resolve it as an id". No request headers reach a
    // tool call, so the scope resolves the way `create_pipeline` above
    // resolves a new pipeline's tenant: the principal's first tenant, and
    // `Unrestricted` only for a Platform Admin who sent no `X-Tenant`.
    // `apply_set_target_lag` re-checks `in_scope` on the id this produces,
    // so a name that resolves to another tenant's row is answered with the
    // same not-found as an unknown pipeline.
    let pipeline_id = if pipeline_arg.starts_with("pl-") {
        pipeline_arg.clone()
    } else {
        let scope = match crate::routes::authored_pipelines::resolve_caller_scope(
            principal,
            &HeaderMap::new(),
        ) {
            Ok(scope) => scope,
            Err(err) => return api_result_to_value::<()>(Err(err)).await,
        };
        let candidates: Vec<(String, Option<Uuid>)> =
            match sqlx::query_as::<_, (String, Option<Uuid>)>(
                "SELECT id, tenant_id FROM pipeline_definition WHERE name = $1 OR target = $1",
            )
            .bind(&pipeline_arg)
            .fetch_all(pool)
            .await
            {
                Ok(rows) => rows,
                Err(err) => {
                    return api_result_to_value::<()>(Err(
                        lakehouse_store::StoreError::from(err).into()
                    ))
                    .await;
                }
            };
        match candidates.into_iter().find(|(_, row_tenant)| {
            crate::routes::authored_pipelines::matches_scope(scope, *row_tenant)
        }) {
            Some((id, _)) => id,
            // An unknown name stays the name: `apply_set_target_lag`'s
            // `authored_only` answers `Pipeline <name> not found`, the
            // same body as a name that exists in another tenant.
            None => pipeline_arg.clone(),
        }
    };
    // BLD-2 review R2 BLOCKER 1: pass tool own headers (&HeaderMap::new())
    let res = crate::routes::authored_pipelines::apply_set_target_lag(
        state,
        principal,
        &HeaderMap::new(),
        &pipeline_id,
        target_lag,
    )
    .await;
    match res {
        Ok(updated) => {
            state.orchestrator_reloader.request_reload();
            crate::routes::authored_pipelines::with_orchestrator(&updated, false)
        }
        Err(err) => api_result_to_value::<()>(Err(err)).await,
    }
}

#[cfg(test)]
mod t1_3_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;

    use lakehouse_auth::{PermissionSet, PrincipalId};
    use lakehouse_dagster::LaunchFailure;
    use sqlx::PgPool;
    use uuid::Uuid;
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::config::Config;

    fn state() -> AppState {
        AppState::new(Config::from_map(&HashMap::new()).unwrap())
    }

    fn state_with_dagster(server_uri: &str) -> AppState {
        let mut env = HashMap::new();
        env.insert("DAGSTER_URL".to_owned(), format!("{server_uri}/graphql"));
        AppState::new(Config::from_map(&env).expect("a valid test Config"))
    }

    /// A logged-in principal holding `pipeline:write` — the permission
    /// `POST /api/pipelines/{id}/trigger` is gated on, so
    /// `trigger_pipeline` tests exercise the tool with the identity
    /// the copilot dispatcher would actually pass (same fixture shape
    /// as `routes::ai::tools::connectors::fixture_user_principal`).
    fn fixture_user_principal() -> Principal {
        Principal {
            id: PrincipalId::User(Uuid::from_u128(1)),
            tenant_ids: Vec::new(),
            display_name: "fixture".to_owned(),
            permissions: PermissionSet::parse("pipeline:write"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    #[tokio::test]
    async fn every_id_or_run_id_tool_requires_its_argument() {
        let s = state();
        assert_eq!(
            list_pipeline_runs(&s, None, &Map::new()).await,
            json!({ "error": "id is required" })
        );
        assert_eq!(
            trigger_pipeline(&s, None, &Map::new()).await,
            json!({ "error": "id is required" })
        );
        assert_eq!(
            pause_pipeline(&s, None, &Map::new()).await,
            json!({ "error": "id is required" })
        );
        assert_eq!(
            resume_pipeline(&s, None, &Map::new()).await,
            json!({ "error": "id is required" })
        );
        assert_eq!(
            retry_pipeline_run(&s, None, &Map::new()).await,
            json!({ "error": "runId is required" })
        );
        assert_eq!(
            cancel_pipeline_run(&s, None, &Map::new()).await,
            json!({ "error": "runId is required" })
        );
        assert_eq!(
            get_pipeline_run_logs(&s, None, &Map::new()).await,
            json!({ "error": "runId is required" })
        );
    }

    #[tokio::test]
    async fn get_pipeline_run_logs_refuses_without_a_signed_in_user() {
        let s = state();
        let mut args = Map::new();
        args.insert("runId".to_owned(), json!("run-1"));
        assert_eq!(
            get_pipeline_run_logs(&s, None, &args).await,
            json!({ "error": "reading a pipeline run's log needs a signed-in user" })
        );
    }

    /// `AI-51` (QA `LH-WEB-17-03`): the run-log tool keeps the error line and
    /// newest bounded lines, drops empty events, redacts credentials, and
    /// truncates one oversized message.
    #[tokio::test]
    async fn get_pipeline_run_logs_returns_bounded_redacted_lines() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("pipelineRunOrError"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": { "pipelineRunOrError": {
                    "__typename": "Run",
                    "pipelineName": "silver_rebuild",
                } }
            })))
            .mount(&server)
            .await;
        let mut events = vec![
            json!({
                "timestamp": "1789668190285", "level": "INFO", "stepKey": null, "message": ""
            }),
            json!({
                "timestamp": "1789668190286",
                "level": "ERROR",
                "stepKey": "silver_rebuild_op",
                "message": "authored pipeline 'pl-x' failed during prepare (ValueError): root cause password=hunter2 postgres://admin:hunter2@db.internal:5432/x",
            }),
        ];
        for i in 0..60_u32 {
            events.push(json!({
                "timestamp": format!("{}", 1_789_668_191_000_i64 + i64::from(i)),
                "level": "INFO",
                "stepKey": "silver_rebuild_op",
                "message": format!("info line {i}"),
            }));
        }
        events.push(json!({
            "timestamp": "1789668199999",
            "level": "INFO",
            "stepKey": "silver_rebuild_op",
            "message": "z".repeat(600),
        }));
        Mock::given(method("POST"))
            .and(body_string_contains("logsForRun"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": { "logsForRun": {
                    "__typename": "EventConnection",
                    "events": events,
                    "cursor": "cursor-1",
                    "hasMore": true,
                } }
            })))
            .mount(&server)
            .await;

        let state = state_with_dagster(&server.uri());
        let principal = fixture_user_principal();
        let mut args = Map::new();
        args.insert("runId".to_owned(), json!("run-1"));
        let body = get_pipeline_run_logs(&state, Some(&principal), &args).await;
        assert!(body.get("error").is_none(), "{body}");
        assert_eq!(body["runId"], json!("run-1"));
        assert_eq!(body["truncated"], json!(true));
        let lines = body["lines"].as_array().expect("lines array");
        assert!(
            !lines.is_empty(),
            "the run log page must return lines: {body}"
        );
        assert!(
            lines.len() <= MAX_RUN_LOG_LINES,
            "bounded lines: {}",
            lines.len()
        );
        let first = lines[0]["message"].as_str().unwrap_or_default();
        assert!(first.contains("root cause"), "{first}");
        assert!(!first.contains("hunter2"), "credentials redacted: {first}");
        assert!(
            first.contains("postgres://***@"),
            "URL userinfo redacted: {first}"
        );
        assert!(
            first.contains("password=***"),
            "credential key redacted: {first}"
        );
        assert!(
            lines
                .iter()
                .all(|line| !line["message"].as_str().unwrap_or("").trim().is_empty()),
            "empty lifecycle events are dropped"
        );
        let long = lines
            .iter()
            .map(|line| line["message"].as_str().unwrap_or(""))
            .find(|message| message.ends_with('…'))
            .expect("the oversized line is truncated with a marker");
        assert!(
            long.chars().count() <= MAX_RUN_LOG_MESSAGE_CHARS + 1,
            "message length {}",
            long.chars().count()
        );
        assert!(body["note"].is_string(), "{body}");
        assert!(body.to_string().chars().count() <= 8_000, "{body}");
    }

    /// `AI-51`: a `Dagster` `PythonError` while reading the log reaches the
    /// model as the fixed upstream failure sentence and reference, never the
    /// orchestrator's own message.
    #[tokio::test]
    async fn get_pipeline_run_logs_classifies_an_orchestrator_error() {
        const SENTINEL: &str = "PLANTED_DAGSTER_LOG_SENTINEL_9099";
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("pipelineRunOrError"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": { "pipelineRunOrError": {
                    "__typename": "Run",
                    "pipelineName": "silver_rebuild",
                } }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains("logsForRun"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": { "logsForRun": {
                    "__typename": "PythonError",
                    "message": format!("log read refused — {SENTINEL}"),
                } }
            })))
            .mount(&server)
            .await;

        let state = state_with_dagster(&server.uri());
        let principal = fixture_user_principal();
        let mut args = Map::new();
        args.insert("runId".to_owned(), json!("run-2"));
        let body = get_pipeline_run_logs(&state, Some(&principal), &args).await;
        let text = body.to_string();
        assert!(!text.contains(SENTINEL), "{text}");
        let error = body["error"].as_str().unwrap_or_default();
        let reference = error
            .strip_prefix("The request to a backing service failed. Reference: ")
            .unwrap_or_else(|| panic!("fixed sentence and reference: {error}"));
        assert_eq!(reference.len(), 10, "{error}");
        assert!(reference.chars().all(|c| c.is_ascii_hexdigit()), "{error}");
    }

    // ── F2.7 sentinels — see `LakehousePlanDay1.md` (Sentinel-Test
    //    Discipline). Each test puts a UNIQUE sentinel in the upstream
    //    GraphQL response and asserts the tool body carries the FIXED
    //    classified string. The upstream detail is logged at the
    //    `lakehouse-dagster` crate boundary (`tracing::warn!`), not in
    //    the tool response.

    /// F2.7 SENTINEL: `trigger_build`'s `DEMO_BUILD_JOB` launch path.
    /// A `PythonError` from Dagster's `launchRun` carries a UNIQUE
    /// sentinel in `message`; the tool body's `error` MUST be the
    /// fixed `"Dagster did not accept the build run"` and the
    /// sentinel MUST NOT appear.
    #[tokio::test]
    async fn trigger_build_demo_path_returns_fixed_body_when_dagster_python_errors() {
        const SENTINEL: &str = "TOOL_TRIGGER_BUILD_PY_SENTINEL_444000";
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::body_string_contains(
                "repositoriesOrError",
            ))
            // Production `list_jobs` makes ONE GraphQL call whose
            // root field is `repositoriesOrError`; the response carries
            // `nodes[].jobs[].name` (see `lakehouse-dagster::list_jobs`).
            // Returning the `DEMO_BUILD_JOB` ("refresh_lakehouse") here
            // makes `trigger_build` take the demo launch path and call
            // `launchRun(DEMO_BUILD_JOB)`, whose mock below answers
            // `PythonError` so the FIXED refusal body is the assertion.
            // Earlier revisions of this test matched the queries
            // `listJobs` / `listJobsForRepository` from the console
            // client, but `list_jobs` does NOT emit either query — the
            // mock never matched, the response shape was missing
            // `nodes[].jobs[].name`, and `list_jobs` failed to
            // deserialize so `trigger_build` returned the early
            // "could not be reached" error instead of the launch
            // failure this test pins.
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "data": { "repositoriesOrError": {
                    "__typename": "RepositoryConnection",
                    "nodes": [{
                        "jobs": [{ "name": "refresh_lakehouse" }],
                    }]
                } }
            })))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::body_string_contains("launchRun"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "data": { "launchRun": {
                    "__typename": "PythonError",
                    "message": format!("launch attempt refused — {SENTINEL}"),
                    "className": "DagsterInvalidDefinitionError",
                    "stack": [],
                    "causes": [],
                } }
            })))
            .mount(&server)
            .await;

        let state = state_with_dagster(&server.uri());
        let body = trigger_build(&state, None).await;
        let body_str = body.to_string();
        assert!(
            !body_str.contains(SENTINEL),
            "Dagster's PythonError message MUST NOT be forwarded into trigger_build body, got {body_str}",
        );
        assert_eq!(
            body,
            json!({ "error": "Dagster did not accept the build run" }),
            "trigger_build refusal body MUST be the fixed classified string",
        );
        // Sanity: the dagster crate classified the refusal to `Refused`.
        assert_eq!(
            LaunchFailure::Refused.as_str(),
            "refused",
            "F2.7 typed `LaunchFailure::Refused` classifier returns the fixed `refused` body fragment"
        );
    }

    /// F2.7 SENTINEL: `trigger_build`'s "no `demo_build_job`" path —
    /// which calls `launch_run` for each authored pipeline. A
    /// `PythonError` from Dagster's `launchRun` carries a UNIQUE
    /// sentinel in `message`; the tool body's per-step `skipped`
    /// `error` MUST be the fixed `"Dagster did not accept the run"`
    /// and the sentinel MUST NOT appear.
    #[tokio::test]
    async fn trigger_build_authored_pipelines_path_returns_fixed_body_when_dagster_python_errors() {
        const SENTINEL: &str = "TOOL_TRIGGER_AUTHORED_PY_SENTINEL_555111";
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::body_string_contains(
                "repositoriesOrError",
            ))
            // Production `list_jobs` returns the named jobs in this code
            // location; `trigger_build` only takes the demo launch path
            // when `DEMO_BUILD_JOB` (`refresh_lakehouse`) is present,
            // so the mock here returns the `authored__*` jobs the test
            // asserts on (the per-pipeline `launchRun` mock below
            // answers `PythonError`, and each errored pipeline is
            // recorded as a `skipped` entry). See the demo-path test
            // above for the same production-vs-test query mismatch.
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "data": { "repositoriesOrError": {
                    "__typename": "RepositoryConnection",
                    "nodes": [{
                        "jobs": [{ "name": "authored__orders" }],
                    }]
                } }
            })))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::body_string_contains("launchRun"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "data": { "launchRun": {
                    "__typename": "PythonError",
                    "message": format!("launch attempt refused — {SENTINEL}"),
                    "className": "DagsterInvalidDefinitionError",
                    "stack": [],
                    "causes": [],
                } }
            })))
            .mount(&server)
            .await;

        let state = state_with_dagster(&server.uri());
        let body = trigger_build(&state, None).await;
        let body_str = body.to_string();
        assert!(
            !body_str.contains(SENTINEL),
            "Dagster's PythonError message MUST NOT be forwarded into trigger_build body, got {body_str}",
        );
        let skipped = body["skipped"]
            .as_array()
            .expect("skipped is an array")
            .iter()
            .find(|s| s.get("job") == Some(&json!("authored__orders")))
            .expect("skipped entry for authored__orders");
        assert_eq!(
            skipped["error"], "Dagster did not accept the run",
            "trigger_build authored-pipeline refusal MUST be the fixed classified string",
        );
    }

    /// F2.7 SENTINEL: `run_bronze_maintenance` returning a
    /// `RunNotFoundError` from Dagster's `launchRun` carries a UNIQUE
    /// sentinel in `message`; the tool body's `error` MUST be the
    /// fixed `"Dagster did not accept the maintenance run"` and the
    /// sentinel MUST NOT appear.
    #[tokio::test]
    async fn run_bronze_maintenance_returns_fixed_body_when_dagster_python_errors() {
        const SENTINEL: &str = "TOOL_BRONZE_MAINTENANCE_SENTINEL_666222";
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::body_string_contains("launchRun"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "data": { "launchRun": {
                    "__typename": "PythonError",
                    "message": format!("maintenance refused — {SENTINEL}"),
                    "className": "DagsterInvalidDefinitionError",
                    "stack": [],
                    "causes": [],
                } }
            })))
            .mount(&server)
            .await;

        let state = state_with_dagster(&server.uri());
        let dagster = state.dagster.clone();
        let body = run_bronze_maintenance(&dagster).await;
        let body_str = body.to_string();
        assert!(
            !body_str.contains(SENTINEL),
            "Dagster's PythonError message MUST NOT be forwarded into run_bronze_maintenance body, got {body_str}",
        );
        assert_eq!(
            body,
            json!({ "error": "Dagster did not accept the maintenance run" }),
            "run_bronze_maintenance refusal body MUST be the fixed classified string",
        );
        assert_eq!(
            LaunchFailure::Refused.as_str(),
            "refused",
            "F2.7 typed `LaunchFailure::Refused` classifier returns the fixed `refused` body fragment"
        );
    }

    // ── F2.9 (`plans/pipelines/day-1-fixes/f2-tenant-scope-and-run-config.md`
    //    Part D) — the tool body's `stepKeys` validation and
    //    `runConfig` forwarding contracts. The route-level handler
    //    keeps its existing `{"error": "..."}` shape for argument
    //    validation, so the `stepKeys` tests below mirror the
    //    `runId is required` pattern from `run_id_required` above;
    //    the `runConfig` test pins tool → route with a wiremock
    //    `launchRun` matcher on `variables.cfg` instead, because the
    //    contract there is forwarding, not validation.

    /// F2.9 (PR #59 review): a `stepKeys` that is NOT a JSON array of
    /// strings must surface as an `{"error": "..."}` tool result,
    /// not silently fall through to a "re-run every step" body. The
    /// pre-F2.9 `Value::as_array()` adapter returned `None` for a
    /// string/null/object `stepKeys`, and the body builder then
    /// took the `fromFailure` / empty branch — a silent
    /// reinterpretation of an obvious caller bug.
    ///
    /// **Planned**: dropping the `Some(_)` / `Some(Value::Array(_))`
    /// type guards in [`retry_pipeline_run`] makes the test fail — a
    /// string `stepKeys` would fall through to `fromFailure` (or
    /// the empty-body branch), bypassing the `{"error": ...}`
    /// response.
    #[tokio::test]
    async fn retry_pipeline_run_returns_an_error_for_non_array_step_keys() {
        let state = state();
        for bad in [
            json!("step_a"),            // string
            json!(null),                // null
            json!({ "key": "step_a" }), // object
            json!(["step_a", 42]),      // array of mixed types
        ] {
            let mut args = Map::new();
            args.insert("runId".to_owned(), json!("abc-123"));
            args.insert("stepKeys".to_owned(), bad.clone());
            let body = retry_pipeline_run(&state, None, &args).await;
            assert_eq!(
                body,
                json!({
                    "error": "stepKeys must be an array of strings (e.g. [\"step_a\", \"step_b\"])"
                }),
                "non-array stepKeys {bad} must surface as an error result, not be silently reinterpreted"
            );
        }
    }

    /// F2.9 (PR #59 review): a valid array of strings STILL works —
    /// the validation rejects malformed input without breaking the
    /// happy path. The wiremock here is only there to keep the
    /// `state_with_dagster` route from hitting a real host; the
    /// assertion is about the ARG VALIDATION, not the network
    /// response — a malformed `stepKeys` never reaches the network
    /// call.
    #[tokio::test]
    async fn retry_pipeline_run_accepts_a_string_array_step_keys() {
        let server = wiremock::MockServer::start().await;
        // Three wiremock arms are needed:
        //
        // 1. `pipelineRunOrError` — the route's
        //    `enforce_run_id_pipeline_scope` looks up the run's
        //    pipeline name BEFORE re-executing. Returning a name with
        //    no `pl-` prefix short-circuits the scope check before any
        //    DB read (the function exits on the
        //    `pipeline_id_from_job_name` `else` branch).
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::body_string_contains(
                "pipelineRunOrError",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "data": { "pipelineRunOrError": {
                    "__typename": "Run",
                    "pipelineName": "silver_rebuild",
                } }
            })))
            .mount(&server)
            .await;
        // 2. `pipelineRunOrError` (status query) + `runOrError`
        //    (steps query) — the Selected strategy requires both:
        //    `pipeline_run_status` confirms the run exists, and
        //    `run_steps` fetches the parent run's known step keys for
        //    the per-key verification. Returning `stepStats` covering
        //    `step_a` and `step_b` makes the route pass the
        //    verification.
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::body_string_contains("runOrError"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "data": { "runOrError": {
                    "__typename": "Run",
                    "stepStats": [
                        { "stepKey": "step_a", "status": "SUCCESS" },
                        { "stepKey": "step_b", "status": "SUCCESS" },
                    ],
                } }
            })))
            .mount(&server)
            .await;
        // 3. `launchRunReexecution` — `retry_pipeline_run` posts
        //    `launchRunReexecution`, NOT `launchRun` (re-execution is a
        //    separate GraphQL mutation on Dagster's API). The wiremock
        //    exists only to keep the test hermetic; the assertion is
        //    about the absence of the validation
        //    `{"error": "stepKeys ..."}`.
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::body_string_contains("launchRunReexecution"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "data": { "launchRunReexecution": { "__typename": "LaunchRunSuccess", "run": { "runId": "abc-123" } } }
            })))
            .mount(&server)
            .await;
        let state = state_with_dagster(&server.uri());
        let mut args = Map::new();
        args.insert("runId".to_owned(), json!("abc-123"));
        args.insert("stepKeys".to_owned(), json!(["step_a", "step_b"]));
        let body = retry_pipeline_run(&state, None, &args).await;
        // The exact `{"runId": ...}` body shape the existing tool
        // contract produces; this test's only claim is "no
        // `{"error": "stepKeys ..."}` for valid input". Asserting
        // on the absence of the error key (rather than the run id)
        // is the literal negative-control for the test above.
        assert!(
            !body.as_object().is_some_and(|o| {
                o.get("error")
                    .and_then(Value::as_str)
                    .is_some_and(|e| e.contains("stepKeys"))
            }),
            "valid string-array stepKeys must NOT surface as the validation error: got {body}"
        );
    }

    /// F2.9 (PR #59 review, `plans/pipelines/day-1-fixes/
    /// f2-tenant-scope-and-run-config.md` Part D): `trigger_pipeline`
    /// MUST forward `args["runConfig"]` into the `TriggerBody` it
    /// hands to `routes::pipelines::trigger` — that tool → route seam
    /// is the only place the copilot's config can be dropped before
    /// it reaches Dagster. The route-level test
    /// `routes::pipelines::tests::trigger_with_config::
    /// trigger_with_valid_run_config_calls_launch_run_with_config`
    /// pins route → Dagster; this one pins tool → route: the
    /// wiremock's `body_partial_json` matcher on `variables.cfg` only
    /// matches when the caller's config arrives inside the
    /// `launchRun` mutation, so dropping the forwarding line in
    /// [`trigger_pipeline`] leaves the mock unmatched (wiremock
    /// answers 404), the launch errors, and the run-id assertion
    /// below fails.
    #[tokio::test]
    async fn trigger_pipeline_forwards_run_config_to_the_trigger_route() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::body_string_contains(
                "isPipelineConfigValid",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "data": { "isPipelineConfigValid": {
                    "__typename": "PipelineConfigValidationValid",
                    "pipelineName": "silver_rebuild" } }
            })))
            .mount(&server)
            .await;
        // The forwarding pin: `variables.cfg` must carry the exact
        // config the tool was handed, or this mock never matches.
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::body_string_contains("launchRun"))
            .and(wiremock::matchers::body_partial_json(json!({
                "variables": {
                    "cfg": { "ops": { "silver_rebuild_op": {
                        "config": { "target_table": "x" } } } },
                }
            })))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "data": { "launchRun": { "__typename": "LaunchRunSuccess",
                    "run": { "runId": "r-tool-config" } } }
            })))
            .mount(&server)
            .await;

        let state = state_with_dagster(&server.uri());
        let principal = fixture_user_principal();
        let mut args = Map::new();
        args.insert("id".to_owned(), json!("silver_rebuild"));
        args.insert(
            "runConfig".to_owned(),
            json!({ "ops": { "silver_rebuild_op": { "config": { "target_table": "x" } } } }),
        );
        let body = trigger_pipeline(&state, Some(&principal), &args).await;
        assert_eq!(
            body["id"],
            json!("r-tool-config"),
            "args[\"runConfig\"] must reach the trigger route's launch body unchanged: got {body}",
        );
    }

    #[tokio::test]
    async fn set_pipeline_target_lag_refuses_calls_without_principal() {
        let state = state();
        let res = set_pipeline_target_lag(&state, None, &Map::new()).await;
        assert_eq!(
            res,
            json!({ "error": "setting pipeline target lag needs a signed-in user" })
        );
    }

    #[tokio::test]
    async fn set_pipeline_target_lag_requires_pipeline_argument() {
        let state = state();
        let principal = fixture_user_principal();
        let res = set_pipeline_target_lag(&state, Some(&principal), &Map::new()).await;
        assert_eq!(res, json!({ "error": "pipeline is required" }));
    }

    #[tokio::test]
    async fn set_pipeline_target_lag_refuses_invalid_target_lag_format() {
        let state = state();
        let principal = fixture_user_principal();
        let mut args = Map::new();
        args.insert("pipeline".to_owned(), json!("pl-test"));
        args.insert("targetLag".to_owned(), json!("invalid_string"));
        let res = set_pipeline_target_lag(&state, Some(&principal), &args).await;
        assert!(
            res["error"]
                .as_str()
                .unwrap()
                .starts_with("invalid targetLag"),
            "got {res}"
        );
    }

    /// BLD-2 review R1 SHOULD-FIX 12: tool refuses omitted targetLag
    #[tokio::test]
    async fn set_pipeline_target_lag_refuses_omitted_target_lag() {
        let state = state();
        let principal = fixture_user_principal();
        let mut args = Map::new();
        args.insert("pipeline".to_owned(), json!("pl-test"));
        let res = set_pipeline_target_lag(&state, Some(&principal), &args).await;
        assert_eq!(
            res,
            json!({ "error": "targetLag is required (use null to clear)" })
        );
    }

    /// A real `tenant` row: `pipeline_definition.tenant_id` references
    /// `tenant (id)`, so a test that seeds a pipeline in a tenant has to
    /// create the tenant first.
    async fn seed_tenant(pool: &PgPool) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO tenant (id, name, slug, plan, residency) \
             VALUES ($1, 'Fixture tenant', $2, 'Standard', 'US')",
        )
        .bind(id)
        .bind(format!("fixture-{id}"))
        .execute(pool)
        .await
        .expect("seed a tenant row");
        id
    }

    /// A [`AppState`] whose Postgres pool is `pool`, built the way
    /// `Config::DATABASE_URL` builds it in production (so the test does
    /// not reach past the config choke point), plus a Dagster mock that
    /// answers a workspace reload.
    ///
    /// The mock server is returned with the state: wiremock hands a dropped
    /// server back to a shared pool and resets it, so a server dropped here
    /// could be taken by another test while this state still dials its
    /// `DAGSTER_URL`. Bind it to a named variable for the whole test.
    async fn state_with_pg(pool: &sqlx::PgPool) -> (AppState, MockServer) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("reloadWorkspace"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({ "data": { "reloadWorkspace": { "__typename": "Workspace" } } }),
            ))
            .mount(&server)
            .await;
        let options = pool.connect_options();
        let url = format!(
            "postgres://{}:postgres@{}:{}/{}",
            options.get_username(),
            options.get_host(),
            options.get_port(),
            options
                .get_database()
                .expect("#[sqlx::test] always targets a named database")
        );
        let mut env = HashMap::new();
        env.insert("DATABASE_URL".to_owned(), url);
        env.insert(
            "DAGSTER_URL".to_owned(),
            format!("{}/graphql", server.uri()),
        );
        // BLD-1 part 1 / D4: a Bronze input is compiled through it.
        env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
        let state = AppState::new(Config::from_map(&env).expect("valid test Config"));
        (state, server)
    }

    /// BLD-1 part 1 / D15: the assistant's `create_pipeline` takes `inputs`
    /// and `steps`, so a SQL step the model writes is stored as the
    /// definition (D1) — and, because the tool calls the CREATE route, the
    /// whole save-time check (D2–D6, D9) applies to it with no second copy.
    #[sqlx::test(migrations = "../../migrations")]
    async fn create_pipeline_accepts_inputs_and_a_sql_step(pool: PgPool) {
        let (state, _dagster) = state_with_pg(&pool).await;
        // A seeded Platform Admin: a real `app_user` (the `run_as` key) whose
        // role is the `*:*` the save-time gate needs.
        let user: Uuid =
            sqlx::query_scalar("SELECT id FROM app_user WHERE email = 'fajar@meridian.example'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let tenant: Uuid =
            sqlx::query_scalar("SELECT tenant_id FROM app_user_tenant WHERE user_id = $1 LIMIT 1")
                .bind(user)
                .fetch_one(&pool)
                .await
                .unwrap();
        let principal = Principal {
            id: PrincipalId::User(user),
            tenant_ids: vec![tenant],
            display_name: "Platform Admin".to_owned(),
            permissions: PermissionSet::parse("*:*"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        };

        let mut args = Map::new();
        args.insert("name".to_owned(), json!("tool-sql-step"));
        args.insert(
            "inputs".to_owned(),
            // R1-S6: an input zone the tool's own schema lists.
            json!([{ "name": "orders", "zone": "silver", "table": "orders" }]),
        );
        args.insert(
            "steps".to_owned(),
            json!([{ "name": "projected", "kind": "sql", "sql": "SELECT * FROM orders" }]),
        );
        args.insert("targetZone".to_owned(), json!("silver"));
        args.insert("targetTable".to_owned(), json!("tool_sql_out"));

        let created = create_pipeline(&state, Some(&principal), &args).await;
        assert_eq!(created["name"], "tool-sql-step", "{created}");
        let id = created["id"].as_str().expect("the created pipeline's id");
        let definition = lakehouse_store::pipelines::get_definition(&pool, id)
            .await
            .expect("get_definition")
            .expect("the pipeline exists");
        assert_eq!(definition.inputs.len(), 1);
        assert_eq!(definition.inputs[0].name, "orders");
        assert_eq!(definition.steps.len(), 1);
        assert!(
            !definition.steps[0].is_transform(),
            "the step is the SQL one"
        );
    }

    /// BLD-17 P15: the assistant's `create_pipeline` takes `published` and
    /// `onColumnChange`, and they reach the same CREATE route the console
    /// uses — so P1/P3 and the save-time gate apply with no second copy.
    #[sqlx::test(migrations = "../../migrations")]
    async fn create_pipeline_accepts_a_published_step_and_the_column_choice(pool: PgPool) {
        let (state, _dagster) = state_with_pg(&pool).await;
        let user: Uuid =
            sqlx::query_scalar("SELECT id FROM app_user WHERE email = 'fajar@meridian.example'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let tenant: Uuid =
            sqlx::query_scalar("SELECT tenant_id FROM app_user_tenant WHERE user_id = $1 LIMIT 1")
                .bind(user)
                .fetch_one(&pool)
                .await
                .unwrap();
        let principal = Principal {
            id: PrincipalId::User(user),
            tenant_ids: vec![tenant],
            display_name: "Platform Admin".to_owned(),
            permissions: PermissionSet::parse("*:*"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        };

        let mut args = Map::new();
        args.insert("name".to_owned(), json!("tool-published"));
        args.insert(
            "inputs".to_owned(),
            json!([{ "name": "orders", "zone": "silver", "table": "orders" }]),
        );
        args.insert(
            "steps".to_owned(),
            json!([
                { "name": "paid", "kind": "sql", "sql": "SELECT * FROM orders" },
                { "name": "final", "kind": "sql", "sql": "SELECT * FROM paid" },
            ]),
        );
        args.insert(
            "published".to_owned(),
            json!([{ "step": "paid", "zone": "silver", "table": "tool_published_paid" }]),
        );
        args.insert("onColumnChange".to_owned(), json!("fail"));
        args.insert("targetZone".to_owned(), json!("silver"));
        args.insert("targetTable".to_owned(), json!("tool_published_out"));

        let created = create_pipeline(&state, Some(&principal), &args).await;
        assert_eq!(created["name"], "tool-published", "{created}");
        assert_eq!(
            created["publishedTables"],
            json!(["silver.tool_published_paid"]),
            "{created}"
        );
        let id = created["id"].as_str().expect("the created pipeline's id");
        let definition = lakehouse_store::pipelines::get_definition(&pool, id)
            .await
            .expect("get_definition")
            .expect("the pipeline exists");
        assert_eq!(definition.published.len(), 1);
        assert_eq!(definition.published[0].step, "paid");
        assert_eq!(definition.on_column_change, "fail");
    }

    /// BLD-19: the assistant's `create_pipeline` advertises `serving` as
    /// the Gold zone and lands on the same CREATE route as the console.
    /// A Gold pipeline it authors must therefore store `serving.mart` —
    /// the id the catalog and lineage use — not an orphan `gold.mart`.
    #[sqlx::test(migrations = "../../migrations")]
    async fn create_pipeline_with_a_serving_target_stores_serving(pool: PgPool) {
        let (state, _dagster) = state_with_pg(&pool).await;
        let user: Uuid =
            sqlx::query_scalar("SELECT id FROM app_user WHERE email = 'fajar@meridian.example'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let tenant: Uuid =
            sqlx::query_scalar("SELECT tenant_id FROM app_user_tenant WHERE user_id = $1 LIMIT 1")
                .bind(user)
                .fetch_one(&pool)
                .await
                .unwrap();
        let principal = Principal {
            id: PrincipalId::User(user),
            tenant_ids: vec![tenant],
            display_name: "Platform Admin".to_owned(),
            permissions: PermissionSet::parse("*:*"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        };

        let mut args = Map::new();
        args.insert("name".to_owned(), json!("tool-serving-target"));
        args.insert(
            "inputs".to_owned(),
            json!([{ "name": "mart", "zone": "serving", "table": "mart_source" }]),
        );
        args.insert(
            "steps".to_owned(),
            json!([{ "name": "projected", "kind": "sql", "sql": "SELECT * FROM mart" }]),
        );
        args.insert("targetZone".to_owned(), json!("serving"));
        args.insert("targetTable".to_owned(), json!("tool_serving_out"));

        let created = create_pipeline(&state, Some(&principal), &args).await;
        assert_eq!(created["target"], "serving.tool_serving_out", "{created}");
        let id = created["id"].as_str().expect("the created pipeline's id");
        let stored = lakehouse_store::pipelines::get_pipeline(&pool, id)
            .await
            .expect("get_pipeline")
            .expect("the pipeline exists");
        assert_eq!(stored.target, "serving.tool_serving_out");
        let definition = lakehouse_store::pipelines::get_definition(&pool, id)
            .await
            .expect("get_definition")
            .expect("the definition exists");
        assert_eq!(definition.inputs[0].zone, "serving");
    }

    /// BLD-19 + BLD-33: the assistant's `create_pipeline` with a legacy
    /// `gold` input and target lands on the same CREATE route, so the
    /// stored definition and target are canonicalised to `serving`.
    #[sqlx::test(migrations = "../../migrations")]
    async fn create_pipeline_with_a_gold_input_and_target_stores_serving(pool: PgPool) {
        let (state, _dagster) = state_with_pg(&pool).await;
        let user: Uuid =
            sqlx::query_scalar("SELECT id FROM app_user WHERE email = 'fajar@meridian.example'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let tenant: Uuid =
            sqlx::query_scalar("SELECT tenant_id FROM app_user_tenant WHERE user_id = $1 LIMIT 1")
                .bind(user)
                .fetch_one(&pool)
                .await
                .unwrap();
        let principal = Principal {
            id: PrincipalId::User(user),
            tenant_ids: vec![tenant],
            display_name: "Platform Admin".to_owned(),
            permissions: PermissionSet::parse("*:*"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        };

        let mut args = Map::new();
        args.insert("name".to_owned(), json!("tool-gold-target"));
        args.insert(
            "inputs".to_owned(),
            json!([{ "name": "mart", "zone": "gold", "table": "mart_source" }]),
        );
        args.insert(
            "steps".to_owned(),
            json!([{ "name": "projected", "kind": "sql", "sql": "SELECT * FROM mart" }]),
        );
        args.insert("targetZone".to_owned(), json!("gold"));
        args.insert("targetTable".to_owned(), json!("tool_gold_out"));

        let created = create_pipeline(&state, Some(&principal), &args).await;
        assert_eq!(created["target"], "serving.tool_gold_out", "{created}");
        let id = created["id"].as_str().expect("the created pipeline's id");
        let stored = lakehouse_store::pipelines::get_pipeline(&pool, id)
            .await
            .expect("get_pipeline")
            .expect("the pipeline exists");
        assert_eq!(stored.target, "serving.tool_gold_out");
        let definition = lakehouse_store::pipelines::get_definition(&pool, id)
            .await
            .expect("get_definition")
            .expect("the definition exists");
        assert_eq!(definition.inputs[0].zone, "serving");
        assert_eq!(definition.target_zone, "serving");
    }

    /// BLD-16 / J8: the assistant's `create_pipeline` takes a `join` and an
    /// `aggregate` form step, and the created definition keeps them — the
    /// tool calls the CREATE route, so the whole save-time check (D2–D6,
    /// D9, and the new kinds' own rules) applies with no second copy.
    #[sqlx::test(migrations = "../../migrations")]
    async fn create_pipeline_accepts_join_and_aggregate_form_steps(pool: PgPool) {
        let (state, _dagster) = state_with_pg(&pool).await;
        // A seeded Platform Admin: a real `app_user` (the `run_as` key) whose
        // role is the `*:*` the save-time gate needs.
        let user: Uuid =
            sqlx::query_scalar("SELECT id FROM app_user WHERE email = 'fajar@meridian.example'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let tenant: Uuid =
            sqlx::query_scalar("SELECT tenant_id FROM app_user_tenant WHERE user_id = $1 LIMIT 1")
                .bind(user)
                .fetch_one(&pool)
                .await
                .unwrap();
        let principal = Principal {
            id: PrincipalId::User(user),
            tenant_ids: vec![tenant],
            display_name: "Platform Admin".to_owned(),
            permissions: PermissionSet::parse("*:*"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        };

        let mut args = Map::new();
        args.insert("name".to_owned(), json!("tool-form-steps"));
        args.insert(
            "inputs".to_owned(),
            json!([
                { "name": "orders", "zone": "silver", "table": "orders" },
                { "name": "customers", "zone": "silver", "table": "customers" },
            ]),
        );
        args.insert(
            "steps".to_owned(),
            json!([
                { "name": "joined", "kind": "join",
                  "left": "orders", "right": "customers", "joinType": "left",
                  "on": [ { "left": "customer_id", "right": "id" } ],
                  "columns": [
                      { "side": "left", "column": "order_id" },
                      { "side": "left", "column": "amount" },
                      { "side": "right", "column": "country" } ] },
                { "name": "by_country", "kind": "aggregate", "reads": "joined",
                  "groupBy": ["country"],
                  "measures": [ { "function": "sum", "column": "amount", "name": "revenue" } ],
                  "havingMatch": "all",
                  "having": [ { "column": "revenue", "operator": ">", "value": "1000" } ] },
            ]),
        );
        args.insert("targetZone".to_owned(), json!("silver"));
        args.insert("targetTable".to_owned(), json!("tool_form_out"));

        let created = create_pipeline(&state, Some(&principal), &args).await;
        assert_eq!(created["name"], "tool-form-steps", "{created}");
        assert_eq!(created["status"], "draft", "{created}");
        let id = created["id"].as_str().expect("the created pipeline's id");
        let definition = lakehouse_store::pipelines::get_definition(&pool, id)
            .await
            .expect("get_definition")
            .expect("the pipeline exists");
        assert_eq!(
            serde_json::to_value(&definition.steps).expect("serializes"),
            json!([
                { "kind": "join", "name": "joined",
                  "left": "orders", "right": "customers", "joinType": "left",
                  "on": [ { "left": "customer_id", "right": "id" } ],
                  "columns": [
                      { "side": "left", "column": "order_id" },
                      { "side": "left", "column": "amount" },
                      { "side": "right", "column": "country" } ] },
                { "kind": "aggregate", "name": "by_country", "reads": "joined",
                  "groupBy": ["country"],
                  "measures": [ { "function": "sum", "column": "amount", "name": "revenue" } ],
                  "havingMatch": "all",
                  "having": [ { "column": "revenue", "operator": ">", "value": "1000" } ] },
            ]),
            "the form steps round-tripped through the create route"
        );
    }

    /// BLD-16 / J8: a form step the compiler refuses comes back as an error
    /// naming the FIELD at fault (D7), so the model can name it in its reply
    /// instead of guessing.
    #[sqlx::test(migrations = "../../migrations")]
    async fn create_pipeline_refuses_a_form_step_with_the_field_named(pool: PgPool) {
        let (state, _dagster) = state_with_pg(&pool).await;
        let user: Uuid =
            sqlx::query_scalar("SELECT id FROM app_user WHERE email = 'fajar@meridian.example'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let tenant: Uuid =
            sqlx::query_scalar("SELECT tenant_id FROM app_user_tenant WHERE user_id = $1 LIMIT 1")
                .bind(user)
                .fetch_one(&pool)
                .await
                .unwrap();
        let principal = Principal {
            id: PrincipalId::User(user),
            tenant_ids: vec![tenant],
            display_name: "Platform Admin".to_owned(),
            permissions: PermissionSet::parse("*:*"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        };

        let mut args = Map::new();
        args.insert("name".to_owned(), json!("tool-form-refused"));
        args.insert(
            "inputs".to_owned(),
            json!([{ "name": "orders", "zone": "silver", "table": "orders" }]),
        );
        args.insert(
            "steps".to_owned(),
            json!([
                { "name": "projected", "kind": "sql", "sql": "SELECT * FROM orders" },
                { "name": "totaled", "kind": "aggregate", "reads": "projected",
                  "measures": [ { "function": "median", "column": "amount", "name": "middle" } ] },
            ]),
        );
        args.insert("targetZone".to_owned(), json!("silver"));
        args.insert("targetTable".to_owned(), json!("tool_form_refused_out"));

        let created = create_pipeline(&state, Some(&principal), &args).await;
        let message = created["error"].as_str().expect("a refusal");
        assert!(
            message.starts_with("steps[1].measures[0]: "),
            "the refusal must name the field at fault: {message}"
        );
    }

    /// AI-50 QA r2: a pipeline passed by id gets its name on the confirmation
    /// card, scoped to the caller's tenant reach (another tenant sees nothing).
    #[sqlx::test(migrations = "../../migrations")]
    async fn confirmation_card_names_the_pipeline_by_its_name_for_an_id(pool: PgPool) {
        let (state, _dagster) = state_with_pg(&pool).await;
        let tenant = seed_tenant(&pool).await;
        let created = lakehouse_store::pipelines::create_pipeline(
            &pool,
            &lakehouse_store::pipelines::CreatePipelineInput {
                published: Vec::new(),
                on_column_change: "replace".to_owned(),
                incremental_strategy: "append".to_owned(),
                partition_granularity: "day".to_owned(),
                lookback_hours: 0,
                inputs: Vec::new(),
                steps: Vec::new(),
                name: "qa-ai50-pipeline".to_owned(),
                kind: "batch".to_owned(),
                source_zone: "bronze".to_owned(),
                source_table: "raw".to_owned(),
                incremental_column: None,
                transforms: Vec::new(),
                fbic_enabled: false,
                target_zone: "silver".to_owned(),
                target_table: "qa_ai50_out".to_owned(),
                schedule: "manual".to_owned(),
                owner: None,
                description: None,
                max_retries: None,
                tenant_id: Some(tenant),
                depends_on: Vec::new(),
                connector_id: None,
                id: None,
                target_lag: None,
                run_as: None,
            },
            None,
        )
        .await
        .expect("create the pipeline");
        let principal = Principal {
            id: PrincipalId::User(Uuid::new_v4()),
            tenant_ids: vec![tenant],
            display_name: "Owner".to_owned(),
            permissions: PermissionSet::parse("pipeline:write"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        };
        let mut args = Map::new();
        args.insert("pipeline".to_owned(), json!(created.id));
        args.insert("targetLag".to_owned(), Value::Null);
        assert_eq!(
            crate::routes::ai::target_lag_pipeline_display(&state, Some(&principal), &args).await,
            Some("qa-ai50-pipeline".to_owned())
        );
        let refusal = crate::routes::ai::gate::decide_by_name(
            true,
            Some(&principal.permissions),
            "set_pipeline_target_lag",
            &args,
            None,
            None,
            None,
        )
        .expect("a needs_confirmation card");
        let (card, outcome, _, _) = crate::routes::ai::confirm_outcome(
            &state,
            Some(&principal),
            "set_pipeline_target_lag",
            &args,
            refusal,
        )
        .await;
        assert_eq!(outcome, "needs_confirmation");
        assert_eq!(
            card["summary"],
            json!(
                "Clears the target lag of pipeline qa-ai50-pipeline; it runs only on its schedule and triggers."
            ),
            "{card}"
        );
        assert!(
            !card["summary"]
                .as_str()
                .unwrap_or_default()
                .contains(&created.id),
            "the internal id must not be shown: {card}"
        );

        let other_tenant = seed_tenant(&pool).await;
        let outsider = Principal {
            tenant_ids: vec![other_tenant],
            ..principal
        };
        assert_eq!(
            crate::routes::ai::target_lag_pipeline_display(&state, Some(&outsider), &args).await,
            None,
            "another tenant never learns the name"
        );
    }

    /// BLD-2 review R1 BLOCKER 1: the assistant tool refuses cross-tenant pipelines
    /// by id and by name, returning 404 and leaving state untouched.
    #[sqlx::test(migrations = "../../migrations")]
    async fn set_pipeline_target_lag_refuses_cross_tenant_by_id_and_by_name(pool: PgPool) {
        // No request headers reach a tool call, so the state is built from
        // the test pool alone; the Dagster mock is here because a
        // successful write would reload the orchestrator, and this test
        // asserts nothing was written.
        let (state, _dagster) = state_with_pg(&pool).await;
        // `pipeline_definition.tenant_id` references `tenant (id)`, so both
        // sides of the attempt are real rows rather than bare UUIDs.
        let tenant_a = seed_tenant(&pool).await;
        let tenant_b = seed_tenant(&pool).await;

        // Seed tenant B's pipeline
        let created = lakehouse_store::pipelines::create_pipeline(
            &pool,
            &lakehouse_store::pipelines::CreatePipelineInput {
                published: Vec::new(),
                on_column_change: "replace".to_owned(),
                incremental_strategy: "append".to_owned(),
                partition_granularity: "day".to_owned(),
                lookback_hours: 0,
                inputs: Vec::new(),
                steps: Vec::new(),
                name: "b-pipeline".to_owned(),
                kind: "batch".to_owned(),
                source_zone: "bronze".to_owned(),
                source_table: "raw".to_owned(),
                incremental_column: None,
                transforms: Vec::new(),
                fbic_enabled: false,
                target_zone: "silver".to_owned(),
                target_table: "b_target".to_owned(),
                schedule: "manual".to_owned(),
                owner: None,
                description: None,
                max_retries: None,
                tenant_id: Some(tenant_b),
                depends_on: Vec::new(),
                connector_id: None,
                id: None,
                target_lag: None,
                run_as: None,
            },
            None,
        )
        .await
        .expect("create pipeline for tenant B");

        // Tenant A principal: `pipeline:write` in tenant A only. The scope
        // check a tool call gets is `resolve_caller_scope` with no
        // `X-Tenant`, which resolves to the principal's first tenant.
        let principal_a = Principal {
            id: PrincipalId::User(Uuid::new_v4()),
            tenant_ids: vec![tenant_a],
            display_name: "User A".to_owned(),
            permissions: PermissionSet::parse("pipeline:read,pipeline:write"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        };

        // 1. Try to set by tenant B's id
        let mut args_by_id = Map::new();
        args_by_id.insert("pipeline".to_owned(), json!(created.id));
        args_by_id.insert(
            "targetLag".to_owned(),
            json!({ "kind": "lag", "minutes": 10 }),
        );
        let res_id = set_pipeline_target_lag(&state, Some(&principal_a), &args_by_id).await;
        assert_eq!(
            res_id["error"],
            json!(format!("Pipeline {} not found", created.id)),
            "cross-tenant id must return not found"
        );

        // 2. Try to set by tenant B's name
        let mut args_by_name = Map::new();
        args_by_name.insert("pipeline".to_owned(), json!("b-pipeline"));
        args_by_name.insert(
            "targetLag".to_owned(),
            json!({ "kind": "lag", "minutes": 10 }),
        );
        let res_name = set_pipeline_target_lag(&state, Some(&principal_a), &args_by_name).await;
        assert_eq!(
            res_name["error"],
            json!("Pipeline b-pipeline not found"),
            "cross-tenant name must return not found"
        );

        // Verify tenant B's pipeline lag was not changed
        let stored = lakehouse_store::pipelines::get_pipeline(&pool, &created.id)
            .await
            .expect("read")
            .expect("exists");
        assert_eq!(
            stored.target_lag, None,
            "pipeline target lag must remain untouched"
        );
    }

    /// QA AI-50 retest: the model sends `targetLag: {}` to clear a target lag;
    /// the tool treats that as None (like JSON null) and clears it. Omitted
    /// targetLag and invalid non-empty kinds stay refused (covered above).
    #[sqlx::test(migrations = "../../migrations")]
    async fn set_pipeline_target_lag_clears_when_target_lag_is_empty_object(pool: PgPool) {
        let (state, _dagster) = state_with_pg(&pool).await;
        let tenant = seed_tenant(&pool).await;
        let principal = Principal {
            id: PrincipalId::User(Uuid::new_v4()),
            tenant_ids: vec![tenant],
            display_name: "Pipeline writer".to_owned(),
            permissions: PermissionSet::parse("pipeline:read,pipeline:write"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        };
        let created = lakehouse_store::pipelines::create_pipeline(
            &pool,
            &lakehouse_store::pipelines::CreatePipelineInput {
                published: Vec::new(),
                on_column_change: "replace".to_owned(),
                incremental_strategy: "append".to_owned(),
                partition_granularity: "day".to_owned(),
                lookback_hours: 0,
                inputs: Vec::new(),
                steps: Vec::new(),
                name: "qa-ai50-pipeline".to_owned(),
                kind: "batch".to_owned(),
                source_zone: "bronze".to_owned(),
                source_table: "raw".to_owned(),
                incremental_column: None,
                transforms: Vec::new(),
                fbic_enabled: false,
                target_zone: "silver".to_owned(),
                target_table: "qa_ai50_out".to_owned(),
                schedule: "manual".to_owned(),
                owner: None,
                description: None,
                max_retries: None,
                tenant_id: Some(tenant),
                depends_on: Vec::new(),
                connector_id: None,
                id: None,
                target_lag: Some(lakehouse_store::pipelines::TargetLag::Lag { minutes: 10 }),
                run_as: None,
            },
            None,
        )
        .await
        .expect("create pipeline with a target lag");

        let mut args = Map::new();
        args.insert("pipeline".to_owned(), json!(created.id));
        args.insert("targetLag".to_owned(), json!({}));
        let res = set_pipeline_target_lag(&state, Some(&principal), &args).await;
        assert_eq!(res["targetLag"], Value::Null, "{res}");
        assert_eq!(res["name"], "qa-ai50-pipeline", "{res}");

        let stored = lakehouse_store::pipelines::get_pipeline(&pool, &created.id)
            .await
            .expect("read")
            .expect("exists");
        assert_eq!(stored.target_lag, None, "the target lag is cleared");
    }
}
