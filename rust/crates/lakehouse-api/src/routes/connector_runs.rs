//! Connector operations (`SRC-11`): the run history and run log a person
//! reads, the Resume button, and the reports the orchestrator posts to fill
//! the record.
//!
//! # The two audiences
//!
//! A person with `connector:manage` on a connector of their own tenant
//! (decision D8; the tenant gate is the route layer, as for the other
//! per-connector routes):
//!
//! - `GET /api/connectors/{id}/runs` -- the last 50 runs (D7);
//! - `GET /api/connectors/{id}/runs/{runId}/log` -- one run with its
//!   attempts and log lines; `?format=text` is the same lines as a download
//!   (D5);
//! - `POST /api/connectors/{id}/resume` -- lifts an auto-disable pause (D4).
//!
//! The orchestrator, on its `ingest:read` service identity (the same one
//! `routes::schema_changes` talks to), reports what happened:
//!
//! - `POST /api/connectors/{id}/run-reports` -- a run started;
//! - `POST /api/connectors/{id}/run-reports/{runId}/attempts` -- one attempt
//!   at one table ended;
//! - `POST /api/connectors/{id}/run-reports/{runId}/log` -- a line of the
//!   closed `LogEvent` list;
//! - `POST /api/connectors/{id}/run-reports/{runId}/end` -- the run ended.
//!
//! Those four sit OUTSIDE the tenant gate, for the reason
//! `routes::schema_changes` gives: a service identity belongs to no tenant.
//! `ingest:read` is also held by a user (the seeded Data Engineer), so each
//! handler adds the `schema_changes::require_orchestrator` check: a service
//! identity or an unrestricted administrator only.
//!
//! # Principle 4
//!
//! The report bodies take no free text about a failure. An attempt names its
//! failure with one of the fixed `ErrorClass` words, an unknown word is
//! refused, and a body with any other field is refused
//! (`deny_unknown_fields`); the log lines are rendered by
//! `lakehouse_store::connector_run` from those words, a table name and
//! numbers. So neither the log, the history nor the download can hold a
//! driver's, a source's or the orchestrator's error text, whatever the
//! orchestrator sends.

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use lakehouse_auth::Principal;
use lakehouse_core::ApiError;
use lakehouse_store::PgPool;
use lakehouse_store::connector_run::{
    self, AttemptReport, EndReason, ErrorClass, LogEvent, RUN_HISTORY_LIMIT, RunStatus, RunSummary,
    RunTrigger,
};
use lakehouse_store::connectors::{self, ResumeOutcome};
use lakehouse_store::ingest_spec::Dial;
use serde::{Deserialize, Serialize};
use serde_json::json;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::load_alerts::{FinalStatus, close_run_record};
use super::schema_changes::{check_name, require_orchestrator};
use crate::audit_coverage;
use crate::error::ApiResult;
use crate::json::ApiJson;
use crate::routes::connectors::{
    connector_audit_event, parse_body, pool, refuse_disabled_connector_type,
};
use crate::state::AppState;

/// The longest run id accepted; the orchestrator's (`Dagster`) are 36 characters.
const MAX_RUN_ID_LEN: usize = 128;
/// The longest table (source object) name accepted.
const MAX_TABLE_LEN: usize = 256;
/// The most attempts one table can report in a run; the policy allows 4.
const MAX_ATTEMPT: i32 = 50;
/// The longest wait before a next attempt accepted: one day.
const MAX_WAIT_SECONDS: i32 = 86_400;

/// Shown when Resume finds nothing paused.
const NOT_PAUSED: &str = "This connector is not paused.";
/// Shown when Resume finds a pause that repeated failures did not set.
const PAUSED_FOR_ANOTHER_REASON: &str = "This connector is not paused because of repeated \
     failures. If a schema change is waiting, approve it under Schema changes to resume it.";

/// The most records one read of the run list asks the orchestrator about
/// (`SRC-43` D16). A list with no `running` record asks nothing; the rest
/// wait for a later read, so a page that polls every three seconds does not
/// turn one stuck record into an unbounded list of questions.
const RECONCILE_PER_READ: usize = 10;

// ── The person's routes ────────────────────────────────────────────────────

/// `GET /api/connectors/{id}/runs`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunsResponse {
    /// The connector's newest runs, newest first, at most 50.
    runs: Vec<RunSummary>,
    /// How long a run of this connector may run, in seconds, before the API
    /// stops holding the connector for it (`INGEST_RUN_MAX_RUNTIME_SECONDS`,
    /// `SRC-39`, QA `TC-1702`; `review round 1, R8`). The console shows a run
    /// whose record still says `running` as going until this limit, and it
    /// must not keep its own copy of the number: raising the setting would
    /// otherwise bring the QA symptom back (the page would offer "Run now"
    /// while the API still answers 409).
    max_runtime_seconds: u32,
}

/// `GET /api/connectors/{id}/runs` -- the connector's last 50 runs with
/// status, trigger, rows, duration and attempts (`SRC-11` decision D7), and
/// the run limit the API judges them by.
/// Exact for any number of connectors: the rows are the product's own, keyed
/// by connector, not a search of a shared run list.
///
/// Before it answers, it closes a record whose run has ended in the
/// orchestrator but whose end was never recorded (`SRC-43`), and reads the
/// list once more so the answer shows the closed record. The read repeats, so
/// whatever went wrong the first time is tried again.
///
/// # Errors
///
/// 404 for another tenant's or an unknown connector (the route layer), 503/500
/// as the store reports.
pub async fn list(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<ApiJson<RunsResponse>> {
    let pool = pool(&state)?;
    let runs = connector_run::list_runs(pool, &id, RUN_HISTORY_LIMIT).await?;
    let runs = if close_ended_runs(&state, pool, &id, &runs).await {
        connector_run::list_runs(pool, &id, RUN_HISTORY_LIMIT)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(%err, connector_id = %id, "the run list could not be read again after a record was closed");
                runs
            })
    } else {
        runs
    };
    Ok(ApiJson(RunsResponse {
        runs,
        max_runtime_seconds: state.config.ingest_run_max_runtime_seconds,
    }))
}

/// Close a record whose run has ended in the orchestrator but whose end was
/// never recorded (`SRC-43` (#485 review, round 2 (R2))): the "Run now" route
/// cancels an overdue run and then closes its record, and a store failure
/// between the two leaves the record `running` for good, because a cancelled
/// run is not an active run to anything else.
///
/// What is closed: a record that says `running` and whose run the
/// orchestrator ended as `SUCCESS`, `FAILURE` or `CANCELED` — by
/// [`close_run_record`], the same mapping the sensor's report uses. What is
/// left alone: a run that is still going or being cancelled, a word this build
/// does not know, and a run the orchestrator no longer knows (the record keeps
/// saying `running`; nothing is guessed). What a failure does: one warning and
/// the loop stops, so a dead orchestrator or a failing store costs one call per
/// read and the list is returned as it was read. What it never does: insert a
/// record, count a run, deliver an alert, cancel or launch a run, or write an
/// audit entry — counting and alerting stay with the sensor's report.
///
/// Returns whether it closed anything.
async fn close_ended_runs(
    state: &AppState,
    pool: &PgPool,
    connector_id: &str,
    runs: &[RunSummary],
) -> bool {
    let mut closed = false;
    let mut asked = 0;
    for run in runs {
        if run.status != RunStatus::Running.as_str() {
            continue;
        }
        if asked == RECONCILE_PER_READ {
            break;
        }
        asked += 1;
        let answer = tokio::time::timeout(
            super::uploads::SETTLE_CALL_TIMEOUT,
            state.dagster.pipeline_run_status(&run.run_id),
        )
        .await;
        match answer {
            Ok(Ok(Some(info))) => {
                let Some(ended) = FinalStatus::of(&info.status) else {
                    continue;
                };
                match close_run_record(state, pool, connector_id, &run.run_id, ended, &info).await {
                    Ok(()) => closed = true,
                    Err(err) => {
                        tracing::warn!(
                            %err,
                            connector_id = %connector_id,
                            run_id = %run.run_id,
                            "a run record that ended could not be closed"
                        );
                        break;
                    }
                }
            }
            Ok(Ok(None)) => {
                tracing::debug!(
                    connector_id = %connector_id,
                    run_id = %run.run_id,
                    "the orchestrator does not know a run whose record says running"
                );
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    %err,
                    connector_id = %connector_id,
                    run_id = %run.run_id,
                    "the orchestrator could not be asked about a run"
                );
                break;
            }
            Err(_elapsed) => {
                tracing::warn!(
                    connector_id = %connector_id,
                    run_id = %run.run_id,
                    "the orchestrator did not answer about a run in time"
                );
                break;
            }
        }
    }
    closed
}

/// The `?format=` of the log route.
#[derive(Debug, Deserialize)]
pub struct LogQuery {
    /// `json` (the default) or `text`.
    format: Option<String>,
}

