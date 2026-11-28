//! `POST /api/pipelines/preview` (BLD-1 part 1 / D16, decisions 5, 13 and
//! 17): the first rows of ONE input or step of a pipeline definition that may
//! not be saved yet.
//!
//! `POST /api/pipelines/step-sql` (BLD-16 / J6): the SQL of one form step
//! of a definition that is not saved yet — the body the compiler would put
//! inside that step's `WITH` entry, over names. It is part of authoring,
//! not a read of a stored pipeline, so it sits beside the preview under
//! `pipeline:write`.
//!
//! # Why the API and not the console
//!
//! The preview runs the same three steps the save path (D9) and the run route
//! (D8) run, in the same order, because it must answer what a run would:
//!
//! 1. [`crate::pipeline_compile::compile`] checks D2 to D6 on the part of the
//!    definition up to `upTo` and turns it into one statement. Nothing is
//!    stored, so the editor can preview a step it has not saved.
//! 2. The tenant gate and the policy rewrite, **as the caller**
//!    ([`crate::routes::query::GateActor::Caller`]) — decision 13: a preview
//!    shows what the person looking may see, never what any pipeline's author
//!    may see. This is the same gate and the same
//!    [`crate::policy_engine::rewrite_sql_for_roles`] Query Studio uses.
//! 3. The rewritten statement, wrapped as `SELECT * FROM (<rewritten>) AS step
//!    LIMIT 101` under the dashboard preview's `SETTINGS`
//!    ([`lakehouse_bi::builder::SQL_SOURCE_SETTINGS`], swapped by
//!    [`lakehouse_bi::builder::with_run_settings`] for a 30 second time limit —
//!    decision 17). Nothing that names a table reaches `ClickHouse` before
//!    steps 1 and 2 succeed, not even the column probe.
//!
//! # What is refused, and as what
//!
//! - A shape, limit, name or step refusal ([`crate::pipeline_compile`]): 400,
//!   the message built by
//!   [`crate::routes::authored_pipelines::definition_message`] so it starts
//!   with `inputs[i]`, `steps[i]` or `upTo` (D7).
//! - The gate's or the rewrite's refusal: 422 with the fixed sentence this
//!   code base wrote, the same status the save path gives it. An outage keeps
//!   its own status — an unreachable database is not a bad request.
//! - A `ClickHouse` failure: reported the way Query Studio reports one for the
//!   same SQL (`BLD-1` spec rule 7: a preview reports an error the way Query
//!   Studio reports one for the same SQL), through
//!   [`upstream_error::ch_failure_for_console`] — the same function
//!   `POST /api/query/run` uses, not a second classification. The answer is
//!   the fixed sentence for the engine's code plus ` Reference: <id>`, and the
//!   engine's text goes to the log only (`LH-QS-2-08`, owner, 2026-11-12).
//!
//! No input table or column name comes from anywhere but the caller's own
//! request, and `ClickHouse`'s text reaches no caller.

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use lakehouse_auth::Principal;
use lakehouse_bi::builder::{SQL_SOURCE_SETTINGS, with_run_settings};
use lakehouse_core::ApiError;
use lakehouse_store::pipelines::{PipelineInput, PipelineStep};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::ApiResult;
use crate::json::ApiJson;
use crate::routes::authored_pipelines::{
    catalog_db, definition_message, gate_refusal_as_unprocessable,
};
use crate::routes::query::{GateActor, StatementGate};
use crate::routes::support::placeholders_for;
use crate::state::AppState;
use crate::upstream_error;

/// Rows one preview returns (decision 5, `BLD-1-AC3`).
const PREVIEW_ROWS: usize = 100;

/// One row more than the cap is asked of the engine, so `truncated` tells a
/// cut from an exact fit — the same reason Query Studio asks for one more than
/// it keeps.
const PREVIEW_ROW_LIMIT: u32 = 101;

/// How long one preview may run on `ClickHouse` (decision 17).
const PREVIEW_SECONDS: u32 = 30;

/// `POST /api/pipelines/preview` body (D16).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PreviewBody {
    /// D1's inputs, exactly as a save would carry them.
    #[serde(default)]
    inputs: Vec<PipelineInput>,
    /// D1's steps, exactly as a save would carry them.
    #[serde(default)]
    steps: Vec<PipelineStep>,
    /// The input or step to preview: the definition is compiled up to here.
    #[serde(default)]
    up_to: String,
}

