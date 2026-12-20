//! `BLD-17` D5: `POST /api/pipelines/runnable/{id}/publish-check` — the
//! orchestrator's one question before it makes a run's rows live.
//!
//! A run stages every table it writes under `__staging_<table>` first
//! (`dagster/dispar_orchestrate/incremental_write.py`). Before committing, the
//! op asks this route: are the staged columns allowed to replace the live ones
//! (P9's `onColumnChange`), and do the table's blocking rules pass against the
//! NEW rows (P11/P16)? Only `{"publish": true}` lets it commit; any other
//! answer leaves every table at its last version (P6/P13).
//!
//! # What it reads, and as whom
//!
//! The sidecar reads the columns of `__staging_<t>` and `<t>` as the platform
//! user and runs the rules' SQL as every quality evaluation does, returning
//! aggregates only (security rule 2 of the plan). The caller narrowing —
//! the orchestrator's service identity or a Platform Admin, and the pipeline's
//! author and tenant — is [`crate::routes::authored_pipelines::runnable_pipeline_as_author`],
//! the same helper `compile_pipeline` uses, so the two doors cannot admit
//! different callers.
//!
//! # What reaches a response
//!
//! Only fixed text and the customer's own stored names: the D6 sentences in
//! [`crate::pipeline_publish`], or a fixed sentence with a reference id for an
//! upstream failure (`upstream_error`) — never an engine's error text.

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use lakehouse_auth::Principal;
use lakehouse_clickhouse::ChError;
use lakehouse_store::pipelines::{self, OnColumnChange};
use serde::Deserialize;
use serde_json::{Value, json};

use lakehouse_core::ApiError;

use crate::error::ApiResult;
use crate::json::ApiJson;
use crate::pipeline_publish::{
    STAGED_MISMATCH, STAGING_MISSING, STAGING_PREFIX, column_change, not_published_columns,
};
use crate::routes::authored_pipelines::{canonical_clickhouse_zone, runnable_pipeline_as_author};
use crate::routes::catalog_source::clickhouse_source;
use crate::routes::quality::{PublishCheckError, check_before_publish};
use crate::state::AppState;
use crate::upstream_error::{self, FailedAs};

/// One table the run staged: where, how it will be written this run, and how
/// many rows it holds.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StagedTable {
    zone: String,
    table: String,
    /// The strategy the writer chose this run, after `BLD-12`'s fallbacks:
    /// `full`, `append` or `partition_replace`.
    mode: String,
    /// Rows in the staging table.
    rows: u64,
}

/// The body D5 fixes.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PublishCheckBody {
    /// The Dagster run id. Required and unused beyond the body's own check:
    /// it names the run in the log line for the operator.
    #[serde(default)]
    run_id: Option<String>,
    /// Every table the run staged. Must be exactly the set this pipeline
    /// writes (its output, then its published steps).
    #[serde(default)]
    staged: Vec<StagedTable>,
}

/// The three strategies a run can write with.
const MODES: [&str; 3] = ["full", "append", "partition_replace"];