/// A run id as part of a file name: letters, digits, `-`, `_` and `.` only.
fn file_stem(run_id: &str) -> String {
    run_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// `GET /api/connectors/{id}/runs/{runId}/log` -- one run with its attempts
/// and log lines (`SRC-11` decision D5). `?format=text` answers the same
/// lines as a `text/plain` attachment.
///
/// Lines and attempts older than 30 days are gone (the daily job); the run
/// itself stays, so an old run answers with empty `attempts` and `lines`.
///
/// # Errors
///
/// 404 for an unknown run, a run of another connector, or another tenant's or
/// unknown connector (the route layer); 400 for a `format` other than `json`
/// or `text`; 503/500 as the store reports.
pub async fn log(
    State(state): State<AppState>,
    Path((id, run_id)): Path<(String, String)>,
    Query(query): Query<LogQuery>,
) -> ApiResult<Response> {
    let as_text = match query.format.as_deref() {
        None | Some("json") => false,
        Some("text") => true,
        Some(_) => {
            return Err(ApiError::BadRequest("format is json or text".to_owned()).into());
        }
    };
    let log = connector_run::get_run_log(pool(&state)?, &id, &run_id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Run {run_id} not found")))?;
    if !as_text {
        return Ok(ApiJson(log).into_response());
    }
    // Bypasses the `ApiJson` choke point on purpose: the body is a text file
    // for download, not a JSON value (the same reason `routes::query`'s
    // download does). Its lines are the ones `log` holds, rendered by the
    // store from fixed words, so there is no source text to leak.
    let mut response = log.to_text().into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    if let Ok(value) = HeaderValue::from_str(&format!(
        "attachment; filename=\"run-{}.log\"",
        file_stem(&run_id)
    )) {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }
    Ok(response)
}

/// The answer to `POST /api/connectors/{id}/resume`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeResponse {
    /// Always `true`; any other outcome is a 409.
    resumed: bool,
}

/// `POST /api/connectors/{id}/resume` -- lift the pause an auto-disable set
/// and give the connector its full number of tries again (`SRC-11` decision
/// D4). Only that pause: a schema-change pause is lifted by approving the
/// change, and answers 409 here. Written to the audit trail.
///
/// # Errors
///
/// 409 with a fixed text when the connector is not paused or is paused for
/// another reason; 404 for another tenant's or an unknown connector; 503/500
/// as the store reports.
pub async fn resume(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> ApiResult<ApiJson<ResumeResponse>> {
    let pool = pool(&state)?;
    let stored = connectors::get_connector_dial_info(pool, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Connector {id} not found")))?;
    // `ADM-5 Opus review fix (S5)`: a connector of a switched-off type cannot
    // be resumed, so no worker or row is touched for it.
    refuse_disabled_connector_type(&state, &stored.kind)?;
    // `SRC-4` decision S2-e: the worker's connector is resumed BEFORE the row
    // is, so a worker that cannot be reached leaves the connector paused (and
    // this call repeatable) instead of resumed here and stopped there. Only a
    // pause this route would lift is acted on.
    if stored.adapter.as_deref() == Some("cdc") {
        let detail = connectors::get_connector(pool, &id).await?;
        let liftable = detail
            .and_then(|d| d.connector.paused_reason)
            .is_some_and(|r| {
                connectors::is_auto_disable_pause_reason(&r)
                    || connectors::is_person_pause_reason(&r)
            });
        if liftable {
            crate::cdc_lifecycle::resume_in_connect(&state, &id).await?;
        }
    }
    match connectors::resume_connector(pool, &id).await? {
        ResumeOutcome::Resumed => {}
        ResumeOutcome::NotPaused => {
            return Err(ApiError::Conflict(NOT_PAUSED.to_owned()).into());
        }
        ResumeOutcome::PausedForAnotherReason => {
            return Err(ApiError::Conflict(PAUSED_FOR_ANOTHER_REASON.to_owned()).into());
        }
    }
    let event = connector_audit_event(
        &principal,
        "connector.resume",
        &id,
        json!({ "pausedBy": "auto_disable" }),
        "executed",
    );
    audit_coverage::record_best_effort(&state, event).await;
    Ok(ApiJson(ResumeResponse { resumed: true }))
}

/// Shown when Pause finds the connector paused already.
const ALREADY_PAUSED: &str = "This connector is already paused.";

/// The answer to `POST /api/connectors/{id}/pause`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PauseResponse {
    /// Always `true`; any other outcome is a 409.
    paused: bool,
}

/// `POST /api/connectors/{id}/pause` -- pause a connector until a person
/// resumes it (`SRC-4` decision S2-e). The row gets the fixed reason
/// [`connectors::PERSON_PAUSE_REASON`]; a change-capture connector is paused in
/// `Kafka Connect` too, and the row is put back as it was if the worker cannot
/// be paused. Written to the audit trail.
///
/// # Errors
///
/// 409 with a fixed text when the connector is paused already; 404 for another
/// tenant's or an unknown connector; 503 when `Kafka Connect` cannot be
/// reached; 503/500 as the store reports.
pub async fn pause(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> ApiResult<ApiJson<PauseResponse>> {
    let pool = pool(&state)?;
    let capture = crate::cdc_lifecycle::is_change_capture(&state, &id).await?;
    match connectors::pause_connector(pool, &id).await? {
        connectors::PauseOutcome::Paused => {}
        connectors::PauseOutcome::AlreadyPaused => {
            return Err(ApiError::Conflict(ALREADY_PAUSED.to_owned()).into());
        }
    }
    if capture && let Err(err) = crate::cdc_lifecycle::pause_in_connect(&state, &id).await {
        // Put the row back: a pause only the registry knows about would stop
        // the loads and leave the worker reading.
        if let Err(rollback) = connectors::resume_connector(pool, &id).await {
            tracing::error!(%rollback, connector_id = %id, "could not undo a pause the worker refused");
        }
        return Err(err.into());
    }
    let event = connector_audit_event(&principal, "connector.pause", &id, json!({}), "executed");
    audit_coverage::record_best_effort(&state, event).await;
    Ok(ApiJson(PauseResponse { paused: true }))
}

/// The answer to `POST /api/connectors/{id}/change-capture/restart`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestartCaptureResponse {
    /// Always `true`: `Kafka Connect` accepted the request. Whether the capture
    /// then runs is what the state read says.
    restarted: bool,
}

/// `POST /api/connectors/{id}/change-capture/restart` -- start the failed parts
/// of a change-capture connector again (`SRC-55`). Written to the audit trail.
///
/// # Errors
///
/// 404 for another tenant's or an unknown connector, or one `Kafka Connect`
/// does not hold; 409 for a connector that does not capture changes; 503 when
/// `Kafka Connect` is not configured, cannot be reached or does not answer in
/// time; 503/500 as the store reports.
pub async fn restart_capture(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> ApiResult<ApiJson<RestartCaptureResponse>> {
    let stored = connectors::get_connector_dial_info(pool(&state)?, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Connector {id} not found")))?;
    // `ADM-5 Opus review fix (S5)`: restarting capture is a mutation of the
    // connector, refused when its type is switched off.
    refuse_disabled_connector_type(&state, &stored.kind)?;
    if stored.adapter.as_deref() != Some("cdc") {
        return Err(ApiError::Conflict(NOT_CHANGE_CAPTURE.to_owned()).into());
    }
    crate::cdc_lifecycle::restart_capture(&state, &id).await?;
    let event = connector_audit_event(
        &principal,
        "connector.capture_restart",
        &id,
        json!({}),
        "executed",
    );
    audit_coverage::record_best_effort(&state, event).await;
    Ok(ApiJson(RestartCaptureResponse { restarted: true }))
}

/// The answer to `GET /api/connectors/{id}/change-capture`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeCaptureResponse {
    /// `false` when this deployment cannot capture changes or the connector is
    /// not a change-capture connector; `reason` then says why.
    supported: bool,
    /// Why not, in a fixed sentence; absent when supported.
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
    /// `running`, `paused`, `failed`, `starting`, `not_created` (the worker has
    /// no such connector yet) or `unreachable` (the worker could not be asked);
    /// absent when not supported. Never a fabricated `running`.
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<&'static str>,
    /// Each selected table's lag, the worst one, the lag limit and whether its
    /// alert is open (`SRC-4` slice 4); absent when not supported.
    #[serde(skip_serializing_if = "Option::is_none")]
    lag: Option<super::capture_lag::LagReadout>,
    /// RFC 3339 time since which the source has given no sign of life, while the
    /// capture says `running` (`SRC-53`). Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    silent_since: Option<String>,
    /// Setup checks a failed connector's trace explains (`SRC-4` Amendment 11, S11-d), or, when it
    /// explains nothing, the one `Capture failure` check (`SRC-68`). Absent when not failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    setup_checks: Option<Vec<connectors::SetupCheck>>,
}

/// Shown for a connector that does not capture changes.
pub(super) const NOT_CHANGE_CAPTURE: &str = "This connector does not capture changes.";

/// `GET /api/connectors/{id}/change-capture` -- the connector's state in
/// `Kafka Connect`, in the fixed words of [`ChangeCaptureResponse`]
/// (`SRC-4` decision S2-h; it replaces the `Debezium` properties panel).
///
/// # Errors
///
/// 404 for another tenant's or an unknown connector; 503/500 as the store
/// reports. A worker that cannot be reached is an answer (`unreachable`), not an
/// error.
pub async fn change_capture(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<ApiJson<ChangeCaptureResponse>> {
    use crate::cdc_lifecycle::CaptureState;
    if !crate::cdc_lifecycle::is_change_capture(&state, &id).await? {
        return Ok(ApiJson(ChangeCaptureResponse {
            supported: false,
            reason: Some(NOT_CHANGE_CAPTURE),
            state: None,
            lag: None,
            silent_since: None,
            setup_checks: None,
        }));
    }
    let found = crate::cdc_lifecycle::capture_state(&state, &id).await?;
    let state_word = match &found {
        CaptureState::NotConfigured => {
            return Ok(ApiJson(ChangeCaptureResponse {
                supported: false,
                reason: Some(crate::kafka_connect::NOT_CONFIGURED),
                state: None,
                lag: None,
                silent_since: None,
                setup_checks: None,
            }));
        }
        CaptureState::NotCreated => "not_created",
        CaptureState::Unreachable => "unreachable",
        CaptureState::State(found) => found.word(),
    };
    // Up to date needs the capture to be running, not only an empty topic
    // (`crate::capture_lag`).
    let running = matches!(
        found,
        CaptureState::State(crate::kafka_connect::ConnectState::Running)
    );
    let read =
        super::capture_lag::read_lag(&state, &id, running, OffsetDateTime::now_utc()).await?;
    // S11-d, widened by `SRC-52` (QA `LH-SRC-4-06`, 2026-11-27) from Oracle to every driver: a
    // failed connector says why, when its trace carries a message `Debezium` or the driver throws
    // for a source that is not set up or not reachable. The trace itself is never shown.
    let failed = matches!(
        found,
        CaptureState::State(crate::kafka_connect::ConnectState::Failed)
    );
    let setup_checks = if failed {
        let user = capture_user(&state, &id).await;
        let mut checks = crate::cdc_lifecycle::failure_trace(&state, &id)
            .await
            .map(|trace| crate::cdc_setup_check::trace_checks(&trace, user.as_deref()))
            .unwrap_or_default();
        // SRC-68: a failed capture always says something. When no fragment matched, or the
        // trace could not be read, the one fallback check names the connector (the API's own
        // name, not upstream text) and sends the person to Test and the Kafka Connect log.
        if checks.is_empty() {
            let name = lakehouse_store::cdc::connect_connector_name(&id)
                .unwrap_or_else(|_| format!("lakehouse-{id}"));
            checks.push(crate::cdc_setup_check::unexplained_failure(&name));
        }
        Some(checks)
    } else {
        None
    };
    Ok(ApiJson(ChangeCaptureResponse {
        supported: true,
        reason: None,
        state: Some(state_word),
        lag: Some(read.lag),
        silent_since: read
            .silent_since
            .and_then(|since| since.format(&Rfc3339).ok()),
        setup_checks,
    }))
}

/// The login of connector `id`'s change-capture dial, for the command of a check that names the
/// account. `None` when the dial cannot be read or has no such login (a `MongoDB` dial): the
/// checks are advice, and the state answer must not fail for them.
async fn capture_user(state: &AppState, id: &str) -> Option<String> {
    let pool = pool(state).ok()?;
    let info = connectors::get_connector_dial_info(pool, id).await.ok()??;
    let dial = Dial::parse(info.adapter.as_deref()?, &info.dial).ok()?;
    dial.as_cdc().map(|cdc| cdc.user.clone())
}

// ── The orchestrator's reports ─────────────────────────────────────────────

/// A time the orchestrator sends: RFC 3339, or now when it sent none.
fn report_time(field: &str, raw: Option<&str>) -> Result<OffsetDateTime, ApiError> {
    match raw {
        None => Ok(OffsetDateTime::now_utc()),
        Some(raw) => OffsetDateTime::parse(raw, &Rfc3339)
            .map_err(|_| ApiError::BadRequest(format!("{field} is not an RFC 3339 time"))),
    }
}

/// What every report answers: whether this call recorded something
/// (`false` for a repeat of a report already recorded).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedResponse {
    /// `true` when the report was new.
    recorded: bool,
}

/// Fail with 404 when the connector does not exist, so every report names the
/// same missing thing the same way.
async fn require_connector(state: &AppState, id: &str) -> Result<(), ApiError> {
    connectors::get_connector(pool(state)?, id)
        .await?
        .map(|_| ())
        .ok_or_else(|| ApiError::NotFound(format!("Connector {id} not found")))
}

/// The `StoreError::NotFound` of a report on an unknown run, said as such.
fn run_not_found(run_id: &str) -> impl Fn(lakehouse_store::StoreError) -> ApiError + '_ {
    move |err| match err {
        lakehouse_store::StoreError::NotFound => {
            ApiError::NotFound(format!("Run {run_id} not found for this connector"))
        }
        other => ApiError::from(other),
    }
}

/// The `POST .../run-reports` body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StartBody {
    /// The orchestrator's run id.
    run_id: String,
    /// What started the run.
    trigger: RunTrigger,
    /// The one source object a `refresh` or `clear` run is about (the run
    /// config's `object`); absent for every other run (`SRC-11` review 1
    /// BLOCKER 2: the run list names the table, `SRC-10` decision 5).
    #[serde(default)]
    table: Option<String>,
    /// When it started, RFC 3339; the time of this report when absent.
    #[serde(default)]
    started_at: Option<String>,
}

/// `POST /api/connectors/{id}/run-reports` -- a run started (`SRC-11`
/// decision D7). Repeating the report answers `recorded: false`.
///
/// # Errors
///
/// 403 for a caller that is neither the orchestrator's service identity nor
/// an unrestricted administrator; 400 for an invalid body; 404 for an unknown
/// connector; 409 when the run id already belongs to another connector;
/// 503/500 as the store reports.
pub async fn report_start(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<ApiJson<RecordedResponse>> {
    require_orchestrator(&principal)?;
    let req: StartBody = parse_body(&body)?;
    check_name("runId", &req.run_id, MAX_RUN_ID_LEN)?;
    // The same name check as the attempt report's `table` (`SRC-11` review 1
    // BLOCKER 2), and only for the two triggers that are about one table.
    if let Some(table) = &req.table {
        check_name("table", table, MAX_TABLE_LEN)?;
        if !matches!(req.trigger, RunTrigger::Refresh | RunTrigger::Clear) {
            return Err(
                ApiError::BadRequest("only a refresh or a clear names a table".to_owned()).into(),
            );
        }
    }
    let started_at = report_time("startedAt", req.started_at.as_deref())?;
    require_connector(&state, &id).await?;
    let recorded = connector_run::start_run(
        pool(&state)?,
        &id,
        &req.run_id,
        req.trigger,
        req.table.as_deref(),
        started_at,
    )
    .await?;
    Ok(ApiJson(RecordedResponse { recorded }))
}

/// The `POST .../run-reports/{runId}/attempts` body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttemptBody {
    /// The source object's name.
    table: String,
    /// The Bronze table the attempt loaded. Absent from an older
    /// orchestrator, which is stored as no target (`SRC-70`,
    /// `LH-SRC-10-51`): one object can load several Bronze tables, each its
    /// own attempt.
    #[serde(default)]
    target: Option<String>,
    /// 1 for the first attempt.
    attempt: i32,
    /// When the attempt started, RFC 3339.
    started_at: String,
    /// When it ended, RFC 3339.
    ended_at: String,
    /// Rows the attempt loaded; 0 when absent.
    #[serde(default)]
    rows_loaded: i64,
    /// Absent for a success; one of the fixed failure words otherwise.
    #[serde(default)]
    error_class: Option<ErrorClass>,
    /// Seconds before the next attempt, only for a failure that is retried.
    #[serde(default)]
    wait_seconds: Option<i32>,
}

/// `POST /api/connectors/{id}/run-reports/{runId}/attempts` -- one attempt at
/// one table ended (`SRC-11` decisions D1, D2, D5). The first report of a
/// `(run, table, target, attempt)` is stored and writes its log lines; a repeat
/// answers `recorded: false`.
///
/// # Errors
///
/// 403 as [`report_start`]; 400 for an invalid body (an unknown field, an
/// unknown `errorClass`, a time that is not RFC 3339, an attempt outside
/// 1..=50, a wait outside a day, an end before the start, a wait on a success);
/// 404 for an unknown connector or a run that is not this connector's;
/// 503/500 as the store reports.
pub async fn report_attempt(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path((id, run_id)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<ApiJson<RecordedResponse>> {
    require_orchestrator(&principal)?;
    let req: AttemptBody = parse_body(&body)?;
    check_name("table", &req.table, MAX_TABLE_LEN)?;
    // An absent or empty target is the old, target-less report (`SRC-70`); a
    // present one is checked like the table name.
    let target = req.target.as_deref().unwrap_or("");
    if !target.is_empty() {
        check_name("target", target, MAX_TABLE_LEN)?;
    }
    if !(1..=MAX_ATTEMPT).contains(&req.attempt) {
        return Err(ApiError::BadRequest(format!("attempt is 1 to {MAX_ATTEMPT}")).into());
    }
    if req.rows_loaded < 0 {
        return Err(ApiError::BadRequest("rowsLoaded must not be negative".to_owned()).into());
    }
    if req
        .wait_seconds
        .is_some_and(|w| !(0..=MAX_WAIT_SECONDS).contains(&w))
    {
        return Err(ApiError::BadRequest("waitSeconds is 0 to 86400".to_owned()).into());
    }
    if req.error_class.is_none() && req.wait_seconds.is_some() {
        return Err(ApiError::BadRequest("a success has no waitSeconds".to_owned()).into());
    }
    let started_at = report_time("startedAt", Some(req.started_at.as_str()))?;
    let ended_at = report_time("endedAt", Some(req.ended_at.as_str()))?;
    if ended_at < started_at {
        return Err(ApiError::BadRequest("endedAt is before startedAt".to_owned()).into());
    }
    require_connector(&state, &id).await?;
    let recorded = connector_run::record_attempt(
        pool(&state)?,
        &id,
        &run_id,
        &AttemptReport {
            table: &req.table,
            target,
            attempt: req.attempt,
            started_at,
            ended_at,
            rows: req.rows_loaded,
            error_class: req.error_class,
            wait_seconds: req.wait_seconds,
        },
    )
    .await
    .map_err(run_not_found(&run_id))?;
    Ok(ApiJson(RecordedResponse { recorded }))
}

/// The `POST .../run-reports/{runId}/log` body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LogBody {
    /// One of the closed list of events.
    event: LogEvent,
    /// The table, for the events about one.
    #[serde(default)]
    table: Option<String>,
    /// A count, for `columns_left_out`.
    #[serde(default)]
    count: Option<i32>,
    /// When it happened, RFC 3339; the time of this report when absent.
    #[serde(default)]
    at: Option<String>,
}

/// `POST /api/connectors/{id}/run-reports/{runId}/log` -- add one line of the
/// closed `LogEvent` list to the run's log (`SRC-11` decision D5). The text of
/// the line is the store's, from the event, the table and the count.
///
/// # Errors
///
/// 403 as [`report_start`]; 400 for an invalid body or an event missing the
/// table or count it needs; 404 for an unknown connector or a run that is not
/// this connector's; 503/500 as the store reports.
pub async fn report_log(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path((id, run_id)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<ApiJson<RecordedResponse>> {
    require_orchestrator(&principal)?;
    let req: LogBody = parse_body(&body)?;
    if let Some(table) = &req.table {
        check_name("table", table, MAX_TABLE_LEN)?;
    }
    if req.count.is_some_and(|n| n < 0) {
        return Err(ApiError::BadRequest("count must not be negative".to_owned()).into());
    }
    let at = report_time("at", req.at.as_deref())?;
    require_connector(&state, &id).await?;
    connector_run::add_log_line(
        pool(&state)?,
        &id,
        &run_id,
        req.event,
        req.table.as_deref(),
        req.count,
        at,
    )
    .await
    .map_err(|err| match err {
        lakehouse_store::StoreError::Validation(message) => ApiError::BadRequest(message),
        other => run_not_found(&run_id)(other),
    })?;
    Ok(ApiJson(RecordedResponse { recorded: true }))
}

/// The `POST .../run-reports/{runId}/end` body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EndBody {
    /// `succeeded`, `failed` or `paused`.
    status: RunStatus,
    /// Why, one of the fixed words.
    reason: EndReason,
    /// When it ended, RFC 3339; the time of this report when absent.
    #[serde(default)]
    ended_at: Option<String>,
}

/// `POST /api/connectors/{id}/run-reports/{runId}/end` -- the run ended
/// (`SRC-11` decisions D5, D7, D13: `paused` is a run that loaded nothing
/// because the connector is paused). The first end wins; a repeat, or an end
/// after the run sensor or a read of the run list already closed the run,
/// answers `recorded: false`.
///
/// # Errors
///
/// 403 as [`report_start`]; 400 for an invalid body, `status: running`, or
/// `reason: timed_out` (D11: that word has two writers, and this is not one);
/// 404 for an unknown connector or a run that is not this connector's;
/// 503/500 as the store reports.
pub async fn report_end(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path((id, run_id)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<ApiJson<RecordedResponse>> {
    require_orchestrator(&principal)?;
    let req: EndBody = parse_body(&body)?;
    if req.status == RunStatus::Running {
        return Err(ApiError::BadRequest("a run cannot end as running".to_owned()).into());
    }
    // D11: `timed_out` is written by `close_run_record` in `load_alerts` (the
    // sensor's failure report and the read of the run list) and by the run
    // route, and nowhere else — so this report, whose vocabulary stays the
    // four words of `SRC-11`, may not set it (`review round 1, R11`; `SRC-43`
    // added the run list). The orchestrator's own list (`END_REASONS`,
    // `dagster/dispar_orchestrate/run_reports.py`) does not know the word
    // either, so nothing sends it today.
    if req.reason == EndReason::TimedOut {
        return Err(ApiError::BadRequest(
            "a run's end report cannot end it as timed_out".to_owned(),
        )
        .into());
    }
    let ended_at = report_time("endedAt", req.ended_at.as_deref())?;
    require_connector(&state, &id).await?;
    let recorded = connector_run::end_run(
        pool(&state)?,
        &id,
        &run_id,
        req.status,
        req.reason,
        ended_at,
    )
    .await
    .map_err(run_not_found(&run_id))?;
    Ok(ApiJson(RecordedResponse { recorded }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;

    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use lakehouse_auth::{PermissionSet, PrincipalId};
    use lakehouse_store::connectors::{
        CreateConnectorInput, CredentialKind, CredentialSource, CredentialSpec,
    };
    use serde_json::Value;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;
    use crate::config::Config;

    /// A source's own error text, as the orchestrator might be tempted to
    /// forward. None of the routes may store or return it.
    const SOURCE_TEXT: &str = "password authentication failed for user \"app_reader\"";

    fn service() -> Principal {
        Principal {
            id: PrincipalId::Service(Uuid::from_u128(2)),
            tenant_ids: Vec::new(),
            display_name: "ingest-run-service".to_owned(),
            permissions: PermissionSet::parse("ingest:read"),
            provider: "service".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    /// A user holding `ingest:read` and `connector:manage`, a member of
    /// `tenants`.
    fn user(tenants: &[Uuid]) -> Principal {
        Principal {
            id: PrincipalId::User(Uuid::from_u128(1)),
            tenant_ids: tenants.to_vec(),
            display_name: "Rina Wijaya".to_owned(),
            permissions: PermissionSet::parse("ingest:read, connector:manage"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    struct Harness {
        state: AppState,
        tenant: Uuid,
    }

    /// Postgres only. The list route asks the orchestrator about a record still
    /// `running` (`SRC-43`); here it cannot be reached, so the list answers
    /// unchanged. No other route of this module touches the orchestrator or the
    /// rule store.
    async fn harness(pool: &sqlx::PgPool) -> Harness {
        harness_with(pool, &[]).await
    }

    /// [`harness`] with more settings, for the routes that need `Kafka Connect`.
    async fn harness_with(pool: &sqlx::PgPool, extra: &[(&str, &str)]) -> Harness {
        let options = pool.connect_options();
        let database_url = format!(
            "postgres://{}:postgres@{}:{}/{}",
            options.get_username(),
            options.get_host(),
            options.get_port(),
            options.get_database().expect("a named test database"),
        );
        let mut env = HashMap::new();
        env.insert("DATABASE_URL".to_owned(), database_url);
        // The dead address `tests/common/mod.rs` uses (`DEAD_UPSTREAM`, which a
        // unit test cannot see): the run list asks the orchestrator about a
        // record still `running`, and without this it would call whatever
        // listens on the default orchestrator address of the developer's
        // machine.
        env.insert("DAGSTER_URL".to_owned(), "http://127.0.0.1:1".to_owned());
        for (key, value) in extra {
            env.insert((*key).to_owned(), (*value).to_owned());
        }
        let state = AppState::new(Config::from_map(&env).expect("a valid test Config"));
        let tenant: Uuid = sqlx::query_scalar("SELECT id FROM tenant LIMIT 1")
            .fetch_one(pool)
            .await
            .expect("a seeded tenant");
        Harness { state, tenant }
    }

    async fn connector(h: &Harness, name: &str) -> String {
        let pool = h.state.pg.as_deref().expect("pool");
        let input = CreateConnectorInput {
            name: name.to_owned(),
            kind: "PostgreSQL".to_owned(),
            direction: "source".to_owned(),
            host: "db.example".to_owned(),
            credential: CredentialSpec {
                source: CredentialSource::Env,
                primary: CredentialKind::Password,
                secondary: None,
            },
            environment: "staging".to_owned(),
            tenant: "Meridian Group".to_owned(),
            residency: "in-region".to_owned(),
            capabilities: vec![],
            owner: None,
        };
        let id = connectors::create_connector(pool, &input)
            .await
            .expect("a connector")
            .0
            .id;
        sqlx::query("UPDATE connector SET tenant_id = $2 WHERE id = $1")
            .bind(&id)
            .bind(h.tenant)
            .execute(pool)
            .await
            .expect("tenant");
        id
    }

    /// One request through the real `/api/connectors` sub-router (tenant gate
    /// included, `auth_gate` not: `tests/route_auth.rs` covers the policy
    /// table) as `principal`; the body is returned as text.
    async fn send(
        h: &Harness,
        principal: &Principal,
        verb: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let app = crate::routes::connectors_routes::routes(&h.state)
            .layer(Extension(principal.clone()))
            .with_state(h.state.clone());
        let mut request = Request::builder().method(verb).uri(uri);
        let payload = match body {
            Some(value) => {
                request = request.header("content-type", "application/json");
                Body::from(serde_json::to_vec(&value).unwrap())
            }
            None => Body::empty(),
        };
        let response = app
            .oneshot(request.body(payload).unwrap())
            .await
            .expect("a response");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            headers,
            String::from_utf8_lossy(&bytes).into_owned(),
        )
    }

    async fn call(
        h: &Harness,
        principal: &Principal,
        verb: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let (status, _, text) = send(h, principal, verb, uri, body).await;
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    const T0: &str = "2026-10-14T10:00:00Z";
    const T1: &str = "2026-10-14T10:00:05Z";
    const T2: &str = "2026-10-14T10:01:10Z";
    const T3: &str = "2026-10-14T10:01:14Z";

    async fn report(h: &Harness, id: &str, path: &str, body: Value) -> (StatusCode, Value) {
        call(
            h,
            &service(),
            "POST",
            &format!("/api/connectors/{id}/run-reports{path}"),
            Some(body),
        )
        .await
    }

    /// `SRC-11` D5/D7: the orchestrator reports a run with a failed first
    /// attempt and a second that succeeds; the person sees the run in the
    /// history and its log (JSON and text), attempt by attempt, with the
    /// fixed words only.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_reported_run_is_listed_and_its_log_shows_each_attempt(pool: sqlx::PgPool) {
        let h = harness(&pool).await;
        let id = connector(&h, "runs one").await;
        let me = user(&[h.tenant]);

        let (status, answer) = report(
            &h,
            &id,
            "",
            json!({ "runId": "run-1", "trigger": "schedule", "startedAt": T0 }),
        )
        .await;
        assert_eq!(
            (status, &answer["recorded"]),
            (StatusCode::OK, &json!(true))
        );
        let (_, again) = report(&h, &id, "", json!({ "runId": "run-1", "trigger": "user" })).await;
        assert_eq!(again["recorded"], false, "a repeated start changes nothing");

        let (status, answer) = report(
            &h,
            &id,
            "/run-1/attempts",
            json!({
                "table": "public.orders", "attempt": 1, "startedAt": T0, "endedAt": T1,
                "errorClass": "unreachable", "waitSeconds": 60
            }),
        )
        .await;
        assert_eq!(
            (status, &answer["recorded"]),
            (StatusCode::OK, &json!(true))
        );
        let (status, _) = report(
            &h,
            &id,
            "/run-1/attempts",
            json!({
                "table": "public.orders", "attempt": 2, "startedAt": T2, "endedAt": T3,
                "rowsLoaded": 120
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = report(
            &h,
            &id,
            "/run-1/log",
            json!({ "event": "columns_left_out", "table": "public.orders", "count": 2 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = report(
            &h,
            &id,
            "/run-1/end",
            json!({ "status": "succeeded", "reason": "completed", "endedAt": T3 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, listed) =
            call(&h, &me, "GET", &format!("/api/connectors/{id}/runs"), None).await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        let run = &listed["runs"][0];
        assert_eq!(listed["runs"].as_array().unwrap().len(), 1);
        // `review round 1, R8`: the run limit travels with the list, so the
        // console shows a run as going for as long as the API holds it.
        assert_eq!(listed["maxRuntimeSeconds"], 21_600);
        assert_eq!(run["runId"], "run-1");
        assert_eq!(run["trigger"], "schedule");
        assert_eq!(run["status"], "succeeded");
        assert_eq!(run["rowsLoaded"], 120);
        assert_eq!(run["attempts"], 2);
        assert_eq!(run["durationSeconds"], 74);
        assert_eq!(run["endReason"], "completed");
        // `SRC-75` D2: always present, so the console can tell a held table.
        assert_eq!(run["heldTables"], 0);

        let uri = format!("/api/connectors/{id}/runs/run-1/log");
        let (status, log) = call(&h, &me, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{log}");
        assert_eq!(log["attempts"].as_array().unwrap().len(), 2);
        assert_eq!(log["attempts"][0]["errorClass"], "unreachable");
        assert_eq!(log["attempts"][0]["waitSeconds"], 60);
        assert_eq!(log["attempts"][1]["rowsLoaded"], 120);
        let events: Vec<&str> = log["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["event"].as_str().unwrap())
            .collect();
        assert_eq!(
            events,
            [
                "run_started",
                "attempt",
                "retry_wait",
                "attempt",
                "columns_left_out",
                "run_ended"
            ]
        );

        let (status, headers, text) =
            send(&h, &me, "GET", &format!("{uri}?format=text"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers["content-type"].to_str().unwrap(),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            headers["content-disposition"].to_str().unwrap(),
            "attachment; filename=\"run-run-1.log\""
        );
        // The download is the screen's lines, one per line, after a heading.
        assert_eq!(text.lines().count(), 1 + 6);
        for line in log["lines"].as_array().unwrap() {
            assert!(text.contains(line["text"].as_str().unwrap()));
        }
        assert!(text.contains("attempt 1: failed, the source could not be reached"));
        assert!(text.contains("2 columns left out"));

        let (status, _) = call(&h, &me, "GET", &format!("{uri}?format=xml"), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// `SRC-11` principle 4: a report cannot carry a source's error text. An
    /// unknown field and an unknown class are refused and nothing is stored;
    /// the log and the download hold none of it.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_report_cannot_put_a_sources_error_text_in_the_log(pool: sqlx::PgPool) {
        let h = harness(&pool).await;
        let id = connector(&h, "runs two").await;
        let me = user(&[h.tenant]);
        report(&h, &id, "", json!({ "runId": "run-1", "trigger": "user" })).await;

        for body in [
            json!({
                "table": "t", "attempt": 1, "startedAt": T0, "endedAt": T1,
                "errorClass": "unreachable", "message": SOURCE_TEXT
            }),
            json!({
                "table": "t", "attempt": 1, "startedAt": T0, "endedAt": T1,
                "errorClass": SOURCE_TEXT
            }),
        ] {
            let (status, answer) = report(&h, &id, "/run-1/attempts", body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
        }
        let (status, _) = report(
            &h,
            &id,
            "/run-1/log",
            json!({ "event": "note", "table": SOURCE_TEXT }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = report(
            &h,
            &id,
            "/run-1/attempts",
            json!({
                "table": "t", "attempt": 1, "startedAt": T0, "endedAt": T1,
                "errorClass": "sign_in_refused"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let uri = format!("/api/connectors/{id}/runs/run-1/log");
        let (_, json_log) = call(&h, &me, "GET", &uri, None).await;
        let (_, _, text) = send(&h, &me, "GET", &format!("{uri}?format=text"), None).await;
        assert!(!json_log.to_string().contains("password authentication"));
        assert!(!text.contains("password authentication"));
        assert!(text.contains("the source refused the sign-in"));
        assert_eq!(json_log["attempts"].as_array().unwrap().len(), 1);
    }

    /// Only the orchestrator's service identity (or an unrestricted
    /// administrator) files reports: a user holding `ingest:read` is
    /// refused, and so is a report for a connector that does not exist or a
    /// run of another connector.
    #[sqlx::test(migrations = "../../migrations")]
    async fn only_the_orchestrator_files_reports_and_a_run_belongs_to_one_connector(
        pool: sqlx::PgPool,
    ) {
        let h = harness(&pool).await;
        let one = connector(&h, "runs three").await;
        let two = connector(&h, "runs four").await;
        let body = json!({ "runId": "run-1", "trigger": "schedule" });

        let (status, _) = call(
            &h,
            &user(&[h.tenant]),
            "POST",
            &format!("/api/connectors/{one}/run-reports"),
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = report(&h, "conn-nope", "", body.clone()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        for bad in [
            json!({ "runId": "", "trigger": "schedule" }),
            json!({ "runId": "run-1", "trigger": "whenever" }),
            json!({ "runId": "run-1", "trigger": "schedule", "startedAt": "yesterday" }),
            json!({ "runId": "run-1", "trigger": "schedule", "extra": 1 }),
        ] {
            let (status, answer) = report(&h, &one, "", bad).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
        }

        assert_eq!(report(&h, &one, "", body.clone()).await.0, StatusCode::OK);
        // The same run id for another connector is a conflict; a report on the
        // run through the other connector is a 404.
        assert_eq!(report(&h, &two, "", body).await.0, StatusCode::CONFLICT);
        let (status, _) = report(
            &h,
            &two,
            "/run-1/end",
            json!({ "status": "failed", "reason": "table_failed" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = report(
            &h,
            &one,
            "/run-1/end",
            json!({ "status": "running", "reason": "other" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = report(
            &h,
            &one,
            "/run-1/attempts",
            json!({
                "table": "t", "attempt": 0, "startedAt": T0, "endedAt": T1
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = report(
            &h,
            &one,
            "/run-1/attempts",
            json!({
                "table": "t", "attempt": 1, "startedAt": T1, "endedAt": T0
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "an end before the start");
    }

    /// D11 (`review round 1, R11`): the orchestrator's end report may not end a
    /// run as `timed_out`. That word is written by `close_run_record` in
    /// `load_alerts` (the sensor's failure report and the read of the run list)
    /// and by the run route, and nowhere else (`SRC-43` added the run list), so
    /// this body is a 400 and the record is untouched.
    #[sqlx::test(migrations = "../../migrations")]
    async fn the_end_report_cannot_write_the_timed_out_reason(pool: sqlx::PgPool) {
        let h = harness(&pool).await;
        let id = connector(&h, "runs six").await;
        let me = user(&[h.tenant]);
        report(
            &h,
            &id,
            "",
            json!({ "runId": "run-1", "trigger": "schedule" }),
        )
        .await;

        let (status, answer) = report(
            &h,
            &id,
            "/run-1/end",
            json!({ "status": "succeeded", "reason": "timed_out" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");

        let (_, listed) = call(&h, &me, "GET", &format!("/api/connectors/{id}/runs"), None).await;
        assert_eq!(
            listed["runs"][0]["status"], "running",
            "the refused end wrote nothing: {listed}"
        );
        assert_eq!(listed["runs"][0]["endReason"], Value::Null);
    }

    /// D8: history, log and resume answer another tenant's user as an
    /// unknown connector (404), and a user of the tenant sees a run that does
    /// not exist as 404 too.
    #[sqlx::test(migrations = "../../migrations")]
    async fn another_tenants_user_gets_the_answer_an_unknown_connector_gets(pool: sqlx::PgPool) {
        let h = harness(&pool).await;
        let id = connector(&h, "runs five").await;
        report(&h, &id, "", json!({ "runId": "run-1", "trigger": "user" })).await;
        let stranger = user(&[Uuid::from_u128(99)]);
        let me = user(&[h.tenant]);

        for (verb, path) in [
            ("GET", format!("/api/connectors/{id}/runs")),
            ("GET", format!("/api/connectors/{id}/runs/run-1/log")),
            ("POST", format!("/api/connectors/{id}/resume")),
        ] {
            let (status, _) = call(&h, &stranger, verb, &path, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{verb} {path}");
        }
        let (status, _) = call(
            &h,
            &me,
            "GET",
            &format!("/api/connectors/{id}/runs/run-nope/log"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    async fn pause(pool: &sqlx::PgPool, id: &str, reason: &str) {
        sqlx::query(
            "UPDATE connector SET paused_reason = $2, paused_at = now(), failure_streak = 30 \
             WHERE id = $1",
        )
        .bind(id)
        .bind(reason)
        .execute(pool)
        .await
        .unwrap();
    }

    /// `SRC-11` D4: Resume lifts the auto-disable pause, sets the count to 0
    /// and is audited; with nothing paused, or a schema-change pause, it
    /// answers 409 with a fixed text and changes nothing.
    #[sqlx::test(migrations = "../../migrations")]
    async fn resume_lifts_only_the_auto_disable_pause_and_is_audited(pool: sqlx::PgPool) {
        let h = harness(&pool).await;
        let id = connector(&h, "runs six").await;
        let me = user(&[h.tenant]);
        let uri = format!("/api/connectors/{id}/resume");

        let (status, answer) = call(&h, &me, "POST", &uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(answer["error"], NOT_PAUSED);

        pause(
            &pool,
            &id,
            lakehouse_store::schema_change::SCHEMA_CHANGE_PAUSE_REASON,
        )
        .await;
        let (status, answer) = call(&h, &me, "POST", &uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(answer["error"], PAUSED_FOR_ANOTHER_REASON);
        assert!(answer["error"].as_str().unwrap().contains("Schema changes"));

        pause(&pool, &id, "Paused after 30 failed runs in a row").await;
        let (status, answer) = call(&h, &me, "POST", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["resumed"], true);
        let (paused, streak): (bool, i32) = sqlx::query_as(
            "SELECT paused_at IS NOT NULL, failure_streak FROM connector WHERE id = $1",
        )
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((paused, streak), (false, 0));
        let (audited,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM audit_event WHERE action = 'connector.resume' AND resource_id = $1",
        )
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(audited, 1);
        let (status, _) = call(&h, &me, "POST", &uri, None).await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "a second resume finds nothing paused"
        );
    }

    /// `SRC-4` S2-e: a person's pause sets the fixed reason, is audited and
    /// refused when repeated; Resume lifts it (and only it, with the other
    /// reasons as before).
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_persons_pause_is_audited_refused_twice_and_lifted_by_resume(pool: sqlx::PgPool) {
        let h = harness(&pool).await;
        let id = connector(&h, "runs pause one").await;
        let me = user(&[h.tenant]);
        let pause = format!("/api/connectors/{id}/pause");
        let resume = format!("/api/connectors/{id}/resume");

        let (status, answer) = call(&h, &me, "POST", &pause, None).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["paused"], true);
        let reason: Option<String> =
            sqlx::query_scalar("SELECT paused_reason FROM connector WHERE id = $1")
                .bind(&id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            reason.as_deref(),
            Some(lakehouse_store::connectors::PERSON_PAUSE_REASON)
        );
        let (status, answer) = call(&h, &me, "POST", &pause, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(answer["error"], ALREADY_PAUSED);
        let (audited,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM audit_event WHERE action = 'connector.pause' AND resource_id = $1",
        )
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(audited, 1);

        let (status, answer) = call(&h, &me, "POST", &resume, None).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let paused: bool =
            sqlx::query_scalar("SELECT paused_at IS NOT NULL FROM connector WHERE id = $1")
                .bind(&id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(!paused);
        // Another tenant's user sees an unknown connector.
        let stranger = user(&[Uuid::from_u128(99)]);
        let (status, _) = call(&h, &stranger, "POST", &pause, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// Make `id` a change-capture connector (only the column the lifecycle
    /// reads; no spec is needed for the pause, resume and state routes).
    async fn make_cdc(pool: &sqlx::PgPool, id: &str) {
        sqlx::query("UPDATE connector SET adapter = 'cdc', ingest_mode = 'cdc' WHERE id = $1")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// `SRC-72`: Restart capture writes the connector's password file, so the
    /// connector names a credential the harness can resolve.
    async fn give_password(pool: &sqlx::PgPool, id: &str) {
        sqlx::query("UPDATE connector SET secret_ref = 'env:TEST_CDC_PASSWORD' WHERE id = $1")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// `h` with a resolver that knows `TEST_CDC_PASSWORD` (`SRC-72`).
    fn with_password(mut h: Harness) -> Harness {
        h.state.connector_secret_resolver =
            std::sync::Arc::new(lakehouse_core::secret::EnvSecretResolver::with_map(
                HashMap::from([("TEST_CDC_PASSWORD".to_owned(), "a-test-password".to_owned())]),
            ));
        h
    }

    /// `SRC-4` S2-e: pausing a change-capture connector pauses its Kafka
    /// Connect connector, resuming resumes it, and a worker that refuses the
    /// pause leaves the registry row as it was.
    #[sqlx::test(migrations = "../../migrations")]
    async fn pausing_and_resuming_follow_into_kafka_connect_and_a_refusal_undoes_the_pause(
        pool: sqlx::PgPool,
    ) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let h = harness_with(&pool, &[("KAFKA_CONNECT_URL", server.uri().as_str())]).await;
        let id = connector(&h, "runs pause two").await;
        make_cdc(&pool, &id).await;
        let me = user(&[h.tenant]);
        let name = format!("lakehouse-{id}");
        let secret_text = "Task failed: password for user secret-user is wrong";

        let pause_mock = Mock::given(method("PUT"))
            .and(path(format!("/connectors/{name}/pause")))
            .respond_with(ResponseTemplate::new(500).set_body_string(secret_text))
            .mount_as_scoped(&server)
            .await;
        let (status, answer) = call(
            &h,
            &me,
            "POST",
            &format!("/api/connectors/{id}/pause"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{answer}");
        assert!(!answer.to_string().contains("secret-user"));
        let paused: bool =
            sqlx::query_scalar("SELECT paused_at IS NOT NULL FROM connector WHERE id = $1")
                .bind(&id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(!paused, "the refused pause left the row as it was");
        drop(pause_mock);

        Mock::given(method("PUT"))
            .and(path(format!("/connectors/{name}/pause")))
            .respond_with(ResponseTemplate::new(202))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(format!("/connectors/{name}/resume")))
            .respond_with(ResponseTemplate::new(202))
            .expect(1)
            .mount(&server)
            .await;
        let (status, _) = call(
            &h,
            &me,
            "POST",
            &format!("/api/connectors/{id}/pause"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call(
            &h,
            &me,
            "POST",
            &format!("/api/connectors/{id}/resume"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    /// `SRC-4` S2-h: the state route says `supported: false` with a fixed
    /// sentence for a connector that captures nothing and for a deployment
    /// without Kafka Connect, and otherwise the worker's state in fixed words.
    #[sqlx::test(migrations = "../../migrations")]
    async fn the_change_capture_state_is_in_fixed_words_and_never_invented(pool: sqlx::PgPool) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let me_tenant = harness(&pool).await.tenant;
        let me = user(&[me_tenant]);

        let plain = harness(&pool).await;
        let batch = connector(&plain, "runs state one").await;
        let (status, answer) = call(
            &plain,
            &me,
            "GET",
            &format!("/api/connectors/{batch}/change-capture"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(answer["supported"], false);
        assert_eq!(answer["reason"], NOT_CHANGE_CAPTURE);

        let cdc = connector(&plain, "runs state two").await;
        make_cdc(&pool, &cdc).await;
        let (_, answer) = call(
            &plain,
            &me,
            "GET",
            &format!("/api/connectors/{cdc}/change-capture"),
            None,
        )
        .await;
        assert_eq!(answer["supported"], false);
        assert_eq!(answer["reason"], crate::kafka_connect::NOT_CONFIGURED);

        let server = MockServer::start().await;
        let h = harness_with(&pool, &[("KAFKA_CONNECT_URL", server.uri().as_str())]).await;
        let uri = format!("/api/connectors/{cdc}/change-capture");
        let (_, answer) = call(&h, &me, "GET", &uri, None).await;
        assert_eq!(answer["state"], "not_created", "{answer}");
        Mock::given(method("GET"))
            .and(path(format!("/connectors/lakehouse-{cdc}/status")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "connector": {"state": "RUNNING"},
                "tasks": [{"state": "FAILED"}],
            })))
            .mount(&server)
            .await;
        let (_, answer) = call(&h, &me, "GET", &uri, None).await;
        assert_eq!(answer["supported"], true);
        assert_eq!(answer["state"], "failed", "a failed task is not running");
    }

    /// `SRC-55`: Restart is refused for an unknown connector, for one that captures no
    /// changes, and while `Kafka Connect` cannot be asked, each in its own words; otherwise
    /// only the failed parts are restarted and the request is on the audit trail.
    #[sqlx::test(migrations = "../../migrations")]
    async fn restarting_a_capture_restarts_only_what_failed_and_says_why_it_cannot(
        pool: sqlx::PgPool,
    ) {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let plain = harness(&pool).await;
        let me = user(&[plain.tenant]);
        let batch = connector(&plain, "runs restart one").await;
        let cdc = connector(&plain, "runs restart two").await;
        make_cdc(&pool, &cdc).await;
        // `SRC-72`: Restart writes the password file before it asks the worker,
        // so this connector needs a credential that resolves and a directory.
        give_password(&pool, &cdc).await;
        let secrets = tempfile::tempdir().unwrap();
        let secrets_dir = secrets.path().to_str().unwrap();
        let restart = |id: &str| format!("/api/connectors/{id}/change-capture/restart");

        let (status, _) = call(&plain, &me, "POST", &restart("conn-nowhere"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, answer) = call(&plain, &me, "POST", &restart(&batch), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        assert!(answer.to_string().contains(NOT_CHANGE_CAPTURE), "{answer}");
        let (status, answer) = call(&plain, &me, "POST", &restart(&cdc), None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{answer}");
        assert!(answer.to_string().contains("is not configured"), "{answer}");

        // Nothing listens on the discard port.
        let dead = with_password(
            harness_with(
                &pool,
                &[
                    ("KAFKA_CONNECT_URL", "http://127.0.0.1:9"),
                    ("CDC_SECRETS_DIR", secrets_dir),
                ],
            )
            .await,
        );
        let (status, answer) = call(&dead, &me, "POST", &restart(&cdc), None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{answer}");
        assert!(answer.to_string().contains("not reachable"), "{answer}");

        let server = MockServer::start().await;
        // The call above wrote the password file before it found the worker
        // unreachable, so this one finds it unchanged and restarts only what
        // failed (`SRC-72`).
        let h = with_password(
            harness_with(
                &pool,
                &[
                    ("KAFKA_CONNECT_URL", server.uri().as_str()),
                    ("CDC_SECRETS_DIR", secrets_dir),
                ],
            )
            .await,
        );
        Mock::given(method("POST"))
            .and(path(format!("/connectors/lakehouse-{cdc}/restart")))
            .and(query_param("includeTasks", "true"))
            .and(query_param("onlyFailed", "true"))
            .respond_with(ResponseTemplate::new(202))
            .expect(1)
            .mount(&server)
            .await;
        let (status, answer) = call(&h, &me, "POST", &restart(&cdc), None).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["restarted"], true);
        let audited: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_event \
             WHERE action = 'connector.capture_restart' AND resource_id = $1",
        )
        .bind(&cdc)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(audited, 1, "only the accepted restart is on the trail");
    }

    /// `SRC-72`: Restart capture writes the password file first. With the file
    /// missing (the host restarted) the worker gets the full restart; with it
    /// present and unchanged only the failed parts, as before.
    #[sqlx::test(migrations = "../../migrations")]
    async fn restarting_a_capture_writes_a_missing_password_file_and_restarts_everything(
        pool: sqlx::PgPool,
    ) {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let secrets = tempfile::tempdir().unwrap();
        let h = with_password(
            harness_with(
                &pool,
                &[
                    ("KAFKA_CONNECT_URL", server.uri().as_str()),
                    ("CDC_SECRETS_DIR", secrets.path().to_str().unwrap()),
                ],
            )
            .await,
        );
        let me = user(&[h.tenant]);
        let id = connector(&h, "runs restart four").await;
        make_cdc(&pool, &id).await;
        give_password(&pool, &id).await;
        let restart = format!("/api/connectors/{id}/change-capture/restart");
        let restart_path = format!("/connectors/lakehouse-{id}/restart");
        for only_failed in ["false", "true"] {
            Mock::given(method("POST"))
                .and(path(restart_path.clone()))
                .and(query_param("includeTasks", "true"))
                .and(query_param("onlyFailed", only_failed))
                .respond_with(ResponseTemplate::new(202))
                .expect(1)
                .mount(&server)
                .await;
        }

        assert!(!secrets.path().join(&id).exists());
        let (status, answer) = call(&h, &me, "POST", &restart, None).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(
            std::fs::read_to_string(secrets.path().join(&id)).unwrap(),
            "a-test-password",
            "the file is written before the worker is asked"
        );
        // The file is there now and unchanged: only what failed restarts.
        let (status, answer) = call(&h, &me, "POST", &restart, None).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
    }

    /// `SRC-72`: a credential that does not resolve answers 422 with the fixed
    /// sentence, and the worker is not asked to restart anything.
    #[sqlx::test(migrations = "../../migrations")]
    async fn restarting_a_capture_whose_credential_does_not_resolve_sends_nothing(
        pool: sqlx::PgPool,
    ) {
        use wiremock::MockServer;

        let server = MockServer::start().await;
        let secrets = tempfile::tempdir().unwrap();
        let h = with_password(
            harness_with(
                &pool,
                &[
                    ("KAFKA_CONNECT_URL", server.uri().as_str()),
                    ("CDC_SECRETS_DIR", secrets.path().to_str().unwrap()),
                ],
            )
            .await,
        );
        let me = user(&[h.tenant]);
        let id = connector(&h, "runs restart five").await;
        make_cdc(&pool, &id).await;
        sqlx::query("UPDATE connector SET secret_ref = 'env:TEST_NO_SUCH_PASSWORD' WHERE id = $1")
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();

        let (status, answer) = call(
            &h,
            &me,
            "POST",
            &format!("/api/connectors/{id}/change-capture/restart"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        assert!(
            answer
                .to_string()
                .contains("the connector's credential could not be resolved"),
            "{answer}"
        );
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "the worker is not asked anything"
        );
        assert!(!secrets.path().join(&id).exists());
    }

    /// `SRC-68`: a failed capture always says something. An unknown trace gives the one
    /// `Capture failure` check naming the connector, a running one gives no checks, and a known
    /// trace gives only its own check, with no fallback added.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_failed_capture_always_shows_a_reason_or_the_capture_failure_check(
        pool: sqlx::PgPool,
    ) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let me_tenant = harness(&pool).await.tenant;
        let me = user(&[me_tenant]);
        let server = MockServer::start().await;
        let h = harness_with(&pool, &[("KAFKA_CONNECT_URL", server.uri().as_str())]).await;
        let id = connector(&h, "runs failure fallback").await;
        make_cdc(&pool, &id).await;
        let uri = format!("/api/connectors/{id}/change-capture");
        let status_path = format!("/connectors/lakehouse-{id}/status");
        // Reset between cases: a second mock for the same path would not replace the first.
        let kafka_connect_says = |task: serde_json::Value| {
            let server = &server;
            let status_path = status_path.clone();
            async move {
                server.reset().await;
                Mock::given(method("GET"))
                    .and(path(status_path))
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "connector": {"state": "RUNNING"},
                        "tasks": [task],
                    })))
                    .mount(server)
                    .await;
            }
        };

        kafka_connect_says(serde_json::json!({
            "state": "FAILED",
            "trace": "java.lang.NullPointerException: secret-detail at Foo.bar"
        }))
        .await;
        let (_, answer) = call(&h, &me, "GET", &uri, None).await;
        assert_eq!(answer["state"], "failed", "{answer}");
        let checks = answer["setupChecks"].as_array().unwrap();
        assert_eq!(checks.len(), 1, "{answer}");
        assert_eq!(checks[0]["setting"], "Capture failure");
        assert_eq!(checks[0]["status"], "unchecked");
        assert!(checks[0].get("command").is_none());
        assert!(
            checks[0]["message"]
                .as_str()
                .unwrap()
                .contains(&format!("connector lakehouse-{id}."))
        );
        assert!(!answer.to_string().contains("secret-detail"));

        kafka_connect_says(serde_json::json!({ "state": "FAILED" })).await;
        let (_, answer) = call(&h, &me, "GET", &uri, None).await;
        assert_eq!(
            answer["setupChecks"][0]["setting"], "Capture failure",
            "a trace that could not be read still gets the fallback: {answer}"
        );

        kafka_connect_says(serde_json::json!({ "state": "RUNNING" })).await;
        let (_, answer) = call(&h, &me, "GET", &uri, None).await;
        assert_eq!(answer["state"], "running", "{answer}");
        assert!(answer.get("setupChecks").is_none(), "{answer}");

        kafka_connect_says(serde_json::json!({
            "state": "FAILED",
            "trace": "User does not have the 'LOCK TABLES' privilege required to obtain a \
                consistent snapshot"
        }))
        .await;
        let (_, answer) = call(&h, &me, "GET", &uri, None).await;
        let checks = answer["setupChecks"].as_array().unwrap();
        assert_eq!(checks.len(), 1, "{answer}");
        assert_eq!(checks[0]["setting"], "snapshot privileges");
    }

    /// `SRC-55`: a save over a capture `Kafka Connect` reports failed restarts what failed,
    /// once; over a running one, nothing. A restart that is refused does not fail the save.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_save_restarts_a_capture_that_is_failed(pool: sqlx::PgPool) {
        use std::sync::Arc;

        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let secrets = tempfile::tempdir().unwrap();
        let mut h = harness_with(
            &pool,
            &[
                ("KAFKA_CONNECT_URL", server.uri().as_str()),
                ("CDC_SECRETS_DIR", secrets.path().to_str().unwrap()),
            ],
        )
        .await;
        h.state.connector_secret_resolver =
            Arc::new(lakehouse_core::secret::EnvSecretResolver::with_map(
                HashMap::from([("TEST_CDC_PASSWORD".to_owned(), "a-test-password".to_owned())]),
            ));
        let id = connector(&h, "runs restart three").await;
        sqlx::query(
            "UPDATE connector SET adapter = 'cdc', ingest_mode = 'cdc', \
             secret_ref = 'env:TEST_CDC_PASSWORD', dial = $2, source_objects = $3 WHERE id = $1",
        )
        .bind(&id)
        .bind(serde_json::json!({
            "driver": "postgres", "host": "db.internal", "port": 5432, "database": "orders",
            "user": "app_reader", "slotName": "orders_slot", "publicationName": "orders_pub"
        }))
        .bind(serde_json::json!([{ "name": "public.orders" }]))
        .execute(&pool)
        .await
        .unwrap();
        let name = format!("lakehouse-{id}");
        Mock::given(method("PUT"))
            .and(path(format!("/connectors/{name}/config")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        let status = |task: &str| {
            Mock::given(method("GET"))
                .and(path(format!("/connectors/{name}/status")))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "connector": {"state": "RUNNING"},
                    "tasks": [{"state": task}],
                })))
        };
        // The restarts of only what failed; the one a changed password file asks
        // for (`onlyFailed=false`) is not counted here.
        let restarted = || async {
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| {
                    r.url.path().ends_with("/restart")
                        && r.url.query() == Some("includeTasks=true&onlyFailed=true")
                })
                .count()
        };

        let running = status("RUNNING").mount_as_scoped(&server).await;
        // The first save writes the password file; the second finds it unchanged.
        for _ in 0..2 {
            crate::cdc_lifecycle::provision(&h.state, &id)
                .await
                .unwrap();
        }
        assert_eq!(restarted().await, 0);
        drop(running);

        status("FAILED").mount(&server).await;
        crate::cdc_lifecycle::provision(&h.state, &id)
            .await
            .unwrap();
        assert_eq!(restarted().await, 1);

        Mock::given(method("POST"))
            .and(query_param("onlyFailed", "true"))
            .respond_with(ResponseTemplate::new(409))
            .mount(&server)
            .await;
        crate::cdc_lifecycle::provision(&h.state, &id)
            .await
            .expect("a refused restart is not an error of the save");
        assert_eq!(restarted().await, 2);
    }

    /// The history answers the newest 50 whatever other connectors ran.
    #[sqlx::test(migrations = "../../migrations")]
    async fn the_history_route_answers_fifty_runs_of_this_connector_only(pool: sqlx::PgPool) {
        let h = harness(&pool).await;
        let id = connector(&h, "runs seven").await;
        let other = connector(&h, "runs eight").await;
        let base = OffsetDateTime::now_utc() - time::Duration::hours(3);
        let store = h.state.pg.as_deref().unwrap();
        for n in 0..55 {
            connector_run::start_run(
                store,
                &id,
                &format!("run-{n:02}"),
                RunTrigger::Schedule,
                None,
                base + time::Duration::minutes(n),
            )
            .await
            .unwrap();
        }
        connector_run::start_run(store, &other, "other-1", RunTrigger::User, None, base)
            .await
            .unwrap();
        let (status, listed) = call(
            &h,
            &user(&[h.tenant]),
            "GET",
            &format!("/api/connectors/{id}/runs"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let runs = listed["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 50);
        assert_eq!(runs[0]["runId"], "run-54");
        assert!(
            runs.iter()
                .all(|r| r["runId"].as_str().unwrap().starts_with("run-"))
        );
    }

    #[test]
    fn a_run_id_becomes_a_safe_file_name() {
        assert_eq!(file_stem("a1b2-c3_d.4"), "a1b2-c3_d.4");
        assert_eq!(file_stem("../../etc\"x y"), ".._.._etc_x_y");
    }

    /// `SRC-11` review 1 BLOCKER 2: a clear names its table in the start
    /// report and the run list returns it (`table`); a run that is about
    /// every table has none, a table on such a run is refused, and so is a
    /// blank or control-character name.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_clear_run_lists_its_table_and_other_runs_have_none(pool: sqlx::PgPool) {
        let h = harness(&pool).await;
        let id = connector(&h, "runs table").await;
        let me = user(&[h.tenant]);

        let (status, _) = report(
            &h,
            &id,
            "",
            json!({ "runId": "run-c", "trigger": "clear", "table": "public.orders", "startedAt": T0 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = report(
            &h,
            &id,
            "",
            json!({ "runId": "run-s", "trigger": "schedule", "startedAt": T1 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        for (run, trigger, table) in [
            ("run-x", "schedule", "public.orders"),
            ("run-y", "clear", " "),
            ("run-z", "refresh", "a\nb"),
        ] {
            let (status, answer) = report(
                &h,
                &id,
                "",
                json!({ "runId": run, "trigger": trigger, "table": table }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{run}: {answer}");
        }

        let (status, listed) =
            call(&h, &me, "GET", &format!("/api/connectors/{id}/runs"), None).await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        let runs = listed["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 2, "the refused reports stored nothing");
        assert_eq!(runs[0]["runId"], "run-s");
        assert_eq!(runs[0]["table"], Value::Null);
        assert_eq!(runs[1]["runId"], "run-c");
        assert_eq!(runs[1]["trigger"], "clear");
        assert_eq!(runs[1]["table"], "public.orders");
    }

    /// `SRC-70` (`LH-SRC-10-51`): two attempt reports for one object with
    /// different targets are both recorded, the log has a line for each, and
    /// the run's rows are their sum; a report without a target still works.
    #[sqlx::test(migrations = "../../migrations")]
    async fn two_targets_of_one_object_are_both_recorded_in_the_run_log(pool: sqlx::PgPool) {
        let h = harness(&pool).await;
        let id = connector(&h, "runs targets").await;
        let me = user(&[h.tenant]);
        let (status, _) = report(
            &h,
            &id,
            "",
            json!({ "runId": "run-t", "trigger": "schedule", "startedAt": T0 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        for (target, rows) in [("qa_append", 106), ("qa_replace", 100)] {
            let (status, answer) = report(
                &h,
                &id,
                "/run-t/attempts",
                json!({
                    "table": "qa.qa_orders", "target": target, "attempt": 1,
                    "startedAt": T0, "endedAt": T1, "rowsLoaded": rows
                }),
            )
            .await;
            assert_eq!(
                (status, &answer["recorded"]),
                (StatusCode::OK, &json!(true)),
                "{target}"
            );
        }
        let uri = format!("/api/connectors/{id}/runs/run-t/log");
        let (status, log) = call(&h, &me, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{log}");
        assert_eq!(log["attempts"].as_array().unwrap().len(), 2);
        assert_eq!(log["attempts"][0]["target"], "qa_append");
        assert_eq!(log["attempts"][1]["target"], "qa_replace");
        assert_eq!(log["run"]["rowsLoaded"], 206);
        let texts: Vec<&str> = log["lines"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|l| l["event"] == "attempt")
            .map(|l| l["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts.len(), 2);
        assert!(texts[0].contains("table qa.qa_orders into qa_append"));
        assert!(texts[1].contains("table qa.qa_orders into qa_replace"));
    }
}