/// `POST /api/pipelines/preview` — compile `upTo`, run it as the caller, and
/// answer its columns, the first [`PREVIEW_ROWS`] rows, and whether more
/// existed.
///
/// # Errors
///
/// 400 for a body that does not parse, a missing `upTo`, or a definition
/// refusal naming `inputs[i]`/`steps[i]`/`upTo`; 422 when the gate or the
/// rewrite refuses; a `ClickHouse` failure as `POST /api/query/run` reports it;
/// an outage of the deployment's own databases keeps its status.
pub async fn preview(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    let body: PreviewBody = serde_json::from_slice(&body)
        .map_err(|_| ApiError::BadRequest("body JSON is invalid".to_owned()))?;
    let up_to = body.up_to.trim();
    if up_to.is_empty() {
        return Err(ApiError::BadRequest("upTo is required.".to_owned()).into());
    }
    // D16: D2 to D6 on the part up to `upTo`, and nothing beyond it.
    let compiled = crate::pipeline_compile::compile(
        &body.inputs,
        &body.steps,
        Some(up_to),
        catalog_db(&state),
    )
    .map_err(|err| ApiError::BadRequest(definition_message(&err)))?;
    let rewritten = rewrite_as_caller(&state, &principal, &headers, &compiled).await?;
    let columns = crate::routes::support::describe_columns(&state.clickhouse, &rewritten)
        .await
        .map_err(|err| preview_failure(&err))?;
    if columns.is_empty() {
        return Err(ApiError::Unprocessable("The preview returns no columns.".to_owned()).into());
    }
    let sql = preview_sql(&rewritten);
    let result = state
        .clickhouse
        .query(&sql, None)
        .await
        .map_err(|err| preview_failure(&err))?;
    Ok(ApiJson(answer(&columns, &result.data)))
}

/// `POST /api/pipelines/step-sql` body (BLD-16 / J6).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StepSqlBody {
    /// D1's inputs, exactly as a save would carry them.
    #[serde(default)]
    inputs: Vec<PipelineInput>,
    /// D1's steps, exactly as a save would carry them.
    #[serde(default)]
    steps: Vec<PipelineStep>,
    /// The step whose SQL is asked for, by name.
    #[serde(default)]
    step: String,
}

/// `POST /api/pipelines/step-sql` (BLD-16 / J6): the SQL of one form step,
/// over the inputs and the earlier steps by their names — the same body
/// [`preview`] would run as part of a compiled statement, but answered as
/// text for a person to read ("Show as SQL") or to take over ("Switch to
/// SQL step"), before the access rewrite (the rewritten text would show
/// another person's masking expressions).
///
/// No `ClickHouse`, no Postgres, no tenant: the answer is
/// [`crate::pipeline_compile::step_sql`]'s own text and nothing is read or
/// stored. It still needs `pipeline:write`, because it is part of
/// authoring — the same floor as the preview — and it shows a pipeline's
/// names, which a person who may not author one has no business asking
/// about.
///
/// # Errors
///
/// 400 for a body that does not parse, a missing `step`, or a definition
/// refusal naming `inputs[i]`/`steps[i]`/`step` — the message built by
/// [`definition_message`], exactly as the preview answers its refusals.
pub async fn step_sql(
    State(_state): State<AppState>,
    Extension(_principal): Extension<Principal>,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    let body: StepSqlBody = serde_json::from_slice(&body)
        .map_err(|_| ApiError::BadRequest("body JSON is invalid".to_owned()))?;
    let step = body.step.trim();
    if step.is_empty() {
        return Err(ApiError::BadRequest("step is required.".to_owned()).into());
    }
    let sql = crate::pipeline_compile::step_sql(&body.inputs, &body.steps, step)
        .map_err(|err| ApiError::BadRequest(definition_message(&err)))?;
    Ok(ApiJson(json!({ "sql": sql })))
}

/// A `ClickHouse` failure, reported the way Query Studio reports one for the
/// same SQL (D16, `BLD-1` spec rule 7): the fixed sentence for the engine's
/// code plus ` Reference: <id>`, never the engine's text. It calls the
/// function `POST /api/query/run` calls, so there is no second classification
/// to drift. `LH-QS-2-08` (owner, 2026-11-12) ended the diagnosis for the
/// console, and the preview follows `run`.
///
/// The 30 second limit is this route's own (decision 17), not one of the
/// caller's configured limits, so a timeout reads as the engine's fixed
/// failure sentence rather than Query Studio's "stopped after N seconds, the
/// limit for your role".
fn preview_failure(err: &lakehouse_clickhouse::ChError) -> ApiError {
    upstream_error::ch_failure_for_console(&upstream_error::DATABASE, err).response
}