/// `POST /api/pipelines/runnable/{id}/publish-check` — may this run publish?
///
/// Answers `200 {"publish": true}`, `200 {"publish": false, "reason": "…"}`
/// at the first table that fails (D6's sentence), `400` without a `runId` or
/// with an unknown `mode`, `403` for a caller who is neither a service
/// identity nor an admin, `404` for an unknown pipeline, `409` for no author
/// (as `compile`), `422` when the `staged` list is not the set this pipeline
/// writes, and `503` when `ClickHouse` or Postgres cannot be read (the
/// orchestrator retries; after its retries nothing is made live).
///
/// # Errors
///
/// [`ApiRejection`](crate::error::ApiRejection) with the statuses above.
pub async fn publish_check(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    // D5/security rule 2: the same caller and author narrowing as `compile`,
    // through the one helper both handlers call.
    let (pipeline, _author) = runnable_pipeline_as_author(&state, &principal, &id).await?;
    // The crate's one body parser, so a malformed body reads as it does on
    // every other route (and SEC-11 keeps one place for that answer).
    let body: PublishCheckBody = crate::routes::pipelines::parse_body(&body)?;
    let run_id = body.run_id.as_deref().unwrap_or_default().trim().to_owned();
    if run_id.is_empty() {
        return Err(ApiError::BadRequest("runId is required".to_owned()).into());
    }
    for staged in &body.staged {
        if !MODES.contains(&staged.mode.as_str()) {
            return Err(ApiError::BadRequest(
                "mode must be full, append or partition_replace".to_owned(),
            )
            .into());
        }
    }
    let pool = crate::routes::pipelines::pool(&state)?;
    let definition = pipelines::get_definition(pool, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Pipeline {id} not found")))?;
    // D5: the tables this pipeline writes, derived from the STORED definition
    // — output first, then the published steps in list order. A `staged` list
    // that is not exactly that set is a writer and an API disagreeing, and
    // fail closed (422).
    let Some((target_zone, target_table)) = pipeline.target.split_once('.') else {
        return Err(ApiError::Internal(
            "the pipeline's stored target is not a zone.table location".to_owned(),
        )
        .into());
    };
    let mut expected: Vec<(String, String)> = vec![(
        canonical_clickhouse_zone(target_zone).to_owned(),
        target_table.to_owned(),
    )];
    expected.extend(definition.published.iter().map(|entry| {
        (
            canonical_clickhouse_zone(&entry.zone).to_owned(),
            entry.table.clone(),
        )
    }));
    if !staged_matches(&body.staged, &expected) {
        return Err(ApiError::Unprocessable(STAGED_MISMATCH.to_owned()).into());
    }
    // P9's stored choice. The column CHECK keeps it one of the three; a row
    // that somehow reads otherwise stops the run (fail closed) rather than
    // publishing under a choice nobody made.
    let choice =
        OnColumnChange::parse(&definition.on_column_change).unwrap_or(OnColumnChange::Fail);
    let run_by = format!("pipeline {}, before publishing", pipeline.name);
    for (zone, table) in &expected {
        let staged = body
            .staged
            .iter()
            .find(|staged| {
                canonical_clickhouse_zone(&staged.zone) == *zone && staged.table == *table
            })
            .ok_or_else(|| ApiError::Internal("the staged list changed mid-check".to_owned()))?;
        // D5: a staging table that does not exist is fail closed — there is
        // nothing to publish.
        let Some(staging) =
            clickhouse_source(&state.clickhouse, zone, &format!("{STAGING_PREFIX}{table}"))
                .await
                .map_err(|err| ch_unavailable(&err))?
        else {
            return Ok(ApiJson(json!({
                "publish": false,
                "reason": STAGING_MISSING,
            })));
        };
        // D5/P9: no live table is the table's first run, which never stops.
        let live = clickhouse_source(&state.clickhouse, zone, table)
            .await
            .map_err(|err| ch_unavailable(&err))?;
        if let Some(live) = live
            && let Some(change) = column_change(&live.columns, &staging.columns, choice)
        {
            return Ok(ApiJson(json!({
                "publish": false,
                "reason": not_published_columns(zone, table, &change),
            })));
        }
        // P16: an empty staged batch publishes nothing on that table and
        // checks no rule on it; the column check above still ran.
        let empty_batch =
            (staged.mode == "append" || staged.mode == "partition_replace") && staged.rows == 0;
        if !empty_batch {
            match check_before_publish(&state, &format!("{zone}.{table}"), &staging, &run_by).await
            {
                Ok(Some(reason)) => {
                    return Ok(ApiJson(json!({ "publish": false, "reason": reason })));
                }
                Ok(None) => {}
                Err(PublishCheckError::Unavailable) => {
                    tracing::warn!(%run_id, pipeline = %id, "publish check: the rules could not be read");
                    return Err(ApiError::Unavailable(
                        upstream_error::STORE.unavailable.to_owned(),
                    )
                    .into());
                }
            }
        }
    }
    Ok(ApiJson(json!({ "publish": true })))
}

/// D5: whether the run staged exactly the tables this pipeline writes, as a
/// set of canonical `zone.table` locations. Duplicates or a missing/extra
/// table both fail.
fn staged_matches(staged: &[StagedTable], expected: &[(String, String)]) -> bool {
    staged_locations(staged) == expected_locations(expected)
}

fn staged_locations(staged: &[StagedTable]) -> Vec<String> {
    let mut locations: Vec<String> = staged
        .iter()
        .map(|table| format!("{}.{}", canonical_clickhouse_zone(&table.zone), table.table))
        .collect();
    locations.sort();
    locations
}

fn expected_locations(expected: &[(String, String)]) -> Vec<String> {
    let mut locations: Vec<String> = expected
        .iter()
        .map(|(zone, table)| format!("{zone}.{table}"))
        .collect();
    locations.sort();
    locations
}

/// A failed `ClickHouse` read answers `503` with the fixed sentence and a
/// logged reference — never the engine's text (D5, principle 4).
fn ch_unavailable(err: &ChError) -> ApiError {
    upstream_error::ch_error_as(&upstream_error::DATABASE, err, FailedAs::ServiceUnavailable)
}