/// The tenant gate and the policy rewrite for `sql`, as the CALLER (D16,
/// decision 13) — the same `StatementGate` and
/// [`crate::policy_engine::rewrite_sql_for_roles`] Query Studio runs.
///
/// A refusal is a 422 with the fixed sentence the gate or the rewrite wrote:
/// the preview's contract has one status for "an access rule refuses this",
/// as the save path does (D9). An outage keeps its own status
/// ([`gate_refusal_as_unprocessable`]).
///
/// # Errors
///
/// 422 for the gate's and the rewrite's refusals; the outage's own status.
async fn rewrite_as_caller(
    state: &AppState,
    principal: &Principal,
    headers: &HeaderMap,
    sql: &str,
) -> Result<String, ApiError> {
    StatementGate::clickhouse(state, GateActor::Caller { principal, headers })
        .check(sql)
        .await
        .map_err(gate_refusal_as_unprocessable)?;
    let obligations = crate::policy_engine::PolicyEngineObligations::from_state(state);
    crate::policy_engine::rewrite_sql_for_roles(
        sql,
        &sqlparser::dialect::ClickHouseDialect {},
        crate::sql_rewrite::Engine::ClickHouse,
        &principal.role_names,
        &placeholders_for(principal),
        &obligations,
    )
    .await
    .map_err(|err| ApiError::Unprocessable(crate::policy_engine::enforcement_error_message(&err)))
}

/// D16's wrapper: `SELECT * FROM (<rewritten>) AS step LIMIT 101`, one row
/// past [`PREVIEW_ROWS`] so [`answer`] can say whether anything was cut,
/// under the dashboard preview's `SETTINGS` text
/// ([`SQL_SOURCE_SETTINGS`]) with the numbers this route owns — 101 rows and
/// decision 17's 30 seconds — swapped in by the shared
/// [`with_run_settings`]. The settings are in the text rather than the request
/// because a statement-level `SETTINGS` is what the engine obeys (`SEC-21`),
/// and `result_overflow_mode = 'break'` is what keeps a huge table from being
/// produced only to be cut here.
fn preview_sql(rewritten: &str) -> String {
    let sql = format!(
        "SELECT * FROM (\n{rewritten}\n) AS step LIMIT {PREVIEW_ROW_LIMIT}{SQL_SOURCE_SETTINGS}"
    );
    with_run_settings(&sql, PREVIEW_ROW_LIMIT, PREVIEW_SECONDS)
}

/// The response body: the probed columns, the rows as arrays in column order
/// (D16's wire shape, not the objects `ClickHouse` answers with), and whether
/// the row cap cut them.
fn answer(
    columns: &[lakehouse_bi::sources::SourceColumn],
    data: &[serde_json::Map<String, Value>],
) -> Value {
    let mut rows: Vec<Vec<Value>> = data
        .iter()
        .map(|row| {
            columns
                .iter()
                .map(|column| row.get(&column.name).cloned().unwrap_or(Value::Null))
                .collect()
        })
        .collect();
    let truncated = rows.len() > PREVIEW_ROWS;
    rows.truncate(PREVIEW_ROWS);
    json!({ "columns": columns, "rows": rows, "truncated": truncated })
}

#[cfg(test)]
mod tests {
    //! The wrapper's own text, pinned without a router or an engine: S2-T2's
    //! "the wrapper carries the limits" is a property of this one function, and
    //! a route test can only see it through a mock's matcher.

    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::preview_sql;

    /// S2-T2 / D16 / decision 17: D16's `AS step` wrapper, one row past the
    /// 100 answered, the dashboard preview's settings text with this route's
    /// own numbers (101 rows, 30 seconds).
    #[test]
    fn the_wrapper_carries_the_row_and_time_limits() {
        assert_eq!(
            preview_sql("SELECT id FROM silver.`orders`"),
            "SELECT * FROM (\nSELECT id FROM silver.`orders`\n) AS step LIMIT 101 SETTINGS \
             max_result_rows = 101, result_overflow_mode = 'break', max_execution_time = 30"
        );
    }
}

use axum::Router;

/// `POST /api/pipelines/preview` (BLD-1 part 1 / D16): the first rows of one
/// input or step of a definition that is not saved yet.
/// `POST /api/pipelines/step-sql` (BLD-16 / J6): the SQL of one form step of
/// such a definition, over names, answered as text.
///
/// Their own function for the same reason [`pipeline_compile_router`] is: so the
/// routes can be added without pushing [`pipelines_router`] over
/// `clippy::too_many_lines`. It merges straight back in and carries no
/// middleware or state of its own. Static, like `generate`, so axum never
/// reads it as `/api/pipelines/{id}`.
#[allow(
    clippy::items_after_test_module,
    reason = "registered_routes() bounds each .route()'s method tokens by the next .route() in the same file; appending this builder last keeps later test-module get()/post() tokens from being attributed to it"
)]
pub(crate) fn routes() -> Router<AppState> {
    // Preview and step-sql are static authoring doors; keeping them together keeps either from being read as a stored-pipeline id.
    Router::new()
        .route("/api/pipelines/preview", axum::routing::post(self::preview))
        .route(
            "/api/pipelines/step-sql",
            axum::routing::post(self::step_sql),
        )
}
