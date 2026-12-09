//! Repository layer for authored pipeline definitions: the Postgres backing
//! for `createPipeline`, `generatePipelineFromPrompt`, and the "draft" half
//! of `pausePipeline`/`resumePipeline` — pipelines a console user declared
//! that no Dagster job (yet) implements.
//!
//! See `0007_pipelines.sql`'s header comment for the full "what this is /
//! is not" reasoning: `GET /api/pipelines` stays Dagster-backed for real
//! job data, and unions this table's rows on top so a freshly authored
//! pipeline is visible immediately rather than vanishing the way an
//! authored governance rule did before the Task 2.3 gap fix.
//!
//! # Target lag (BLD-2)
//!
//! [`Pipeline::target_lag`] is derived from the `target_lag_seconds` /
//! `target_lag_downstream` column pair (plan D1) and is the one field of a
//! definition that is not a choice of how to build the pipeline: it is a
//! promise about how fresh the output has to be. The measurement behind
//! that promise lives in its own `pipeline_lag_state` table, written only
//! by the API's lag check — see `0084_pipeline_target_lag.sql`'s header for
//! why it is not columns on the definition row, and why
//! [`TargetLag::from_columns`] is the only place a row shape learns to
//! read the pair.

use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{PgPool, StoreError};

fn iso_millis(at: OffsetDateTime) -> String {
    let at = at.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
        at.millisecond()
    )
}

/// BLD-12 defaults, the Rust half of migration `0156`'s column defaults. A
/// stored row written before the migration, or a version snapshot taken before
/// it, reads as the full-rebuild behaviour it actually had.
#[must_use]
fn default_incremental_strategy() -> String {
    "append".to_owned()
}

#[must_use]
fn default_partition_granularity() -> String {
    "day".to_owned()
}

/// An authored pipeline. Mirrors `Pipeline` in `contracts/pipelines.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Pipeline {
    /// `pipeline_definition.id`.
    pub id: String,
    /// Pipeline name; the table's natural key.
    pub name: String,
    /// `"batch" | "incremental"` for a pipeline authored today. A row written
    /// before BLD-12 may still carry `"document"` or `"vector"`; it is read
    /// verbatim so legacy rows stay visible, but the API refuses those values
    /// on new creates and updates.
    pub kind: String,
    /// Lifecycle status; `"draft"` for a freshly authored pipeline.
    pub status: String,
    /// BLD-12: the cursor column an incremental run watermarks on. Absent
    /// from the wire for a batch pipeline (it is reset to `None` there), so
    /// the pre-BLD-12 shape is unchanged for every existing row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incremental_column: Option<String>,
    /// BLD-12: `"append"` or `"partition_replace"` (migration `0156`).
    /// Always `"append"` for a batch pipeline.
    pub incremental_strategy: String,
    /// BLD-12: `"day"` or `"month"` (migration `0156`). Always `"day"` when
    /// the strategy is not `partition_replace`.
    pub partition_granularity: String,
    /// BLD-12: hours of lookback before the replace window's lower bound,
    /// `0..=720` (migration `0156`). `0` except when explicitly configured.
    pub lookback_hours: i32,
    /// Who owns this pipeline.
    pub owner: String,
    /// Source location (e.g. `"zone.table"`) — the FIRST input's.
    ///
    /// BLD-1 part 1 / D3: kept for every caller that predates `inputs`; the
    /// target-lag readers use [`Self::input_tables`], which holds all of them.
    pub source: String,
    /// BLD-1 part 1 / D11: every input's `<zone>.<table>` (migration `0140`),
    /// written by [`definition_columns`]. This is what the target-lag readers
    /// ask "which tables does this pipeline read?" — an old single-source row
    /// is one entry here, and a pipeline with two inputs is two.
    ///
    /// Deliberately NOT on the wire: the definition already reports `inputs`
    /// with their names, and this column is the readers' internal answer.
    #[serde(skip)]
    pub input_tables: Vec<String>,
    /// BLD-17 P8 / D1: every `"<zone>.<table>"` location this pipeline writes
    /// besides its target — one per published step (migration `0163`), derived
    /// by [`definition_columns`]. This is what the readers that ask "which
    /// pipeline writes this table" match, the way [`Self::input_tables`]
    /// answers the reads; the plan's P8 makes a published table an output
    /// everywhere the product asks that question.
    ///
    /// On the wire as `publishedTables`, always present (an empty list when no
    /// step is published) so a client reads one shape on every row.
    pub published_tables: Vec<String>,
    /// Target location.
    pub target: String,
    /// Ingress connector id, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connector_id: Option<String>,
    /// Source catalog asset id, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_asset_id: Option<String>,
    /// Target catalog asset id, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_asset_id: Option<String>,
    /// Schedule label.
    pub schedule: String,
    /// Last run time, ISO 8601; `None` when it has never run. Read from the
    /// stored column: `0048_pipeline_never_run.sql` dropped the `now()`
    /// default that made every freshly authored pipeline lie about having
    /// just run, so a stored `NULL` here is now an honest "never ran", not
    /// a placeholder to override.
    pub last_run_at: Option<String>,
    /// Next scheduled run time, ISO 8601, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<String>,
    /// Whether the pipeline is currently meeting its SLA. `None`: no `SLA`
    /// is defined anywhere yet (`WS5` adds `dataset_sla`) — unlike
    /// `last_run_at`/`freshness_lag_seconds`, no migration has made this
    /// column's `NOT NULL DEFAULT true` mean anything real, so it stays a
    /// hardcoded `None` regardless of what is stored (would otherwise
    /// report every pipeline "on SLA").
    pub sla_ok: Option<bool>,
    /// Current freshness lag in seconds, read from the stored column
    /// (`0048_pipeline_never_run.sql` made it honestly nullable): `None`
    /// until something measures it, never a fabricated `0`.
    pub freshness_lag_seconds: Option<i32>,
    /// Per-pipeline retry cap (Plan 1c / migration 0051): the count
    /// `authored_factory._op_for_pipeline` passes as
    /// `RetryPolicy.max_retries` when it builds the op. `0..=5`,
    /// default `2`; the column's CHECK constraint is the database-level
    /// safety net, the route layer's 400 is the user-facing one.
    pub max_retries: i16,
    /// What this pipeline is for, as its author described it
    /// (`0047_pipeline_description.sql`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The pipeline ids (authored `pl-…` or Dagster job names) whose
    /// successful runs must precede this one's (migration `0052`); empty
    /// for a pipeline that runs only on its own trigger. The factory's
    /// `authored__<id>_after` sensor is built only when this is non-empty.
    pub depends_on: Vec<String>,
    /// F2.3: `pipeline_definition.tenant_id` (migration `0042`),
    /// surfaced on the public type so the F2.1 scope helper in
    /// `routes::authored_pipelines` can decide access without a
    /// separate read. Skipped from the wire payload when `None` (an
    /// unassigned pipeline, the state every freshly authored row is in
    /// until `PUT /api/pipelines/{id}/tenant` is called) so the
    /// existing console contract stays bit-for-bit unchanged; the TS
    /// client would see a `tenantId: "<uuid>"` field on assigned
    /// pipelines and ignore it, matching its existing handling of
    /// every other `skip_serializing_if` field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<Uuid>,
    /// BLD-2: how fresh this pipeline's output must be (migration `0084`),
    /// derived from the `target_lag_seconds`/`target_lag_downstream`
    /// column pair. `None` = no target lag: the pipeline runs on its
    /// `schedule`/`depends_on` exactly as before.
    ///
    /// Deliberately NOT `skip_serializing_if`: the list and detail payloads
    /// report `targetLag: null` for a pipeline with no lag rather than
    /// omitting the field, so a client reads one shape on every row (the
    /// same reason `last_run_at`/`freshness_lag_seconds` report an honest
    /// `null` instead of disappearing).
    pub target_lag: Option<TargetLag>,
    /// BLD-1 / D1: `pipeline_definition.run_as` (migration `0076`), the
    /// `app_user` this pipeline reads as. The orchestrator rewrites the
    /// source `SELECT` through `sql_rewrite::enforce` as this user before
    /// it runs, so a masked column arrives masked in the target.
    ///
    /// `None` is a real state, not a placeholder: the pipeline has no
    /// author to read as and does not run (D2) until a Platform Admin
    /// assigns one. `owner` cannot stand in for it — that column is free
    /// text a human typed, never an identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_as: Option<Uuid>,
}

/// BLD-2: how fresh a pipeline's output must be (migration `0084`). The
/// wire form is plan D2's internally tagged union: `null`, or
/// `{"kind":"lag","minutes":N}` for `1..=10080` whole minutes (the floor
/// is the measured one, plan D11/R8; see
/// `routes::authored_pipelines::MIN_TARGET_LAG_MINUTES`), or
/// `{"kind":"downstream"}` for Snowflake's `DOWNSTREAM` (refresh only when
/// a pipeline that reads this one needs it).
///
/// Minutes, not seconds, because the floor is one minute and both the
/// console and the assistant speak minutes; the column stores seconds
/// (`minutes * 60`) because that is what a comparison against a duration
/// wants.
/// `BLD-25` (QA `LH-BLD-1-12`): `deny_unknown_fields` rejects misspelled keys
/// inside `targetLag` (e.g. `{"kind":"lag","minutes":15,"lagSeconds":60}` or
/// `{"kind":"downstream","minutes":15}`) instead of silently ignoring them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum TargetLag {
    /// A maximum age, in whole minutes.
    Lag {
        /// The target, in whole minutes, `1..=10080` (1 minute to 7 days;
        /// the floor is measured — plan D11/R8).
        minutes: i32,
    },
    /// Snowflake's `DOWNSTREAM`: this pipeline's own inputs decide, but a
    /// pipeline that has no target lag only refreshes when a pipeline that
    /// reads it needs the refresh.
    Downstream,
}

impl<'de> Deserialize<'de> for TargetLag {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Serde ignores unknown fields on unit variants of internally tagged
        // enums even with `deny_unknown_fields`, so deserialize through a
        // struct variant `Downstream {}` to reject extra keys on both arms.
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
        enum TargetLagWire {
            Lag { minutes: i32 },
            Downstream {},
        }
        match TargetLagWire::deserialize(deserializer)? {
            TargetLagWire::Lag { minutes } => Ok(Self::Lag { minutes }),
            TargetLagWire::Downstream {} => Ok(Self::Downstream),
        }
    }
}

impl TargetLag {
    /// The column pair this value stores: `(target_lag_seconds,
    /// target_lag_downstream)`. `Downstream` is `(None, true)`, `Lag` is
    /// `(Some(minutes * 60), false)`, and no value is
    /// `(Some(_), true)` — the table CHECK refuses that pair
    /// (`pipeline_definition_target_lag_kind_check`).
    #[must_use]
    pub fn columns(self) -> (Option<i32>, bool) {
        match self {
            Self::Lag { minutes } => {
                // `saturating_mul` on an `i64` copy keeps a caller that
                // skipped the route's 1..=10080 validation from wrapping
                // into a value the column CHECK would reject for the wrong
                // reason; the CHECK is still the real boundary.
                let seconds = i64::from(minutes).saturating_mul(60);
                let seconds = seconds.clamp(i64::from(i32::MIN), i64::from(i32::MAX));
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "clamped to the i32 range immediately above, so the cast is exact"
                )]
                (Some(seconds as i32), false)
            }
            Self::Downstream => (None, true),
        }
    }

    /// The inverse of [`Self::columns`], for reading a stored row. `None`
    /// when the row has neither: no target lag. The `(Some(_), true)` pair
    /// cannot exist (table CHECK); it is reported as `None` rather than
    /// preferring one half of a contradiction.
    #[must_use]
    pub fn from_columns(seconds: Option<i32>, downstream: bool) -> Option<Self> {
        if downstream {
            return (seconds.is_none()).then_some(Self::Downstream);
        }
        // The CHECK bounds `target_lag_seconds` to 60..604800, so the
        // division is exact whole minutes and stays inside `i32`.
        seconds.map(|seconds| Self::Lag {
            minutes: seconds / 60,
        })
    }
}

/// BLD-1 part 1 / D1: one table a pipeline reads, under the short name its
/// steps call it by.
///
/// `name` is the identifier a step names it with, so it is an `Ident` of at
/// most 48 characters (D2) — checked by the API's compiler, not here: this
/// type is the storage shape, and the store writes what the route validated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PipelineInput {
    /// The name steps read this table by (unique across inputs and steps,
    /// without regard to case — D2).
    pub name: String,
    /// Zone (`bronze`, `silver`, `gold`, …).
    pub zone: String,
    /// Table inside the zone.
    pub table: String,
}

impl PipelineInput {
    /// The `"<zone>.<table>"` location, the form `pipeline_definition.source`
    /// and every `input_tables` entry use.
    #[must_use]
    pub fn location(&self) -> String {
        format!("{}.{}", self.zone, self.table)
    }
}

/// BLD-17 D1/D2: one step of this pipeline that is also written as a table of
/// its own — `{step, zone, table}` on the wire, stored as the `published`
/// JSONB column (migration `0163`).
///
/// Every field is a plain string with `#[serde(default)]`, the same posture
/// [`PipelineStep`]'s fields take: the store holds what the route sent, and
/// the **compiler** (`lakehouse-api`'s `pipeline_compile::check_published`)
/// names the field at fault (`published[i].step`, `published[i].table`), so a
/// missing one is a 400 with a path, never serde's "body JSON is invalid".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishedStep {
    /// The name of the step this table is the result of (P1: any step except
    /// the last — the last one is the output table already).
    #[serde(default)]
    pub step: String,
    /// Zone the table lives in (`silver`, or `gold` stored as `serving` —
    /// `BLD-19`). Checked by the route with `validate_target_zone`.
    #[serde(default)]
    pub zone: String,
    /// Table inside the zone. Checked by the compiler with the output's own
    /// name rule (`BLD-21`'s `validate_target_table`).
    #[serde(default)]
    pub table: String,
}

impl PublishedStep {
    /// The `"<zone>.<table>"` location, the form `published_tables` entries
    /// take — the same shape as [`PipelineInput::location`].
    #[must_use]
    pub fn location(&self) -> String {
        format!("{}.{}", self.zone, self.table)
    }
}

/// BLD-17 P9: what a run does when a table's columns differ from the ones the
/// live table has. Stored per pipeline as `on_column_change` (migration
/// `0163`) and applied to every table the pipeline writes.
///
/// The wire spelling is the stored spelling (`fail`, `add`, `replace`); the
/// route parses it with [`Self::parse`] and refuses anything else with the
/// plan's D6 sentence, so this enum is the one place the vocabulary lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnColumnChange {
    /// Any added, removed or retyped column stops the run.
    Fail,
    /// Added columns are fine; a removed or retyped one stops the run.
    Add,
    /// The table takes whatever the last step returns — the behaviour before
    /// `BLD-17`, and the stored default for every older row (P10).
    Replace,
}

impl OnColumnChange {
    /// The stored/wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fail => "fail",
            Self::Add => "add",
            Self::Replace => "replace",
        }
    }

    /// Parse a stored/wire spelling; `None` for anything else, which the
    /// route turns into its 400.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "fail" => Some(Self::Fail),
            "add" => Some(Self::Add),
            "replace" => Some(Self::Replace),
            _ => None,
        }
    }
}

/// BLD-17 P10: the stored `on_column_change` of a row (or a version snapshot)
/// written before migration `0163` — the full-rebuild behaviour it had.
#[must_use]
fn default_on_column_change() -> String {
    OnColumnChange::Replace.as_str().to_owned()
}

/// BLD-1 part 1 / D1: one named step. A step is a table, and a later step
/// reads it by [`Self::name`].
///
/// The wire shape is D1's internally tagged union (`kind` is `"transform"`,
/// `"sql"` — or, since BLD-16 / J1, `"join"`, `"aggregate"` or `"filter"`),
/// so one type carries both the API body and the stored `steps` JSONB column
/// and no second mapping can drift.
///
/// J2: the new kinds' fields are strings and lists of strings, exactly as
/// `transforms` is, and every field has `#[serde(default)]` — the store holds
/// what the route sent, and the **compiler** (`lakehouse-api`'s
/// `pipeline_forms`) parses each field into a checked value and refuses it
/// with a path (D7), so a missing or wrong field is a 400 naming
/// `steps[i].<field>`, never serde's "body JSON is invalid".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PipelineStep {
    /// The five existing operations, applied to one input or earlier step.
    Transform {
        /// The step's name; later steps read it by this.
        name: String,
        /// The input or earlier step this reads.
        reads: String,
        /// Grammar-validated transform strings, in the order they run.
        #[serde(default)]
        transforms: Vec<String>,
    },
    /// One `SELECT` over the inputs and earlier steps (D5).
    Sql {
        /// The step's name; later steps read it by this.
        name: String,
        /// The SQL as written; the compiler checks it (D5).
        sql: String,
    },
    /// BLD-16 / J1, J3: a join of two inputs or earlier steps on one or more
    /// equality pairs, projecting the listed output columns.
    Join {
        /// The step's name; later steps read it by this.
        name: String,
        /// The input or earlier step on the left side.
        #[serde(default)]
        left: String,
        /// The input or earlier step on the right side.
        #[serde(default)]
        right: String,
        /// `inner`, `left`, `right` or `full`.
        #[serde(rename = "joinType", default)]
        join_type: String,
        /// 1 to 10 equality pairs, checked by the API's compiler (J2).
        #[serde(default)]
        on: Vec<JoinPair>,
        /// 1 to 300 output columns, checked by the API's compiler (J2).
        #[serde(default)]
        columns: Vec<JoinColumn>,
    },
    /// BLD-16 / J1, J4: group by columns and measures over one input or
    /// earlier step, with optional `having` conditions on the result.
    Aggregate {
        /// The step's name; later steps read it by this.
        name: String,
        /// The input or earlier step this reads.
        #[serde(default)]
        reads: String,
        /// 0 to 20 columns to group by.
        #[serde(rename = "groupBy", default)]
        group_by: Vec<String>,
        /// 0 to 50 measures; at least one of `groupBy`/`measures` is needed.
        #[serde(default)]
        measures: Vec<Measure>,
        /// `all` or `any`; empty means `all` (J2).
        #[serde(
            rename = "havingMatch",
            default,
            skip_serializing_if = "String::is_empty"
        )]
        having_match: String,
        /// 0 to 20 conditions on the group columns and measures.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        having: Vec<StepCondition>,
    },
    /// BLD-16 / J1, J5: keep the rows of one input or earlier step that meet
    /// all — or any — of the conditions.
    Filter {
        /// The step's name; later steps read it by this.
        name: String,
        /// The input or earlier step this reads.
        #[serde(default)]
        reads: String,
        /// `all` or `any`; empty means `all` (J2).
        #[serde(rename = "match", default)]
        match_mode: String,
        /// 1 to 20 conditions, checked by the API's compiler (J2).
        #[serde(default)]
        conditions: Vec<StepCondition>,
    },
}

/// BLD-16 / J2: one equality pair a join matches on — `left` is a column of
/// the join's left side, `right` of its right side.
///
/// The fields are strings on purpose: the store holds what the route sent,
/// and the compiler (`lakehouse-api`'s `pipeline_forms`) parses each into a
/// checked value and refuses it with a path (`steps[i].on[j]`), so a missing
/// or wrong field is a 400 that names it, never serde's "body JSON is
/// invalid" (D7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JoinPair {
    /// The left side's column.
    #[serde(default)]
    pub left: String,
    /// The right side's column.
    #[serde(default)]
    pub right: String,
}

/// BLD-16 / J2: one output column of a join — a column of one side, under an
/// optional output name that defaults to `column`.
///
/// Strings for the same reason as [`JoinPair`]: the compiler checks and names
/// the field at fault (`steps[i].columns[j]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JoinColumn {
    /// `left` or `right`.
    #[serde(default)]
    pub side: String,
    /// The side's column.
    #[serde(default)]
    pub column: String,
    /// The output name; empty means `column`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
}

/// BLD-16 / J2: one condition of a filter or a `having`: a column, one of the
/// six operators the transform grammar allows, and a value compared as
/// `ClickHouse` compares a column with a string literal.
///
/// Strings for the same reason as [`JoinPair`]: the compiler checks and names
/// the field at fault (`steps[i].conditions[j]`, `steps[i].having[j]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepCondition {
    /// The column being compared.
    #[serde(default)]
    pub column: String,
    /// One of `= != < > <= >=`.
    #[serde(default)]
    pub operator: String,
    /// At most 1,000 characters, compared as text.
    #[serde(default)]
    pub value: String,
}

/// BLD-16 / J2: one measure of an aggregate: a function, its optional column
/// (empty only for `count`), and the output name.
///
/// Strings for the same reason as [`JoinPair`]: the compiler checks and names
/// the field at fault (`steps[i].measures[j]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Measure {
    /// `count`, `countDistinct`, `sum`, `avg`, `min` or `max`.
    #[serde(default)]
    pub function: String,
    /// The column; empty only for `count`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub column: String,
    /// The output name, which may not be a column the step reads (F2).
    #[serde(default)]
    pub name: String,
}

impl PipelineStep {
    /// The step's name, whichever kind it is.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Transform { name, .. }
            | Self::Sql { name, .. }
            | Self::Join { name, .. }
            | Self::Aggregate { name, .. }
            | Self::Filter { name, .. } => name,
        }
    }

    /// Whether this step is a `transform` step (a `false` answer means SQL).
    #[must_use]
    pub fn is_transform(&self) -> bool {
        matches!(self, Self::Transform { .. })
    }
}

/// The tables a pipeline reads (BLD-1 part 1 / D11, D11a): its
/// `input_tables`, or — for a row that predates migration `0140` and was never
/// backfilled — its `source`, which is the answer every reader gave before.
///
/// One rule, called by every reader, so "a pipeline with no `input_tables`"
/// cannot mean two different things in two places.
#[must_use]
pub fn input_tables_of(pipeline: &Pipeline) -> Vec<String> {
    input_tables_or_source(&pipeline.input_tables, &pipeline.source)
}

/// [`input_tables_of`] for a row read as columns rather than as a
/// [`Pipeline`] (the cycle walk reads `input_tables` and `source` in one
/// query).
#[must_use]
pub fn input_tables_or_source(input_tables: &[String], source: &str) -> Vec<String> {
    if input_tables.is_empty() {
        vec![source.to_owned()]
    } else {
        input_tables.to_vec()
    }
}

/// What one definition writes into the three legacy columns (D3, D13).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefinitionColumns {
    /// `pipeline_definition.source`: the FIRST input's location.
    pub source: String,
    /// `pipeline_definition.transforms`: the transforms of a pipeline that is
    /// one input and at most one `transform` step; empty otherwise (D3).
    pub transforms: Vec<String>,
    /// `pipeline_definition.input_tables`: every input's location, in order
    /// (D11, the target-lag readers).
    pub input_tables: Vec<String>,
    /// BLD-17 D1: `pipeline_definition.published_tables`: every published
    /// step's location, in the order the steps are published (P8's readers).
    pub published_tables: Vec<String>,
}

/// BLD-1 part 1 / D3 + D13: the ONE place `source`, `transforms` and
/// `input_tables` are derived from a definition — and, since `BLD-17` D1,
/// `published_tables` from the published list.
///
/// Every write path calls this, so the legacy columns cannot describe a
/// different pipeline than `inputs`/`steps` do, and `published_tables` cannot
/// describe a different set of tables than `published` does. `transforms` is
/// deliberately narrow (one input, at most one `transform` step): it is the
/// field the pre-BLD-1 console and orchestrator read, and a wrong non-empty
/// value there would make them run part of a multi-step pipeline as if it were
/// the whole.
#[must_use]
pub fn definition_columns(
    inputs: &[PipelineInput],
    steps: &[PipelineStep],
    published: &[PublishedStep],
) -> DefinitionColumns {
    let source = inputs
        .first()
        .map(PipelineInput::location)
        .unwrap_or_default();
    let transforms = match (inputs, steps) {
        ([_one], []) => Vec::new(),
        ([_one], [PipelineStep::Transform { transforms, .. }]) => transforms.clone(),
        _ => Vec::new(),
    };
    DefinitionColumns {
        source,
        transforms,
        input_tables: inputs.iter().map(PipelineInput::location).collect(),
        published_tables: published.iter().map(PublishedStep::location).collect(),
    }
}

/// BLD-1 part 1 / D3: today's three fields as D1's shape — one input named
/// after the table (`input_1` when that is not a usable name), and, when
/// there are transforms, one `transform` step named `transformed`
/// (`transformed_1` when the input took that name).
///
/// This is the same rule migration `0140` backfills every existing row with;
/// the migration's two SQL functions exist so the two answers can be compared
/// rather than merely claimed to agree.
#[must_use]
pub fn legacy_definition(
    source_zone: &str,
    source_table: &str,
    transforms: &[String],
) -> (Vec<PipelineInput>, Vec<PipelineStep>) {
    let name = if legacy_name_is_usable(source_table) {
        source_table.to_owned()
    } else {
        "input_1".to_owned()
    };
    let input = PipelineInput {
        name: name.clone(),
        zone: source_zone.to_owned(),
        table: source_table.to_owned(),
    };
    if transforms.is_empty() {
        return (vec![input], Vec::new());
    }
    // BLD-1 part 1 review R1-B4: D2's names are unique without regard to
    // case, so an input called `Transformed` would collide with a step named
    // `transformed` and the compiler would refuse a pipeline that used to
    // run. The suffix is chosen the way migration `0140` chooses it.
    let step_name = if name.eq_ignore_ascii_case("transformed") {
        "transformed_1"
    } else {
        "transformed"
    };
    (
        vec![input],
        vec![PipelineStep::Transform {
            name: step_name.to_owned(),
            reads: name,
            transforms: transforms.to_vec(),
        }],
    )
}

/// D2's name rule, as a predicate: an [`crate::pipelines::PipelineInput`]'s
/// table name is usable as an input name when it is a legal `Ident` of at
/// most 48 characters that does not start with `__`.
#[must_use]
fn legacy_name_is_usable(candidate: &str) -> bool {
    candidate.len() <= 48
        && !candidate.starts_with("__")
        && lakehouse_core::ident::Ident::new(candidate).is_ok()
}

/// BLD-1 part 1 / D13: the inputs and steps a version snapshot replays.
///
/// A snapshot written before this change has no `inputs`/`steps`, so it is
/// turned into D1's shape by [`legacy_definition`] — exactly the rule the
/// migration used for the live rows, so restoring an old version reproduces
/// what that version's pipeline was.
#[must_use]
pub fn snapshot_definition(
    snapshot: &PipelineDefinitionSnapshot,
) -> (Vec<PipelineInput>, Vec<PipelineStep>) {
    if snapshot.inputs.is_empty() {
        return legacy_definition(
            &snapshot.source_zone,
            &snapshot.source_table,
            &snapshot.transforms,
        );
    }
    (snapshot.inputs.clone(), snapshot.steps.clone())
}

/// The full stored shape of an authored pipeline's definition, returned by
/// `GET /api/pipelines/{id}` as `definition` (Correction 5 in this task's
/// plan doc — the grand plan named this type without defining it).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthoredDefinition {
    /// BLD-1 part 1 / D1: the tables this pipeline reads, by short name.
    ///
    /// Every row has at least one (the API refuses fewer); the field is a
    /// list rather than an `Option` so the wire shape is one shape.
    pub inputs: Vec<PipelineInput>,
    /// BLD-1 part 1 / D1: the named steps, in the order they run; the last
    /// one is the output.
    pub steps: Vec<PipelineStep>,
    /// BLD-17 D2: the steps this pipeline also writes as tables of their own
    /// (migration `0163`), in the order the route stored them.
    pub published: Vec<PublishedStep>,
    /// BLD-17 P9/D2: `"fail"`, `"add"` or `"replace"` — what a run does when
    /// a table's columns change. Read verbatim from the column, whose CHECK
    /// keeps it one of the three.
    pub on_column_change: String,
    /// Source zone (e.g. `"bronze"`). The first input's, kept for every
    /// caller that predates `inputs` (D3).
    pub source_zone: String,
    /// Source table.
    pub source_table: String,
    /// Column an incremental read watermarks on, if any.
    pub incremental_column: Option<String>,
    /// Grammar-validated transform steps, in the order they run.
    pub transforms: Vec<String>,
    /// Whether file-based incremental capture is enabled.
    pub fbic_enabled: bool,
    /// BLD-12 (migration `0156`): how an incremental run materializes —
    /// `"append"` (watermark append) or `"partition_replace"` (time-window
    /// partition replace). Always `"append"` for a batch pipeline.
    pub incremental_strategy: String,
    /// BLD-12 (migration `0156`): partition granularity of a
    /// `partition_replace` target — `"day"` or `"month"`. Always `"day"` for
    /// an append or batch pipeline.
    pub partition_granularity: String,
    /// BLD-12 (migration `0156`): hours of lookback before a partition's
    /// lower bound, `0..=720`. Always `0` unless `partition_replace` is used.
    pub lookback_hours: i32,
    /// Target zone.
    pub target_zone: String,
    /// Target table.
    pub target_table: String,
    /// Ingress connector id, if any.
    pub connector_id: Option<String>,
    /// Per-pipeline retry cap (`Pipeline::max_retries`, migration 0051):
    /// passed to `authored_factory._op_for_pipeline` so the built op's
    /// `RetryPolicy.max_retries` overrides the count of
    /// `op_metadata.DEFAULT_RETRY_POLICY` while keeping its delay,
    /// backoff and jitter.
    pub max_retries: i16,
}

#[derive(Debug, FromRow)]
struct PipelineRow {
    id: String,
    name: String,
    kind: String,
    status: String,
    /// BLD-12 (migration `0156`): the four materialization fields, read on
    /// every pipeline row so list/detail/report the real configuration.
    incremental_column: Option<String>,
    incremental_strategy: String,
    partition_granularity: String,
    lookback_hours: i32,
    owner: String,
    source: String,
    target: String,
    connector_id: Option<String>,
    source_asset_id: Option<String>,
    target_asset_id: Option<String>,
    schedule: String,
    last_run_at: Option<OffsetDateTime>,
    next_run_at: Option<OffsetDateTime>,
    freshness_lag_seconds: Option<i32>,
    max_retries: i16,
    description: Option<String>,
    depends_on: Vec<String>,
    /// F2.3: `pipeline_definition.tenant_id` (migration `0042`), read
    /// on every `PipelineRow` query so the F2.1 scope helper can match
    /// the row's tenant against the caller's resolved tenant without a
    /// separate read. Kept on the private row even though the public
    /// `Pipeline` type does not expose it — the per-row scope check
    /// needs the value, but exposing it on the public type would be a
    /// new wire field that no current caller wants.
    tenant_id: Option<Uuid>,
    /// BLD-2 (migration `0084`): the two columns behind
    /// [`Pipeline::target_lag`]. Read raw and combined by
    /// [`TargetLag::from_columns`] so no row shape has to know the wire
    /// union.
    target_lag_seconds: Option<i32>,
    target_lag_downstream: bool,
    /// BLD-1 part 1 / D11: every input's location, read for the target-lag
    /// readers.
    input_tables: Vec<String>,
    /// BLD-17 P8: every published step's location (migration `0163`), read
    /// for the same readers so a pipeline reading a published table is
    /// downstream of the pipeline that writes it.
    published_tables: Vec<String>,
    /// BLD-1 / D1: `pipeline_definition.run_as` (migration `0076`), read
    /// here so the `runnable`/`compile` paths can decide whether this
    /// pipeline has an author at all without a separate read.
    run_as: Option<Uuid>,
}

/// A row shape for [`get_definition`], carrying the three columns migration
/// `0036` added (`incremental_column`/`fbic_enabled`/`transforms`) plus the
/// `source`/`target` this function splits back into zone/table pairs.
#[derive(Debug, FromRow)]
struct DefinitionRow {
    source: String,
    target: String,
    incremental_column: Option<String>,
    /// BLD-12 (migration `0156`), read by `get_definition` so the orchestrator
    /// gets the materialization config next to the compiled statement.
    incremental_strategy: String,
    partition_granularity: String,
    lookback_hours: i32,
    transforms: serde_json::Value,
    /// BLD-1 part 1 / D1: the stored shape (migration `0140`). Decoded by
    /// [`get_definition`], which falls back to [`legacy_definition`] for a
    /// row that predates the columns and was not backfilled for some reason.
    inputs: serde_json::Value,
    steps: serde_json::Value,
    /// BLD-17 D1/D2: the published list and the column-change choice
    /// (migration `0163`), read so the definition the console, the compiler
    /// and the orchestrator share one stored answer.
    published: serde_json::Value,
    on_column_change: String,
    fbic_enabled: bool,
    connector_id: Option<String>,
    max_retries: i16,
}

impl From<PipelineRow> for Pipeline {
    fn from(row: PipelineRow) -> Self {
        Self {
            id: row.id,
            name: row.name,
            kind: row.kind,
            status: row.status,
            incremental_column: row.incremental_column,
            incremental_strategy: row.incremental_strategy.clone(),
            partition_granularity: row.partition_granularity.clone(),
            lookback_hours: row.lookback_hours,
            owner: row.owner,
            source: row.source,
            input_tables: row.input_tables,
            published_tables: row.published_tables,
            target: row.target,
            connector_id: row.connector_id,
            source_asset_id: row.source_asset_id,
            target_asset_id: row.target_asset_id,
            schedule: row.schedule,
            // `last_run_at`/`freshness_lag_seconds` are read for real:
            // `0048_pipeline_never_run.sql` dropped their `NOT NULL
            // DEFAULT` (`now()` / `0`, `0007_pipelines.sql`), so a `NULL`
            // here is now an honest "never ran" / "never measured", not a
            // fabricated placeholder to hide. `sla_ok` is NOT read — no
            // migration has touched its `NOT NULL DEFAULT true`, so every
            // row would report "on SLA" — it stays a hardcoded `None`
            // until `WS5`'s `dataset_sla` gives it real meaning.
            last_run_at: row.last_run_at.map(iso_millis),
            next_run_at: row.next_run_at.map(iso_millis),
            sla_ok: None,
            freshness_lag_seconds: row.freshness_lag_seconds,
            max_retries: row.max_retries,
            description: row.description,
            depends_on: row.depends_on,
            // F2.3: copy the live row's `tenant_id` onto the public
            // `Pipeline` so the F2.1 scope helper can match without a
            // separate read. `None` keeps the wire payload identical
            // to the pre-F2.3 shape (see `tenant_id`'s `skip_serializing_if`
            // on the struct).
            tenant_id: row.tenant_id,
            // BLD-2: the two stored columns become one wire value here,
            // the only place that knows the pair means a union.
            target_lag: TargetLag::from_columns(row.target_lag_seconds, row.target_lag_downstream),
            // BLD-1 / D1: copied from the same row so the enforce route
            // reads the author off the pipeline it already loaded.
            run_as: row.run_as,
        }
    }
}

const PIPELINE_COLUMNS: &str = "id, name, kind, status, owner, source, target, connector_id, \
     source_asset_id, target_asset_id, schedule, last_run_at, next_run_at, \
freshness_lag_seconds, max_retries, description, depends_on, tenant_id, \
     target_lag_seconds, target_lag_downstream, input_tables, run_as, \
     incremental_column, incremental_strategy, partition_granularity, lookback_hours, \
     published_tables";

/// Same column set as [`PIPELINE_COLUMNS`], qualified with `p.` for queries
/// that join `pipeline_definition p` with another table carrying overlapping
/// column names (e.g. `pipeline_lag_state.tenant_id`).
const PIPELINE_COLUMNS_QUALIFIED: &str = "p.id, p.name, p.kind, p.status, p.owner, p.source, \
     p.target, p.connector_id, p.source_asset_id, p.target_asset_id, p.schedule, \
     p.last_run_at, p.next_run_at, p.freshness_lag_seconds, p.max_retries, p.description, \
     p.depends_on, p.tenant_id, p.target_lag_seconds, p.target_lag_downstream, \
     p.input_tables, p.run_as, p.incremental_column, p.incremental_strategy, \
     p.partition_granularity, p.lookback_hours, p.published_tables";

/// `RETURNING` clause for the transactional `create_pipeline` /
/// `update_pipeline` / `delete_pipeline`-read paths. Wider than
/// [`PIPELINE_COLUMNS`] so the snapshot (`incremental_column` /
/// `transforms` / `fbic_enabled` / `published` / `on_column_change`) can be
/// built from the same row that the `Pipeline` result is built from, keeping
/// the two shapes from drifting.
const FULL_PIPELINE_COLUMNS: &str = "id, name, kind, status, owner, source, target, connector_id, \
     source_asset_id, target_asset_id, schedule, last_run_at, next_run_at, \
freshness_lag_seconds, max_retries, description, depends_on, incremental_column, \
     transforms, inputs, steps, fbic_enabled, tenant_id, target_lag_seconds, \
     target_lag_downstream, input_tables, published_tables, published, \
     on_column_change, run_as, \
     incremental_strategy, partition_granularity, lookback_hours";

/// The full editable state of a pipeline at one point in time. Persisted
/// to `pipeline_definition_version.snapshot` (migration `0053`) inside
/// the same transaction as the matching `created`/`updated`/`restored`/
/// `deleted` row write, so a `created`/`updated`/`restored` snapshot is
/// the POST-write row and a `deleted` snapshot is the pre-delete row.
///
/// Mirrors the editable shape `UpdatePipelineInput` carries — minus
/// `name` and `status`, which the input does not own — plus `name` and
/// `status` from the post-write row. A future restore route rebuilds an
/// `UpdatePipelineInput` from this shape (name and status are not
/// editable, so they are not restored; the live row's name and status
/// survive).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PipelineDefinitionSnapshot {
    /// `pipeline_definition.kind`.
    pub kind: String,
    /// BLD-1 part 1 / D1: the definition's inputs. `#[serde(default)]` so a
    /// snapshot written before migration `0140` still reads; D3's rule turns
    /// the empty list back into one input when it is restored
    /// ([`snapshot_definition`]).
    #[serde(default)]
    pub inputs: Vec<PipelineInput>,
    /// BLD-1 part 1 / D1: the definition's steps. Same default as
    /// [`Self::inputs`], and for the same reason.
    #[serde(default)]
    pub steps: Vec<PipelineStep>,
    /// BLD-17 D1/D3: the published steps this version wrote as tables of
    /// their own. `#[serde(default)]` so a snapshot written before migration
    /// `0163` restores to "publishes nothing", which is what that version
    /// did.
    #[serde(default)]
    pub published: Vec<PublishedStep>,
    /// BLD-17 P9/D3: the column-change choice of this version.
    /// `#[serde(default = "default_on_column_change")]` — `"replace"`, the
    /// behaviour before `0163`, never `""`: an old snapshot restores to the
    /// run-as-before choice (P10).
    #[serde(default = "default_on_column_change")]
    pub on_column_change: String,
    /// `pipeline_definition.source` split on the first `.`.
    pub source_zone: String,
    /// `pipeline_definition.source` split on the first `.`.
    pub source_table: String,
    /// `pipeline_definition.incremental_column` (migration `0036`).
    pub incremental_column: Option<String>,
    /// BLD-12 (migration `0156`): `#[serde(default)]` so a snapshot written
    /// before the migration still restores to the full-rebuild behaviour.
    #[serde(default = "default_incremental_strategy")]
    pub incremental_strategy: String,
    /// BLD-12 (migration `0156`), same defaulting rule as above.
    #[serde(default = "default_partition_granularity")]
    pub partition_granularity: String,
    /// BLD-12 (migration `0156`), same defaulting rule as above.
    #[serde(default)]
    pub lookback_hours: i32,
    /// `pipeline_definition.transforms` decoded from `jsonb`.
    pub transforms: Vec<String>,
    /// `pipeline_definition.fbic_enabled` (migration `0036`).
    pub fbic_enabled: bool,
    /// `pipeline_definition.target` split on the first `.`.
    pub target_zone: String,
    /// `pipeline_definition.target` split on the first `.`.
    pub target_table: String,
    /// `pipeline_definition.schedule`.
    pub schedule: String,
    /// `pipeline_definition.owner`.
    pub owner: String,
    /// `pipeline_definition.description` (migration `0047`).
    pub description: Option<String>,
    /// `pipeline_definition.max_retries` (migration `0051`).
    pub max_retries: i16,
    /// `pipeline_definition.depends_on` (migration `0052`).
    pub depends_on: Vec<String>,
    /// `pipeline_definition.name`. Read from the post-write row; not
    /// part of `UpdatePipelineInput`, so the restore route does not
    /// write it back.
    pub name: String,
    /// `pipeline_definition.status`. Same posture as `name`.
    pub status: String,
}

/// Metadata-only entry of `pipeline_definition_version`, returned by
/// `list_definition_versions` and the list half of the version-history
/// routes. Does NOT carry `snapshot` — the list payload is small enough
/// to render without per-row payloads, and the route's two-list shape
/// (newest-first metadata, then a per-version snapshot get) is the
/// diff-friendly contract a future UI reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PipelineVersionMeta {
    /// `pipeline_definition_version.version` (1-based, gap-free per
    /// `pipeline_id`).
    pub version: i32,
    /// `"created" | "updated" | "restored" | "deleted" | "baseline"` —
    /// fixed vocabulary from migration `0071`'s CHECK constraint. The
    /// fifth value, `"baseline"`, is the migration-`0071` backfill's own
    /// marker; a row's `baseline` event is by construction a synthetic
    /// insert (no real create/update/restore/delete path writes it).
    pub event: String,
    /// `pipeline_definition_version.changed_by` — `principal.id.uuid()`
    /// from the route, `None` when no principal was present (the
    /// `baseline` backfill rows fall into this branch — there is no
    /// recorded principal to attribute them to).
    pub changed_by: Option<Uuid>,
    /// `pipeline_definition_version.changed_at`, ISO 8601 milliseconds.
    pub changed_at: String,
    /// BLD-30 (QA `LH-BLD-15-04` finding 2): for a `restored` row, the
    /// version whose snapshot was replayed. `None` for every other event
    /// and for a `restored` row written before migration `0170` — the
    /// source version of those is not knowable, and inventing one would
    /// be a fabricated history.
    pub restored_from_version: Option<i32>,
    /// `pipeline_definition_version.tenant_id` — the live row's
    /// `tenant_id` at the moment the version was stamped, copied into
    /// the version row so the per-version scope check (PR #59 review
    /// F2.1) does not need to re-join `pipeline_definition` (and so
    /// it still works for a deleted pipeline, whose live row is gone
    /// by design — see migration `0053`'s "Why no foreign key"
    /// comment). `None` for a row whose live pipeline has been
    /// reassigned since the version was written: the version row
    /// stays on the tenant that owned the pipeline at write time,
    /// exactly the same immutable-history contract `0053`'s "no
    /// foreign key" choice buys for `pipeline_id` itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<Uuid>,
}

#[derive(Debug, FromRow)]
struct VersionRow {
    version: i32,
    event: String,
    changed_by: Option<Uuid>,
    changed_at: OffsetDateTime,
    restored_from_version: Option<i32>,
    tenant_id: Option<Uuid>,
}

impl From<VersionRow> for PipelineVersionMeta {
    fn from(row: VersionRow) -> Self {
        Self {
            version: row.version,
            event: row.event,
            changed_by: row.changed_by,
            changed_at: iso_millis(row.changed_at),
            restored_from_version: row.restored_from_version,
            tenant_id: row.tenant_id,
        }
    }
}

/// Insert a single `pipeline_definition_version` row inside an existing
/// transaction. Every `created`/`updated`/`restored`/`deleted` event is
/// written this way — the same transaction holds the matching live
/// write, so a snapshot can never appear without its live write (or
/// vice versa). `version` is computed inside this call from the
/// `MAX(version)` for `pipeline_id`, so the first row for a pipeline
/// (whether `created` or the `baseline` migration backfill that
/// precedes this function's callers) is `1`, and every subsequent event
/// is one greater than the last.
///
/// `event` is one of `"created"`, `"updated"`, `"restored"`,
/// `"deleted"`; the migration's CHECK constraint is the database-level
/// guard, this caller's contract. `changed_by` is bound verbatim and
/// may be `None`. `restored_from_version` is the source version of a
/// `"restored"` row (BLD-30) and `None` for every other event — a
/// `"restored"` row without one is history from before migration `0170`,
/// whose source is not knowable. `tenant_id` is the live
/// `pipeline_definition.tenant_id` at the moment of the write, copied
/// verbatim so a per-version scope check does not have to re-join
/// `pipeline_definition` (and works for a deleted pipeline, whose live
/// row is gone). Pass `None` only from the `baseline` backfill migration
/// itself; every other write path always has a live row to read from.
///
/// # Errors
///
/// Returns [`StoreError::Serialization`] when `snapshot` cannot be
/// encoded into JSON — a programmer-error class (this crate owns the
/// type), classified as `Unknown` -> 500 by [`crate::error::StoreError`],
/// and never leaks serde's column/line fragments. Returns
/// [`StoreError::Database`] for any other failure.
async fn insert_definition_version(
    tx: &mut sqlx::PgConnection,
    pipeline_id: &str,
    snapshot: &PipelineDefinitionSnapshot,
    event: &str,
    changed_by: Option<Uuid>,
    tenant_id: Option<Uuid>,
    restored_from_version: Option<i32>,
) -> Result<(), StoreError> {
    // F2.10 (PR #59 review): `to_value(snapshot).unwrap_or(Value::Null)`
    // used to silently write JSON `null` when the encode failed. A
    // `PipelineDefinitionSnapshot` is a Rust struct this crate owns and
    // controls, so a failure to encode is a `Version::new_v4`-class bug,
    // not a caller-facing input error. Propagate it as a typed
    // `StoreError::Serialization` (500, classified, never leaks serde
    // text) so the row never gets a NULL snapshot — and the bug stops
    // being a silent corruption.
    let snapshot_value = serde_json::to_value(snapshot)?;
    // F2.10 (PR #59 review): `.fetch_one` + `let _ = row;` used to be
    // the cheap way to assert the INSERT happened without consuming a
    // RETURNING column. `fetch_one` returns at most one row anyway, so
    // the post-bind check was double bookkeeping — `.execute` makes the
    // single success criterion (rows_affected == 1) explicit, which is
    // the test `VersionRowWasInserted` (F2.10 NIT) pins at the
    // database boundary.
    let result = sqlx::query(
        "INSERT INTO pipeline_definition_version \
            (pipeline_id, version, snapshot, event, changed_by, tenant_id, \
             restored_from_version) \
         SELECT $1, COALESCE(MAX(version), 0) + 1, $2, $3, $4, $5, $6 \
           FROM pipeline_definition_version WHERE pipeline_id = $1",
    )
    .bind(pipeline_id)
    .bind(snapshot_value)
    .bind(event)
    .bind(changed_by)
    .bind(tenant_id)
    .bind(restored_from_version)
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() != 1 {
        // A zero-rows insert cannot happen for this query (the SELECT
        // is over a `WHERE pipeline_id = $1` predicate that matches
        // either 0 or >= 1 row, and `COALESCE(MAX(version), 0) + 1` is
        // defined on both). Treat the unexpected shape as a database
        // failure so the caller still gets the right status.
        return Err(StoreError::Database(sqlx::Error::RowNotFound));
    }
    Ok(())
}

/// Every column the snapshot needs, plus the columns [`Pipeline`] needs
/// to construct its return value. `RETURNING` clauses that build both
/// the live row and the version snapshot use this row, never
/// [`PipelineRow`], so the two shapes cannot drift.
#[derive(Debug, FromRow)]
struct FullPipelineRow {
    id: String,
    name: String,
    kind: String,
    status: String,
    owner: String,
    source: String,
    target: String,
    connector_id: Option<String>,
    source_asset_id: Option<String>,
    target_asset_id: Option<String>,
    schedule: String,
    last_run_at: Option<OffsetDateTime>,
    next_run_at: Option<OffsetDateTime>,
    freshness_lag_seconds: Option<i32>,
    max_retries: i16,
    description: Option<String>,
    depends_on: Vec<String>,
    incremental_column: Option<String>,
    /// BLD-12 (migration `0156`): the snapshot and the live `Pipeline` both
    /// carry these, so they are read from the same `RETURNING` row.
    incremental_strategy: String,
    partition_granularity: String,
    lookback_hours: i32,
    transforms: serde_json::Value,
    /// BLD-1 part 1 / D13: the stored shape, read here so the version
    /// snapshot carries it and a restore replays what that version was.
    inputs: serde_json::Value,
    /// See [`Self::inputs`].
    steps: serde_json::Value,
    fbic_enabled: bool,
    /// F2.3: `pipeline_definition.tenant_id` (migration `0042`), read
    /// here so the create/update/restore write paths can copy it onto
    /// the new `pipeline_definition_version` row in the same
    /// transaction. Kept on the row even though the public `Pipeline`
    /// type does not expose it: the per-version scope check needs the
    /// value, and threading it as a separate query at write time would
    /// race against the live row's own tenant reassignment.
    tenant_id: Option<Uuid>,
    /// BLD-2 (migration `0084`); see [`PipelineRow`]'s own doc comment on
    /// the same pair.
    target_lag_seconds: Option<i32>,
    target_lag_downstream: bool,
    /// BLD-1 part 1 / D11: every input's location (migration `0140`).
    input_tables: Vec<String>,
    /// BLD-17 P8: every published step's location (migration `0163`), on the
    /// `RETURNING` row so the public `Pipeline` and the version snapshot both
    /// read the set the write just stored.
    published_tables: Vec<String>,
    /// BLD-17 D1: the `published` list itself, read here so the version
    /// snapshot carries it (a restore replays what that version published)
    /// and so `Pipeline::from` has nothing to guess.
    published: serde_json::Value,
    /// BLD-17 P9: the stored `on_column_change`; the snapshot needs it too,
    /// for the same reason as [`Self::published`].
    on_column_change: String,
    /// BLD-1 / D1: `pipeline_definition.run_as` (migration `0076`), read
    /// here so the create path can return the author it actually stored
    /// from the same `RETURNING` that built the `Pipeline`, instead of
    /// echoing back the value it hoped to write.
    run_as: Option<Uuid>,
}

impl From<FullPipelineRow> for Pipeline {
    fn from(row: FullPipelineRow) -> Self {
        Self {
            id: row.id,
            name: row.name,
            kind: row.kind,
            status: row.status,
            incremental_column: row.incremental_column,
            incremental_strategy: row.incremental_strategy.clone(),
            partition_granularity: row.partition_granularity.clone(),
            lookback_hours: row.lookback_hours,
            owner: row.owner,
            source: row.source,
            input_tables: row.input_tables,
            published_tables: row.published_tables,
            target: row.target,
            connector_id: row.connector_id,
            source_asset_id: row.source_asset_id,
            target_asset_id: row.target_asset_id,
            schedule: row.schedule,
            last_run_at: row.last_run_at.map(iso_millis),
            next_run_at: row.next_run_at.map(iso_millis),
            sla_ok: None,
            freshness_lag_seconds: row.freshness_lag_seconds,
            max_retries: row.max_retries,
            description: row.description,
            depends_on: row.depends_on,
            // F2.3 (PR #59 review): the row's `tenant_id` is the
            // per-version scope the version-history endpoints filter on;
            // it stays on `Pipeline` (with `skip_serializing_if =
            // "Option::is_none"`) so the wire shape is unchanged for
            // every pre-0055 caller.
            tenant_id: row.tenant_id,
            // BLD-2: the two stored columns become one wire value here,
            // the only place that knows the pair means a union.
            target_lag: TargetLag::from_columns(row.target_lag_seconds, row.target_lag_downstream),
            // BLD-1 / D1: `run_as` is NOT part of
            // `PipelineDefinitionSnapshot` on purpose — D1 says updating or
            // restoring a definition must not change who it reads as, so
            // there is nothing for a snapshot to restore here.
            run_as: row.run_as,
        }
    }
}

impl TryFrom<&FullPipelineRow> for PipelineDefinitionSnapshot {
    type Error = StoreError;

    /// BLD-1 part 1 review R1-B5: this used `From` with `unwrap_or_default()`
    /// on three columns, so a snapshot written for an unreadable row recorded
    /// an EMPTY definition — which a restore would then write back. It fails
    /// closed instead, with [`StoreError::CorruptDefinition`] (through the
    /// `serde_json::Error` conversion).
    fn try_from(row: &FullPipelineRow) -> Result<Self, StoreError> {
        let (source_zone, source_table) = split_zone_table(&row.source);
        let (target_zone, target_table) = split_zone_table(&row.target);
        let transforms: Vec<String> = serde_json::from_value(row.transforms.clone())
            .map_err(|_| StoreError::CorruptDefinition)?;
        // BLD-1 part 1 / D13: the snapshot carries the new shape, decoded
        // from the same row that produced the legacy fields, so the two
        // cannot describe different pipelines.
        let inputs: Vec<PipelineInput> = serde_json::from_value(row.inputs.clone())
            .map_err(|_| StoreError::CorruptDefinition)?;
        let steps: Vec<PipelineStep> =
            serde_json::from_value(row.steps.clone()).map_err(|_| StoreError::CorruptDefinition)?;
        // BLD-17 D1: the snapshot carries the published list too, decoded from
        // the same row that produced everything else — a version a restore
        // replays publishes exactly what that version published.
        let published: Vec<PublishedStep> = serde_json::from_value(row.published.clone())
            .map_err(|_| StoreError::CorruptDefinition)?;
        Ok(Self {
            kind: row.kind.clone(),
            inputs,
            steps,
            published,
            on_column_change: row.on_column_change.clone(),
            source_zone,
            source_table,
            incremental_column: row.incremental_column.clone(),
            incremental_strategy: row.incremental_strategy.clone(),
            partition_granularity: row.partition_granularity.clone(),
            lookback_hours: row.lookback_hours,
            transforms,
            fbic_enabled: row.fbic_enabled,
            target_zone,
            target_table,
            schedule: row.schedule.clone(),
            owner: row.owner.clone(),
            description: row.description.clone(),
            max_retries: row.max_retries,
            depends_on: row.depends_on.clone(),
            name: row.name.clone(),
            status: row.status.clone(),
        })
    }
}

/// Optional narrowing for [`list_pipelines`] for tenant isolation: a caller
/// must never see a pipeline outside its own tenant.
///
/// Deliberately NOT the `tenant_id IS NULL OR ...` shape
/// [`crate::connectors::ConnectorFilter`] uses: `routes::pipelines::list`
/// (the one HTTP-reachable caller) always resolves a real tenant via
/// `tenant_scope::resolve` before this function is ever called and returns
/// early itself when that resolves to `None`, so `tenant_id` here is never
/// itself `None` on a real request. Keeping the `IS NOT NULL AND` guard
/// (rather than the `IS NULL OR` shape) means a filter-level unit test
/// that constructs `PipelineFilter { tenant_id: None, .. }` directly
/// proves "matches nothing" without depending on that route-level
/// short-circuit ever having run — the store function is fail-closed on
/// its own terms, not merely because of how its one caller happens to use
/// it today.
#[derive(Debug, Clone, Default)]
pub struct PipelineFilter {
    /// Restrict to this tenant, if given. `None` matches no rows at all —
    /// see the struct doc comment.
    pub tenant_id: Option<Uuid>,
    /// Every row, whatever its tenant, unassigned rows included. Only for a
    /// Platform Admin (`*:*`) with no tenant of their own, who otherwise
    /// saw no authored pipeline at all; the route decides, this function
    /// only obeys. `false` keeps the fail-closed tenant rule above.
    pub all_tenants: bool,
}

/// List every authored pipeline definition, newest first, optionally
/// narrowed by [`PipelineFilter`].
///
/// A pipeline whose own `tenant_id` column is `NULL` (unassigned —
/// `0042_tenant_provisioning.sql`) never matches any `Some(tenant_id)`
/// filter (SQL `NULL = $1` is never `true`) — fail closed: an unassigned
/// row is invisible to every tenant-scoped read, never visible to every
/// one of them.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn list_pipelines(
    pool: &PgPool,
    filter: &PipelineFilter,
) -> Result<Vec<Pipeline>, StoreError> {
    let sql = format!(
        "SELECT {PIPELINE_COLUMNS} FROM pipeline_definition \
         WHERE ($2 OR ($1::uuid IS NOT NULL AND tenant_id = $1)) \
         ORDER BY created_at DESC"
    );
    // safe: only the constant `PIPELINE_COLUMNS` is formatted in; values are bound.
    let rows: Vec<PipelineRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(filter.tenant_id)
        .bind(filter.all_tenants)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(Pipeline::from).collect())
}

/// Assign (or reassign) an authored pipeline to a tenant — the write
/// behind `PUT /api/pipelines/{id}/tenant`. Same
/// posture as [`crate::connectors::assign_tenant`]: `0042_tenant_
/// provisioning.sql` adds `tenant_id` to `pipeline_definition` with no
/// backfill at all (see that migration's own comment — every seeded
/// pipeline row was already deleted by `0027_prune_seeded_activity.sql` by
/// the time it applies), so every authored pipeline starts `tenant_id =
/// NULL` and needs this route to become visible to [`list_pipelines`]'s
/// tenant-scoped reads.
///
/// The `tenant_id` value is bound, never interpolated into the SQL text.
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] if no pipeline with `id` exists.
/// `routes::pipelines::assign_pipeline_tenant` checks `identity::
/// tenant_exists` before calling this, so a foreign-key violation on
/// `tenant_id` should not occur in practice; [`StoreError::
/// ForeignKeyViolation`] surfaces if it somehow does. Returns
/// [`StoreError::Database`] on any other failure.
pub async fn assign_tenant(pool: &PgPool, id: &str, tenant_id: Uuid) -> Result<(), StoreError> {
    let result = sqlx::query("UPDATE pipeline_definition SET tenant_id = $1 WHERE id = $2")
        .bind(tenant_id)
        .bind(id)
        .execute(pool)
        .await?;
    if result.rows_affected() == 0 {
        return Err(StoreError::NotFound);
    }
    Ok(())
}

/// BLD-1 / D2: assign the `app_user` a pipeline reads as
/// (`pipeline_definition.run_as`, migration `0076`).
///
/// This is the only way `run_as` changes after create: `update_pipeline`
/// and `restore_version` never write the column, so editing someone's
/// pipeline cannot quietly reassign who it reads as.
///
/// The value is bound, never interpolated. A `Dagster`-backed pipeline id
/// has no such row, so it takes the same [`StoreError::NotFound`] path as
/// [`assign_tenant`] — never a fabricated success.
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] if no pipeline with `id` exists, or
/// [`StoreError::ForeignKeyViolation`] if `run_as` names a user that does
/// not exist (the route checks first, so this only covers a race).
/// A user deleted afterwards does NOT raise: the column is `ON DELETE SET
/// NULL`, so the row survives and simply loses its author — which is the
/// D2 "does not run" state again, reached without anyone deciding it.
/// [`StoreError::Database`] on any other failure.
pub async fn assign_run_as(pool: &PgPool, id: &str, run_as: Uuid) -> Result<(), StoreError> {
    let result = sqlx::query("UPDATE pipeline_definition SET run_as = $1 WHERE id = $2")
        .bind(run_as)
        .bind(id)
        .execute(pool)
        .await?;
    if result.rows_affected() == 0 {
        return Err(StoreError::NotFound);
    }
    Ok(())
}

/// Fetch one authored pipeline by id.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn get_pipeline(pool: &PgPool, id: &str) -> Result<Option<Pipeline>, StoreError> {
    let sql = format!("SELECT {PIPELINE_COLUMNS} FROM pipeline_definition WHERE id = $1");
    // safe: only the constant `PIPELINE_COLUMNS` is formatted in; values are bound.
    let row: Option<PipelineRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(Pipeline::from))
}

/// Fetch one authored pipeline's full stored definition (migration `0036`'s
/// `incremental_column`/`fbic_enabled`/`transforms`, plus `source`/`target`
/// split back into zone/table pairs) — the `definition` field `GET
/// /api/pipelines/{id}` reports for a `pl-` id.
///
fn decode_definition(row: DefinitionRow) -> Result<AuthoredDefinition, StoreError> {
    // Mirrors `create_pipeline`'s own `format!("{}.{}", zone, table)`
    // construction — split back into the two halves it came from.
    let (source_zone, source_table) = split_zone_table(&row.source);
    let (target_zone, target_table) = split_zone_table(&row.target);
    // BLD-1 part 1 review R1-B5: a column this crate wrote and cannot
    // read is a refusal, never an empty definition — an empty `steps`
    // would compile to a plain copy and overwrite the output.
    let transforms: Vec<String> =
        serde_json::from_value(row.transforms).map_err(|_| StoreError::CorruptDefinition)?;
    // A row written before migration `0140` (or one its backfill missed)
    // has `[]`, and D3's rule is what turns it back into one input, so
    // `inputs` is never empty on a readable pipeline.
    let inputs: Vec<PipelineInput> =
        serde_json::from_value(row.inputs).map_err(|_| StoreError::CorruptDefinition)?;
    let steps: Vec<PipelineStep> =
        serde_json::from_value(row.steps).map_err(|_| StoreError::CorruptDefinition)?;
    // BLD-17 D1: the published list is read the same fail-closed way — a
    // column this crate wrote and cannot read refuses the definition
    // rather than silently publishing nothing.
    let published: Vec<PublishedStep> =
        serde_json::from_value(row.published).map_err(|_| StoreError::CorruptDefinition)?;
    let (inputs, steps) = if inputs.is_empty() {
        legacy_definition(&source_zone, &source_table, &transforms)
    } else {
        (inputs, steps)
    };
    Ok(AuthoredDefinition {
        inputs,
        steps,
        published,
        on_column_change: row.on_column_change,
        source_zone,
        source_table,
        incremental_column: row.incremental_column,
        incremental_strategy: row.incremental_strategy,
        partition_granularity: row.partition_granularity,
        lookback_hours: row.lookback_hours,
        transforms,
        fbic_enabled: row.fbic_enabled,
        target_zone,
        target_table,
        connector_id: row.connector_id,
        max_retries: row.max_retries,
    })
}

/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails, or
/// [`StoreError::CorruptDefinition`] if stored definition JSON cannot be decoded.
pub async fn get_definition(
    pool: &PgPool,
    id: &str,
) -> Result<Option<AuthoredDefinition>, StoreError> {
    let row: Option<DefinitionRow> = sqlx::query_as(
        "SELECT source, target, incremental_column, incremental_strategy, \
         partition_granularity, lookback_hours, transforms, inputs, steps, published, \
         on_column_change, fbic_enabled, \
         connector_id, max_retries FROM pipeline_definition WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    row.map(decode_definition).transpose()
}

/// Split a `"<zone>.<table>"` location on its first `.`, matching
/// `create_pipeline`'s own construction. A location with no `.` (should
/// never happen for a row this store wrote) falls back to an empty zone
/// rather than panicking.
fn split_zone_table(location: &str) -> (String, String) {
    location.split_once('.').map_or_else(
        || (String::new(), location.to_owned()),
        |(zone, table)| (zone.to_owned(), table.to_owned()),
    )
}

// ── BLD-20: one pipeline per output table ────────────────────────────────
//
// Two pipelines that name the same output table overwrite each other's data
// and both claim it. The rule is global (no `tenant_id` filter), matching
// `pipeline_definition_name_unique`: a physical output table is one resource
// no matter who authored the writer, and a caller learns only that the key is
// taken, never whose pipeline holds it. Deletes are hard deletes (there is no
// soft-delete column), so a deleted pipeline's output table is free as soon
// as its transaction commits. Nothing here is a migration: the check is a
// transaction-scoped advisory lock plus a `SELECT`, kept in this store so
// every save path (create, update, restore, generate, clone-by-create) shares
// one guard.

/// The canonical `ClickHouse` zone for an output table.
///
/// BLD-19 (04e6ff031) makes `gold` an alias of `serving` at the API write
/// boundary: both spellings name the same physical `serving` database. The
/// store guard must agree, or a legacy pre-BLD-19 `gold.orders` row and a new
/// `serving.orders` save could both claim the same `ClickHouse` table (PR #703).
/// Trimming and case-folding happen here so callers pass the already-canonical
/// zone to both the advisory-lock key and the SQL predicate.
#[must_use]
fn canonical_output_zone(target_zone: &str) -> &str {
    let zone = target_zone.trim();
    if zone.eq_ignore_ascii_case("gold") {
        "serving"
    } else {
        zone
    }
}

/// The normalized key for an output table: both halves trimmed and
/// lowercased, and a `gold` zone canonicalized to `serving` (BLD-19), so
/// `("Silver", " Orders ")` and `("silver", "orders")` are the same physical
/// table, as are `("gold", "orders")` and `("serving", "orders")`. Used both
/// as the advisory-lock key and as the name in the 409, so the sentence a
/// caller sees names exactly what was claimed.
#[must_use]
fn normalize_output_table(target_zone: &str, target_table: &str) -> String {
    format!(
        "{}.{}",
        canonical_output_zone(target_zone).to_lowercase(),
        target_table.trim().to_lowercase()
    )
}

/// The refusal for a taken output table: a 409 carrying this crate's own
/// sentence, never an upstream error's text (AGENTS.md principle 4). Kept as
/// its own function so create, update and restore say byte-identical words.
#[must_use]
fn output_table_conflict(key: &str) -> StoreError {
    StoreError::FieldConflict(format!(
        "another pipeline already writes the output table \"{key}\" — pick a different target zone or table"
    ))
}

/// The SQL expression that normalizes a stored `"<zone>.<table>"` location the
/// way [`normalize_output_table`] does: the zone's `gold` spelling folded to
/// `serving` (`BLD-19`), both halves trimmed and lowercased, joined by `.`.
///
/// `location` is a SQL *expression* naming a column — `"p.target"`, or the
/// `unnest(...)` alias `"pt"` — never a value, which is what makes the
/// `format!`s that use it safe: the caller's own values stay bound.
fn normalized_location_sql(location: &str) -> String {
    format!(
        "CASE LOWER(TRIM(split_part({location}, '.', 1))) \
             WHEN 'gold' THEN 'serving' \
             ELSE LOWER(TRIM(split_part({location}, '.', 1))) \
         END || '.' || \
         LOWER(TRIM(substring({location} FROM position('.' IN {location}) + 1)))"
    )
}

/// Refuse the save when another live pipeline already claims one of the tables
/// this one writes — its output, or any step it publishes (`BLD-17` P3, which
/// generalises `BLD-20`'s one-pipeline-per-output rule to every table a
/// pipeline writes).
///
/// MUST be called inside the caller's transaction, before the
/// `INSERT`/`UPDATE`, so the check and the write are one atomic unit.
///
/// Two layers make it race-free without a schema change:
///
/// 1. `pg_advisory_xact_lock(hashtextextended($1, 0))` serializes every save
///    normalizing to the SAME key. The lock is transaction-scoped — released
///    only at the caller's commit/rollback — so a concurrent save waits here
///    and then runs its `SELECT` against the first save's committed row (or
///    sees none if the first rolled back). Without it, two saves could both
///    see "free" and both commit, reintroducing the overwrite. The keys are
///    locked in sorted order (`BLD-17` P3): two saves that claim the same two
///    tables in opposite orders must not deadlock.
/// 2. The `SELECT` excludes `exclude_id`, so a pipeline updating itself with
///    its OWN existing tables never conflicts with itself. Create passes
///    `None` (every row is "another"); update and restore pass `Some(id)`.
///
/// Stored locations are compared through [`normalized_location_sql`], the SQL
/// twin of [`normalize_output_table`]: the row's `target` and every entry of
/// its `published_tables` are folded the same way the incoming key was, so a
/// legacy `gold.foo` row collides with a new `serving.foo` save on either
/// side. No tenant filter, per the global scope above.
async fn assert_tables_unclaimed(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    exclude_id: Option<&str>,
    tables: &[(String, String)],
) -> Result<(), StoreError> {
    let mut keys: Vec<String> = tables
        .iter()
        .map(|(zone, table)| normalize_output_table(zone, table))
        .collect();
    keys.sort();
    keys.dedup();
    for key in &keys {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(key)
            .execute(&mut **tx)
            .await?;
    }
    let sql = format!(
        "SELECT EXISTS ( \
             SELECT 1 FROM pipeline_definition p \
             WHERE ($1::text IS NULL OR p.id <> $1) \
               AND ( {target} = $2 \
                     OR EXISTS ( SELECT 1 FROM unnest(p.published_tables) AS pt \
                                 WHERE {published} = $2 ) ) \
         )",
        target = normalized_location_sql("p.target"),
        published = normalized_location_sql("pt"),
    );
    for key in &keys {
        // safe: only constant SQL expressions are formatted in; values are bound.
        let taken: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(exclude_id)
            .bind(key)
            .fetch_one(&mut **tx)
            .await?;
        if taken {
            return Err(output_table_conflict(key));
        }
    }
    Ok(())
}

/// A slug-based id in the same shape `mock/pipelines.ts`'s `slugId` used
/// (`"pl-<slug>-<base36 millis>"`), so ids created by this store don't
/// collide with a Dagster job name (which is never prefixed `pl-`) or with
/// each other.
///
/// Exposed (PR #57 review F1.7): the create route mints the id BEFORE
/// running `depends_on` validation, so the validator's self-reference
/// rule names the real id the row will carry (not `body.name`, which
/// is only a safe-enough unique string and can differ from the slug —
/// see `routes::pipelines::create`'s doc comment on the old behavior).
/// `create_pipeline` itself still calls `slug_id` when the caller
/// doesn't pass one, so callers that just want the default behavior
/// are unaffected.
#[must_use]
pub fn slug_id(name: &str) -> String {
    let slug: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let slug = slug.trim_matches('-');
    let slug: String = slug.chars().take(32).collect();
    let slug = slug.trim_matches('-');
    let millis = OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;
    #[allow(
        clippy::cast_sign_loss,
        reason = "unix millis since epoch is always positive"
    )]
    let millis = millis as u128;
    format!(
        "pl-{}-{}",
        if slug.is_empty() { "new" } else { slug },
        radix36(millis)
    )
}

/// Render `n` in base 36 lowercase, matching JavaScript's
/// `n.toString(36)`.
fn radix36(mut n: u128) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".to_owned();
    }
    let mut out = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// Everything [`create_pipeline`] needs. Mirrors `CreatePipelineInput`.
#[derive(Debug, Clone)]
pub struct CreatePipelineInput {
    /// Pipeline name; must not collide with an existing pipeline.
    pub name: String,
    /// Pipeline kind.
    pub kind: String,
    /// Source zone (e.g. `"bronze"`).
    pub source_zone: String,
    /// Source table.
    pub source_table: String,
    /// Column an incremental read watermarks on, if any (migration 0036).
    pub incremental_column: Option<String>,
    /// BLD-12 (migration `0156`): `"append"` or `"partition_replace"`. The
    /// route defaults it to `"append"` when absent; the store persists what
    /// it is given, and the column CHECK is the backstop.
    pub incremental_strategy: String,
    /// BLD-12 (migration `0156`): `"day"` or `"month"`, default `"day"`.
    pub partition_granularity: String,
    /// BLD-12 (migration `0156`): `0..=720`, default `0`.
    pub lookback_hours: i32,
    /// Grammar-validated transform steps, already checked by
    /// `transform_grammar::parse_transform` at the route layer before this
    /// function is ever called — this store function does not re-validate
    /// them, it only persists the strings.
    ///
    /// BLD-1 part 1 / D3: this is the legacy field. It is ignored for
    /// storage when [`Self::inputs`] is non-empty; the written `transforms`
    /// column always comes from [`definition_columns`].
    pub transforms: Vec<String>,
    /// BLD-1 part 1 / D1: the definition's inputs, as the route validated
    /// them (D2–D6). Empty means "the legacy three fields describe this
    /// pipeline" and [`legacy_definition`] turns them into D1's shape.
    pub inputs: Vec<PipelineInput>,
    /// BLD-1 part 1 / D1: the definition's steps. Used as given when
    /// [`Self::inputs`] is non-empty.
    pub steps: Vec<PipelineStep>,
    /// BLD-17 D1/P1: the steps this pipeline also writes as tables of their
    /// own, as the route checked them (P1, P3, `check_published`). Empty means
    /// none; `published_tables` is derived from it by [`definition_columns`].
    pub published: Vec<PublishedStep>,
    /// BLD-17 P9/P10: `"fail"`, `"add"` or `"replace"`. The route defaults an
    /// absent `onColumnChange` to `"add"` on create and refuses any other
    /// spelling; the column CHECK is the database-level backstop.
    pub on_column_change: String,
    /// Whether file-based incremental capture is enabled (migration 0036).
    pub fbic_enabled: bool,
    /// Target zone.
    pub target_zone: String,
    /// Target table.
    pub target_table: String,
    /// Schedule label.
    pub schedule: String,
    /// Owner; defaults to [`DEFAULT_OWNER`] when absent.
    pub owner: Option<String>,
    /// What the pipeline is for, in the author's words (migration 0047).
    pub description: Option<String>,
    /// Per-pipeline retry cap (Plan 1c / migration 0051): passed to
    /// `authored_factory._op_for_pipeline` as `RetryPolicy.max_retries`
    /// when it builds the op. The route layer rejects out-of-range
    /// values with 400, so this field is `0..=5`. `None` here resolves to
    /// the migration's `DEFAULT 2` on insert (the SQL omits the column,
    /// leaving the schema default in place), so a caller that does not
    /// mention `max_retries` gets the same value as a missing column.
    pub max_retries: Option<i16>,
    /// The tenant the pipeline belongs to: the creator's active tenant.
    /// `None` leaves the row unassigned (`0042_tenant_provisioning.sql`),
    /// which every tenant-scoped read then skips; before this field every
    /// console-created pipeline landed there and never appeared on the
    /// Pipelines list, the page the create form returns to.
    pub tenant_id: Option<Uuid>,
    /// Upstream pipeline ids whose SUCCESS runs must precede this one's.
    /// Defaults to empty when the field is absent (route omits it, the
    /// migration's `DEFAULT '{}'` fills the column). Migration `0052`.
    pub depends_on: Vec<String>,
    /// The connector this pipeline reads from, when there is one — what
    /// `connectors::dependent_pipelines` finds, and what stops that
    /// connector from being deleted underneath it.
    pub connector_id: Option<String>,
    /// Optional id. PR #57 review F1.7: the create route mints the id
    /// BEFORE running the `depends_on` validator, so the validator's
    /// self-reference rule names the real id the row will carry.
    /// `None` (the default) makes `create_pipeline` derive the id
    /// itself via [`crate::pipelines::slug_id`], so existing callers
    /// (tests, internal callers) keep working unchanged.
    pub id: Option<String>,
    /// BLD-2 (migration `0084`): the target lag this pipeline is created
    /// with, or `None` for none. The route layer validates the range
    /// (`1..=10080` minutes) before calling, and the column CHECK is the
    /// database-level backstop.
    pub target_lag: Option<TargetLag>,
    /// BLD-1 / D1: the `app_user` the pipeline reads as (migration
    /// `0076`). The route layer passes the creating principal's id only
    /// when that principal is a human (`PrincipalId::User`) — a service
    /// identity has no `app_user` row, so it has no author to read as and
    /// stores `None`, which D2 turns into "this pipeline does not run"
    /// rather than a foreign-key violation on a service identity's uuid.
    ///
    /// Never re-read by update or restore: editing someone's pipeline
    /// does not change who it reads as.
    pub run_as: Option<Uuid>,
}

const DEFAULT_OWNER: &str = "Current user";

/// Create an authored pipeline, matching `mock/pipelines.ts`'s
/// `fromCreateInput`: always starts `status: "draft"`.
///
/// Writes exactly one `pipeline_definition_version` row inside the same
/// transaction (Plan R4 2b). `changed_by` is the principal that requested
/// the create; `routes::pipelines::generate` passes the principal it has
/// (matching the audit-side pattern) so even non-`POST /api/pipelines`
/// creates get a `created` version row.
///
/// # Errors
///
/// Returns [`StoreError::Conflict`] (409) if the name is taken,
/// [`StoreError::FieldConflict`] (409) if another pipeline already writes
/// this `(target_zone, target_table)` (BLD-20), or [`StoreError::Database`]
/// on any other failure.
pub async fn create_pipeline(
    pool: &PgPool,
    input: &CreatePipelineInput,
    changed_by: Option<Uuid>,
) -> Result<Pipeline, StoreError> {
    // PR #57 review F1.7: callers that need to know it before the row
    // is committed (the create route, so it can pass the real id to
    // `validate_depends_on`'s self-reference rule) pass `input.id =
    // Some(...)`; everyone else keeps the same id via `slug_id`.
    let id = input.id.clone().unwrap_or_else(|| slug_id(&input.name));
    // BLD-1 part 1 / D3 + D13: ONE place derives the three legacy columns
    // from the definition, whichever form the caller sent.
    let (definition_inputs, definition_steps) = if input.inputs.is_empty() {
        legacy_definition(&input.source_zone, &input.source_table, &input.transforms)
    } else {
        (input.inputs.clone(), input.steps.clone())
    };
    let columns = definition_columns(&definition_inputs, &definition_steps, &input.published);
    let source = columns.source;
    let target = format!("{}.{}", input.target_zone, input.target_table);
    let owner = input.owner.as_deref().unwrap_or(DEFAULT_OWNER);
    // `sla_ok`, `last_run_at`, `freshness_lag_seconds` are deliberately
    // absent from this INSERT's column list: `sla_ok` keeps its schema
    // default (`NOT NULL DEFAULT true`, still a placeholder — see
    // `Pipeline::from`'s doc comment); `last_run_at`/`freshness_lag_seconds`
    // lost their defaults in `0048_pipeline_never_run.sql`, so omitting
    // them here inserts `NULL` — a freshly authored pipeline has honestly
    // never run, not a fabricated "just now".
    // R1-B5: an encode failure is a `StoreError`, not a NULL column — a NULL
    // would decode to "no definition" and read as a plain copy.
    let transforms = serde_json::to_value(&columns.transforms)?;
    // BLD-1 part 1 / D13: the new shape is written as it will be read, from
    // the same `definition_*` values the legacy columns came from.
    let inputs_json = serde_json::to_value(&definition_inputs)?;
    let steps_json = serde_json::to_value(&definition_steps)?;
    // BLD-17 D1: the published list is stored as sent (the route canonicalised
    // its zones), and `published_tables` is derived from the same list by
    // `definition_columns`, so the two columns cannot disagree.
    let published_json = serde_json::to_value(&input.published)?;
    // `max_retries` (migration 0051): a present input is bound as-is; an
    // absent input resolves to the migration's `DEFAULT 2` here so the
    // row carries the same value either way (the column has no other
    // source — there is no per-row "explicitly defaulted" distinction
    // worth preserving).
    let max_retries = input.max_retries.unwrap_or(2);
    // BLD-2 (migration `0084`): the one wire value becomes the two stored
    // columns here, and nowhere else.
    let (target_lag_seconds, target_lag_downstream) =
        input.target_lag.map_or((None, false), TargetLag::columns);
    let sql = format!(
        "INSERT INTO pipeline_definition (id, name, kind, status, owner, source, target, \
schedule, description, incremental_column, fbic_enabled, transforms, \
         inputs, steps, input_tables, \
         max_retries, tenant_id, depends_on, connector_id, target_lag_seconds, \
         target_lag_downstream, run_as, \
         incremental_strategy, partition_granularity, lookback_hours, \
         published, published_tables, on_column_change) \
         VALUES ($1, $2, $3, 'draft', $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
         $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27) \
         RETURNING {FULL_PIPELINE_COLUMNS}"
    );
    let mut tx = pool.begin().await?;
    // BLD-20, generalised by BLD-17 P3: claim every table this save writes —
    // the output, then each published step's — in this same transaction,
    // before the INSERT. The advisory locks serialize concurrent claims of
    // these keys and the SELECT refuses a second live writer (409
    // FieldConflict). `None` excludes no row: every existing pipeline is
    // "another" at create time.
    let mut claimed: Vec<(String, String)> =
        vec![(input.target_zone.clone(), input.target_table.clone())];
    for published in &input.published {
        claimed.push((published.zone.clone(), published.table.clone()));
    }
    assert_tables_unclaimed(&mut tx, None, &claimed).await?;
    // safe: only the constant `FULL_PIPELINE_COLUMNS` is formatted in; values are bound.
    let row: FullPipelineRow = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(&id)
        .bind(&input.name)
        .bind(&input.kind)
        .bind(owner)
        .bind(&source)
        .bind(&target)
        .bind(&input.schedule)
        .bind(&input.description)
        .bind(&input.incremental_column)
        .bind(input.fbic_enabled)
        .bind(&transforms)
        .bind(&inputs_json)
        .bind(&steps_json)
        .bind(&columns.input_tables)
        .bind(max_retries)
        .bind(input.tenant_id)
        .bind(&input.depends_on)
        .bind(&input.connector_id)
        .bind(target_lag_seconds)
        .bind(target_lag_downstream)
        // BLD-1 / D1: bound as given, never defaulted here — a `None` must
        // stay a `None` so the row honestly records "no author" and D2 can
        // refuse to run it.
        .bind(input.run_as)
        .bind(&input.incremental_strategy)
        .bind(&input.partition_granularity)
        .bind(input.lookback_hours)
        .bind(&published_json)
        .bind(&columns.published_tables)
        .bind(&input.on_column_change)
        .fetch_one(&mut *tx)
        .await?;
    let snapshot = PipelineDefinitionSnapshot::try_from(&row)?;
    insert_definition_version(
        &mut tx,
        &row.id,
        &snapshot,
        "created",
        changed_by,
        // F2.3: stamp `tenant_id` from the just-inserted live row, not
        // from `input.tenant_id`, so a `DEFAULT`d value (the migration
        // schema permits `tenant_id NULL`) cannot desync the version
        // row's tenant from the live row's. Both end up the same in
        // practice, but the `RETURNING` is the single source of truth.
        row.tenant_id,
        // A create has no source version.
        None,
    )
    .await?;
    if input.target_lag.is_some()
        && let Some(cycle) = find_target_lag_cycle_conn(&mut tx, &id).await?
    {
        return Err(StoreError::Validation(format!(
            "target lag would create a cycle: {}",
            cycle.join(" -> ")
        )));
    }
    tx.commit().await?;
    Ok(Pipeline::from(row))
}

/// The editable half of an authored pipeline, for [`update_pipeline`].
/// `name` is not here: the id is derived from it at creation
/// ([`slug_id`]), and the Dagster job name is derived from the id, so a
/// rename would leave the id describing a name the pipeline no longer has.
#[derive(Debug, Clone)]
pub struct UpdatePipelineInput {
    /// Pipeline kind.
    pub kind: String,
    /// Source zone.
    pub source_zone: String,
    /// Source table.
    pub source_table: String,
    /// Incremental watermark column, if any.
    pub incremental_column: Option<String>,
    /// BLD-12 (migration `0156`): the strategy this edit writes. Always
    /// `"append"` for a batch pipeline — the route resets it on a `batch`
    /// save rather than leaving a stale incremental config behind.
    pub incremental_strategy: String,
    /// BLD-12 (migration `0156`): `"day"` or `"month"`, `"day"` for batch.
    pub partition_granularity: String,
    /// BLD-12 (migration `0156`): `0..=720`, `0` for batch.
    pub lookback_hours: i32,
    /// Grammar-validated transform steps; validated at the route layer,
    /// exactly as for [`create_pipeline`].
    ///
    /// BLD-1 part 1 / D3: the legacy field; see
    /// [`CreatePipelineInput::transforms`].
    pub transforms: Vec<String>,
    /// BLD-1 part 1 / D1: the definition's inputs, as the route validated
    /// them. Empty means "the legacy fields describe this pipeline".
    pub inputs: Vec<PipelineInput>,
    /// BLD-1 part 1 / D1: the definition's steps.
    pub steps: Vec<PipelineStep>,
    /// BLD-17 D3/P3: the published list this edit writes, or `None` to keep
    /// the stored one (`COALESCE($n, published)`) — a console that does not
    /// know `published` yet must not silently unpublish a step. The route
    /// still checks the stored list against the new steps (a renamed or
    /// removed step is refused, not left dangling).
    pub published: Option<Vec<PublishedStep>>,
    /// BLD-17 P9/D3: `"fail"`, `"add"` or `"replace"`, or `None` to keep the
    /// stored choice — the same "absent keeps" rule as [`Self::published`].
    pub on_column_change: Option<String>,
    /// Whether file-based incremental capture is enabled.
    pub fbic_enabled: bool,
    /// Target zone.
    pub target_zone: String,
    /// Target table.
    pub target_table: String,
    /// Schedule label.
    pub schedule: String,
    /// Owner; unchanged when absent.
    pub owner: Option<String>,
    /// Description; cleared when absent.
    pub description: Option<String>,
    /// Per-pipeline retry cap (`Pipeline::max_retries`, migration 0051).
    /// `None` leaves the stored value alone — exactly the same shape as
    /// [`Self::owner`], and the route layer validates `0..=5` BEFORE
    /// this function is called so this code never sees an out-of-range
    /// value (the CHECK constraint in `0051_pipeline_max_retries.sql` is
    /// defense in depth, not the primary safety boundary).
    pub max_retries: Option<i16>,
    /// Upstream pipeline ids whose SUCCESS runs must precede this one's
    /// (migration `0052`). PR #57 review F1.8: `None` leaves the
    /// stored value alone (the write uses `COALESCE`); `Some(vec)`
    /// replaces it with `vec`, including an explicit empty `Some(vec![])`
    /// that clears the chain. The route layer maps the JSON `null`
    /// sentinel the console sends on unchanged to `None`; an absent
    /// `dependsOn` in the body defaults to `None` via
    /// `#[serde(default)]`.
    pub depends_on: Option<Vec<String>>,
    /// The pipeline's ingress connector (`BLD-9` / decision 7).
    ///
    /// Three states, because they mean three different writes. An
    /// `Option<Option<String>>` says the same thing, but it is exactly the
    /// shape `clippy::option_option` refuses (`PR #247 CI`): a reader has to
    /// remember which `None` is "leave it alone" and which is "clear it".
    /// The route has already checked a `Set` connector is in the pipeline's
    /// tenant and that the source is one of its Bronze tables
    /// (`validate_connector_source`), so this function never stores a
    /// connector the run would refuse.
    pub connector_id: ConnectorChange,
    /// BLD-1 part 1 / D10 and D10a (`SEC-71`): what this write does to the
    /// author. The route decides — `Set` when a person other than the author
    /// changed what the pipeline reads, `Clear` when a service identity did,
    /// `Keep` when the definition did not change.
    pub run_as: RunAsChange,
}

/// What a write asks to do with `pipeline_definition.run_as` — the author a
/// pipeline reads as (BLD-1 part 1 review R1-B9 / D10a).
///
/// Three states, for the same reason [`ConnectorChange`] has three: "leave
/// the stored author alone", "clear it" and "set it" are three different
/// writes, and `Option<Option<Uuid>>` says it in a shape the compiler's own
/// lints refuse (`clippy::option_option`). It is not on the wire: the route
/// decides, from who is calling and whether the definition changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RunAsChange {
    /// The definition did not change, or the caller is already the author:
    /// leave `run_as` as it is.
    #[default]
    Keep,
    /// The caller changed what the pipeline reads and cannot be read as (a
    /// service identity): clear it, so the pipeline does not run until an
    /// administrator assigns an author.
    Clear,
    /// The caller changed what the pipeline reads and is a person: read as
    /// them from now on.
    Set(Uuid),
}

/// What a `PUT /api/pipelines/{id}` asked to do with a pipeline's connector
/// (`BLD-9` / decision 7).
///
/// It is also the wire shape of `connectorId` on that route: `#[serde(default)]`
/// on the field makes an absent key [`Self::Keep`], JSON `null` deserializes
/// to [`Self::Clear`], and a string to [`Self::Set`] (trimmed; an empty
/// string means "no connector"). One enum for the meaning and the wire,
/// instead of an `Option<Option<String>>` the compiler's own lints refuse
/// (`PR #247 CI`, `clippy::option_option`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ConnectorChange {
    /// The body did not mention `connectorId`: keep the stored connector.
    #[default]
    Keep,
    /// The body sent `null` (or an empty string): store none.
    Clear,
    /// The body named a connector: set or replace it.
    Set(String),
}

impl<'de> serde::Deserialize<'de> for ConnectorChange {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let submitted = Option::<String>::deserialize(deserializer)?;
        Ok(match submitted {
            None => Self::Clear,
            Some(id) if id.trim().is_empty() => Self::Clear,
            Some(id) => Self::Set(id.trim().to_owned()),
        })
    }
}

/// Replace an authored pipeline's definition. Its status is left as it
/// is: editing a `ready` pipeline keeps it runnable with the new
/// definition, which the orchestrator picks up on its next reload.
///
/// Writes exactly one `pipeline_definition_version` row inside the same
/// transaction (Plan R4 2b) with `event = "updated"`. The matching
/// restore path goes through [`restore_pipeline`] with `event =
/// "restored"`, so the governance trail distinguishes "edited" from
/// "replayed a stored snapshot" — the design promise of plan R4 2b
/// bullet 3.
///
/// # Errors
///
/// Returns [`StoreError::FieldConflict`] (409) when the new
/// `(target_zone, target_table)` is already written by another pipeline
/// (BLD-20), [`StoreError::Database`] on any other failure. `Ok(None)` when
/// no pipeline with `id` exists. Keeping this pipeline's OWN output table
/// never conflicts.
pub async fn update_pipeline(
    pool: &PgPool,
    id: &str,
    input: &UpdatePipelineInput,
    changed_by: Option<Uuid>,
) -> Result<Option<Pipeline>, StoreError> {
    update_pipeline_with_event(pool, id, input, changed_by, "updated", None).await
}

/// Restore an authored pipeline's definition to a previously-snapshotted
/// state. Same-transaction write as [`update_pipeline`], but records the
/// version row's `event` as `"restored"` so the governance trail
/// distinguishes "replayed a stored snapshot" from a plain edit (Plan
/// R4 2b design bullet 3). The caller rebuilds the
/// [`UpdatePipelineInput`] from a [`PipelineDefinitionSnapshot`] returned
/// by `pipelines::get_definition_version`, and passes that snapshot's
/// `version` as `restored_from_version` so the new row names the version it
/// replayed (BLD-30, QA `LH-BLD-15-04` finding 2).
///
/// # Errors
///
/// Returns [`StoreError::FieldConflict`] (409) when the snapshot's
/// `(target_zone, target_table)` is now written by another pipeline (BLD-20),
/// [`StoreError::Database`] on any other failure. `Ok(None)` when no pipeline
/// with `id` exists.
pub async fn restore_pipeline(
    pool: &PgPool,
    id: &str,
    input: &UpdatePipelineInput,
    changed_by: Option<Uuid>,
    restored_from_version: i32,
) -> Result<Option<Pipeline>, StoreError> {
    update_pipeline_with_event(
        pool,
        id,
        input,
        changed_by,
        "restored",
        Some(restored_from_version),
    )
    .await
}

/// BLD-17 P3: every table an update (or restore) writes, as `(zone, table)`
/// pairs — the output first, then each published entry. When the body does
/// not send `published`, the STORED `published_tables` are claimed too: they
/// are still tables this pipeline writes, and a save that leaves them alone
/// must not take over a table another pipeline has claimed since.
///
/// # Errors
///
/// [`StoreError::Database`] when the stored locations cannot be read.
async fn claimed_tables_for_update(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
    input: &UpdatePipelineInput,
) -> Result<Vec<(String, String)>, StoreError> {
    let mut claimed: Vec<(String, String)> =
        vec![(input.target_zone.clone(), input.target_table.clone())];
    if let Some(published) = &input.published {
        claimed.extend(
            published
                .iter()
                .map(|entry| (entry.zone.clone(), entry.table.clone())),
        );
    } else {
        let stored: Vec<String> =
            sqlx::query_scalar("SELECT published_tables FROM pipeline_definition WHERE id = $1")
                .bind(id)
                .fetch_optional(&mut **tx)
                .await?
                .unwrap_or_default();
        claimed.extend(stored.iter().map(|location| {
            let (zone, table) = split_zone_table(location);
            (zone, table)
        }));
    }
    Ok(claimed)
}

/// Shared implementation behind [`update_pipeline`] (event `"updated"`)
/// and [`restore_pipeline`] (event `"restored"`). `event` is bound
/// verbatim into the new `pipeline_definition_version` row's `event`
/// column, so the migration's CHECK constraint is the only thing that
/// guards the `"created" | "updated" | "restored" | "deleted"`
/// vocabulary — there is no Rust-side enum here on purpose, because the
/// vocabulary is the database's contract, not the store's.
/// `restored_from_version` is `Some` only for a restore (BLD-30).
async fn update_pipeline_with_event(
    pool: &PgPool,
    id: &str,
    input: &UpdatePipelineInput,
    changed_by: Option<Uuid>,
    event: &str,
    restored_from_version: Option<i32>,
) -> Result<Option<Pipeline>, StoreError> {
    // BLD-1 part 1 / D3 + D13: same single derivation as `create_pipeline`,
    // so the legacy columns and the new shape cannot disagree after an edit.
    let (definition_inputs, definition_steps) = if input.inputs.is_empty() {
        legacy_definition(&input.source_zone, &input.source_table, &input.transforms)
    } else {
        (input.inputs.clone(), input.steps.clone())
    };
    let columns = definition_columns(&definition_inputs, &definition_steps, &[]);
    let source = columns.source;
    let target = format!("{}.{}", input.target_zone, input.target_table);
    let transforms = serde_json::to_value(&columns.transforms)?;
    let inputs_json = serde_json::to_value(&definition_inputs)?;
    let steps_json = serde_json::to_value(&definition_steps)?;
    // BLD-17 D3: both new columns follow the same "absent keeps the stored
    // value" rule `depends_on`/`owner` use. `published_tables` is derived from
    // the list this write actually sets — never recomputed from an absent
    // `published`, which would clear the locations of the tables the pipeline
    // still publishes.
    let published_json = input
        .published
        .as_ref()
        .map(serde_json::to_value)
        .transpose()?;
    let published_tables = input.published.as_ref().map(|published| {
        definition_columns(&definition_inputs, &definition_steps, published).published_tables
    });
    // `max_retries` (migration 0051): `COALESCE($N, max_retries)` —
    // the route layer rejects out-of-range values with 400 first, so
    // the CHECK constraint here is defense in depth for whatever
    // happens to bind straight into the column.
    //
    // PR #57 review F1.8: `depends_on` joins the `COALESCE` family —
    // `None` keeps the stored chain, `Some(vec)` replaces it (the
    // empty `Some(vec![])` clears the chain explicitly). Before this
    // the column was overwritten unconditionally and a console save
    // that didn't carry `dependsOn` wrote `[]`, erases every author-
    // wired upstream in one round trip.
    let sql = format!(
        "UPDATE pipeline_definition SET kind = $2, source = $3, target = $4, schedule = $5, \
         description = $6, incremental_column = $7, fbic_enabled = $8, transforms = $9, \
owner = COALESCE($10, owner), max_retries = COALESCE($11, max_retries), \
         depends_on = COALESCE($12, depends_on), \
         connector_id = CASE WHEN $13 THEN $14 ELSE connector_id END, \
         inputs = $15, steps = $16, input_tables = $17, \
         run_as = CASE WHEN $18 THEN $19 ELSE run_as END, \
         incremental_strategy = $20, partition_granularity = $21, lookback_hours = $22, \
         published = COALESCE($23, published), \
         published_tables = COALESCE($24, published_tables), \
         on_column_change = COALESCE($25, on_column_change) \
         WHERE id = $1 RETURNING {FULL_PIPELINE_COLUMNS}"
    );
    // BLD-9 / decision 7: `connector_id` cannot use the `COALESCE` shape
    // the columns above use, because "clear it" (`NULL`) and "leave it
    // alone" are different requests and both would bind `NULL`. The
    // boolean says whether this write touches the column at all; the
    // text is the value (typed `NULL` when clearing, so the column's
    // foreign key holds). `ConnectorChange` carries the three states, so
    // this match is the only place they turn into SQL.
    let (connector_set, connector_value) = match &input.connector_id {
        ConnectorChange::Keep => (false, None),
        ConnectorChange::Clear => (true, None),
        ConnectorChange::Set(connector_id) => (true, Some(connector_id.clone())),
    };
    let mut tx = pool.begin().await?;
    // BLD-20, generalised by BLD-17 P3: claim every table this save writes —
    // the output, then each published step's — in this same transaction,
    // before the UPDATE. Excluding `id` lets a pipeline keep its OWN tables on
    // an unrelated edit (and on a version restore) while still refusing to
    // steal another pipeline's — including when restore replays a snapshot
    // that names a table now owned by someone else.
    let claimed_owned = claimed_tables_for_update(&mut tx, id, input).await?;
    assert_tables_unclaimed(&mut tx, Some(id), &claimed_owned).await?;
    // safe: only the constant `FULL_PIPELINE_COLUMNS` is formatted in; values are bound.
    let row: Option<FullPipelineRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(id)
        .bind(&input.kind)
        .bind(&source)
        .bind(&target)
        .bind(&input.schedule)
        .bind(&input.description)
        .bind(&input.incremental_column)
        .bind(input.fbic_enabled)
        .bind(&transforms)
        .bind(&input.owner)
        .bind(input.max_retries)
        // PR #57 review F1.8: `Option<Vec<String>>` becomes a typed
        // SQL `NULL` when `None`, so `COALESCE($12, depends_on)`
        // keeps the stored chain. `Some(vec![])` binds as the empty
        // array and clears the chain explicitly.
        .bind(&input.depends_on)
        .bind(connector_set)
        .bind(&connector_value)
        .bind(&inputs_json)
        .bind(&steps_json)
        .bind(&columns.input_tables)
        // BLD-1 part 1 / D10 and D10a (`SEC-71`): a `Keep` binds the flag
        // false and leaves the column alone; `Clear` binds a typed NULL and
        // `Set` the caller, so the three states stay three writes (the same
        // shape `connector_id` uses above).
        .bind(!matches!(input.run_as, RunAsChange::Keep))
        .bind(match input.run_as {
            RunAsChange::Set(user_id) => Some(user_id),
            RunAsChange::Keep | RunAsChange::Clear => None,
        })
        .bind(&input.incremental_strategy)
        .bind(&input.partition_granularity)
        .bind(input.lookback_hours)
        .bind(&published_json)
        .bind(&published_tables)
        .bind(&input.on_column_change)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = row else {
        // The UPDATE matched zero rows: rollback the transaction (a no-op
        // on a read-only tx, but kept for symmetry with the success path)
        // and return None so the caller surfaces 404.
        tx.rollback().await?;
        return Ok(None);
    };
    // BLD-2 review R1 SHOULD-FIX 8: cycle check on update_pipeline when lag is set
    if (row.target_lag_seconds.is_some() || row.target_lag_downstream)
        && let Some(cycle) = find_target_lag_cycle_conn(&mut tx, &row.id).await?
    {
        return Err(StoreError::Validation(format!(
            "target lag would create a cycle: {}",
            cycle.join(" -> ")
        )));
    }
    let snapshot = PipelineDefinitionSnapshot::try_from(&row)?;
    insert_definition_version(
        &mut tx,
        &row.id,
        &snapshot,
        event,
        changed_by,
        // F2.3: same as `create_pipeline` — stamp from the post-update
        // `RETURNING`, not from a separate read.
        row.tenant_id,
        restored_from_version,
    )
    .await?;
    tx.commit().await?;
    Ok(Some(Pipeline::from(row)))
}

/// Delete an authored pipeline. `true` when a row was deleted, `false`
/// when no pipeline with `id` existed.
///
/// Writes a final `pipeline_definition_version` row with `event =
/// "deleted"` inside the same transaction as the `DELETE` (Plan R4 2b).
/// The snapshot captures the PRE-delete state, so a caller reading the
/// `deleted` row after the fact sees what the pipeline was, not what the
/// table now says (the table says "no such row"). A `false` return — no
/// pipeline with `id` existed — writes no version row (no snapshot to
/// capture).
///
/// # Errors
///
/// Returns [`StoreError::Database`] on any failure.
pub async fn delete_pipeline(
    pool: &PgPool,
    id: &str,
    changed_by: Option<Uuid>,
) -> Result<bool, StoreError> {
    let mut tx = pool.begin().await?;
    // F2.10 (PR #59 review): the snapshot read here used to be a plain
    // SELECT, which let a concurrent writer race the same row between
    // the SELECT and the DELETE that follows — a second version row
    // written by a concurrent update would either be silently lost
    // (captured only by this delete) or duplicated. `FOR UPDATE` takes
    // a row lock that survives the transaction: any concurrent writer
    // waits on it and then reads the same final state we are about to
    // delete, so the deleted-version row's snapshot is the stable
    // last-known state, not whatever it was at the moment of the SELECT.
    // safe: only the constant `FULL_PIPELINE_COLUMNS` is formatted in; values are bound.
    let row: Option<FullPipelineRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {FULL_PIPELINE_COLUMNS} FROM pipeline_definition WHERE id = $1 FOR UPDATE"
    )))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        tx.rollback().await?;
        return Ok(false);
    };
    let snapshot = PipelineDefinitionSnapshot::try_from(&row)?;
    let done = sqlx::query("DELETE FROM pipeline_definition WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    if done.rows_affected() == 0 {
        // The row vanished between the SELECT and the DELETE (a
        // concurrent writer). The transaction rolls back on `Drop`, so
        // the just-captured snapshot is discarded — and there is no
        // pre-delete state to record anyway.
        tx.rollback().await?;
        return Ok(false);
    }
    insert_definition_version(
        &mut tx,
        id,
        &snapshot,
        "deleted",
        changed_by,
        // F2.3: stamp from the pre-delete SELECT in this same call so
        // the `deleted` version row carries the tenant the live row
        // held at the moment of removal. After this transaction the
        // live row is gone, so a re-read would be impossible; the
        // in-hand `row` is the only source available.
        row.tenant_id,
        // A delete has no source version.
        None,
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// The columns [`list_runnable_pipelines`] reads in one query (`BLD-22`),
/// avoiding the previous N+1 `get_definition` loop.
#[derive(Debug, FromRow)]
struct RunnableRow {
    id: String,
    name: String,
    /// BLD-12: the factory needs the authored kind next to the definition —
    /// `AuthoredDefinition` holds only inputs/steps/target, so without this
    /// every run would be treated as a batch full rebuild.
    kind: String,
    status: String,
    schedule: String,
    source: String,
    target: String,
    /// BLD-12: mirrored on [`RunnablePipeline`] next to the definition so a
    /// consumer does not have to reach into `definition` for the materialization
    /// config.
    incremental_column: Option<String>,
    incremental_strategy: String,
    partition_granularity: String,
    lookback_hours: i32,
    transforms: serde_json::Value,
    inputs: serde_json::Value,
    steps: serde_json::Value,
    published: serde_json::Value,
    on_column_change: String,
    fbic_enabled: bool,
    connector_id: Option<String>,
    max_retries: i16,
    depends_on: Vec<String>,
    /// BLD-2 (migration `0084`), carried to the factory so it can apply
    /// plan D3 (a target lag replaces the schedule while it is set).
    target_lag_seconds: Option<i32>,
    target_lag_downstream: bool,
    /// BLD-2 review R3 SHOULD-FIX 8: carried so the lag sensor attaches a
    /// downstream job only from the pipeline's own tenant.
    tenant_id: Option<Uuid>,
}

/// One runnable pipeline row skipped during [`list_runnable_pipelines`] because
/// its stored definition JSON could not be decoded (`BLD-22` / `LH-EXTRA-16`).
///
/// One corrupt row must never 500 the whole catalog load and wipe every healthy
/// authored job in `Dagster`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkippedRunnablePipeline {
    /// The pipeline id (`pl-...`).
    pub id: String,
    /// Fixed, classified reason (never raw upstream or parser error text).
    pub reason: String,
}

/// Result of [`list_runnable_pipelines`]: every decodable runnable pipeline
/// plus any row skipped for a corrupt stored definition (`BLD-22`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnablePipelinesPage {
    /// Decodable `ready` and `paused` authored pipelines in `created_at` order.
    pub pipelines: Vec<RunnablePipeline>,
    /// Rows skipped because their stored definition JSON could not be decoded.
    pub skipped: Vec<SkippedRunnablePipeline>,
}

/// One authored pipeline the orchestrator should build a job for.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnablePipeline {
    /// The pipeline id (`pl-...`).
    pub id: String,
    /// Display name.
    pub name: String,
    /// BLD-12: the authored kind (`batch` or `incremental`). The factory reads
    /// this to decide the materialization strategy.
    pub kind: String,
    /// `ready` or `paused`: a paused pipeline still has a job (so it can be
    /// run by hand); only its schedule is stopped.
    pub status: String,
    /// Schedule label as authored: a five-field cron, or anything else for
    /// "on demand only".
    pub schedule: String,
    /// BLD-12: the cursor column, strategy, granularity and lookback of this
    /// pipeline's materialization. Same values as in `definition`, exposed
    /// here so the orchestrator can read one place.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incremental_column: Option<String>,
    /// BLD-12: `"append"` or `"partition_replace"` (migration `0156`).
    pub incremental_strategy: String,
    /// BLD-12: `"day"` or `"month"` (migration `0156`).
    pub partition_granularity: String,
    /// BLD-12: `0..=720` lookback hours (migration `0156`).
    pub lookback_hours: i32,
    /// The stored definition the job is built from.
    pub definition: AuthoredDefinition,
    /// Upstream pipeline ids whose SUCCESS runs must precede this one's
    /// (migration `0052`). The factory's import-time `GET
    /// /api/pipelines/runnable` call must carry it, otherwise the
    /// `authored__<id>_after` sensor would have to make a second
    /// round-trip per pipeline to read it — see `authored_factory.py`'s
    /// docstring on "every way this degrades to empty lists without
    /// raising" for why a second fetch would defeat that.
    pub depends_on: Vec<String>,
    /// BLD-2 (migration `0084`): the pipeline's target lag, so the
    /// orchestrator's factory can decide (plan D3/D6) that neither the cron
    /// schedule nor the `_after` sensor applies while it is set. `None` for
    /// every pipeline written before this migration — which is exactly the
    /// "use the schedule" case the factory already implements.
    pub target_lag: Option<TargetLag>,
    /// BLD-2 review R3 SHOULD-FIX 8: the pipeline's tenant, exposed to the
    /// orchestrator factory so tenant scoping is preserved for authored jobs.
    /// Absent from the wire when unassigned, like [`Pipeline::tenant_id`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<Uuid>,
}

/// Every authored pipeline in status `ready` or `paused`, across all
/// tenants, fetched in ONE SQL query (`BLD-22` / `LH-EXTRA-16`): the
/// orchestrator runs every tenant's pipelines, the way
/// `connectors::list_ingestible_connectors` feeds every tenant's ingest.
/// Only `GET /api/pipelines/runnable` reads this, and that route refuses
/// anyone but a service identity.
///
/// A row whose stored definition JSON cannot be decoded is skipped and
/// recorded in [`RunnablePipelinesPage::skipped`] instead of failing the
/// entire catalog load.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn list_runnable_pipelines(pool: &PgPool) -> Result<RunnablePipelinesPage, StoreError> {
    let rows: Vec<RunnableRow> = sqlx::query_as(
        "SELECT id, name, kind, status, schedule, \
             source, target, \
             incremental_column, incremental_strategy, partition_granularity, lookback_hours, \
             transforms, inputs, steps, published, on_column_change, fbic_enabled, \
             connector_id, max_retries, \
             depends_on, target_lag_seconds, target_lag_downstream, tenant_id \
             FROM pipeline_definition \
             WHERE status IN ('ready', 'paused') ORDER BY created_at",
    )
    .fetch_all(pool)
    .await?;
    let mut pipelines = Vec::with_capacity(rows.len());
    let mut skipped = Vec::new();
    for row in rows {
        let def_row = DefinitionRow {
            source: row.source,
            target: row.target,
            incremental_column: row.incremental_column.clone(),
            incremental_strategy: row.incremental_strategy.clone(),
            partition_granularity: row.partition_granularity.clone(),
            lookback_hours: row.lookback_hours,
            transforms: row.transforms,
            inputs: row.inputs,
            steps: row.steps,
            published: row.published,
            on_column_change: row.on_column_change,
            fbic_enabled: row.fbic_enabled,
            connector_id: row.connector_id,
            max_retries: row.max_retries,
        };
        match decode_definition(def_row) {
            Ok(definition) => {
                pipelines.push(RunnablePipeline {
                    id: row.id,
                    name: row.name,
                    kind: row.kind,
                    status: row.status,
                    schedule: row.schedule,
                    incremental_column: row.incremental_column,
                    incremental_strategy: row.incremental_strategy,
                    partition_granularity: row.partition_granularity,
                    lookback_hours: row.lookback_hours,
                    definition,
                    depends_on: row.depends_on,
                    target_lag: TargetLag::from_columns(
                        row.target_lag_seconds,
                        row.target_lag_downstream,
                    ),
                    tenant_id: row.tenant_id,
                });
            }
            Err(StoreError::CorruptDefinition) => {
                tracing::warn!(
                    pipeline_id = %row.id,
                    "skipping runnable pipeline with corrupt stored definition"
                );
                skipped.push(SkippedRunnablePipeline {
                    id: row.id,
                    reason: "corrupt_definition".to_owned(),
                });
            }
            Err(err) => return Err(err),
        }
    }
    Ok(RunnablePipelinesPage { pipelines, skipped })
}

/// Slim metadata for one active (`status = 'ready'`) authored pipeline,
/// returned by `GET /api/pipelines/runnable/triggers` (`BLD-24` D4b,
/// `LH-EXTRA-16`).
///
/// Carries everything `authored_dependency_sensor` and `authored_chain_sensor`
/// need to build the live dependency and re-upload chain graphs on every tick
/// without shipping transforms, steps, or full pipeline SQL definitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnablePipelineTrigger {
    /// Authored pipeline id (`pl-...`).
    pub id: String,
    /// Always `"ready"` (paused and draft pipelines are excluded live).
    pub status: String,
    /// Owning tenant, omitted when unassigned.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<Uuid>,
    /// Creation timestamp in UTC ISO 8601 milliseconds (`PR #819` G9 / `BLD-14` P10),
    /// used by `authored_chain_sensor` to initialize per-pipeline floors for newly
    /// created pipelines without replaying historical `file_ingest_job` uploads.
    pub created_at: String,
    /// Target lag (`null` when schedule/dependency triggered).
    pub target_lag: Option<TargetLag>,
    /// Upstream pipeline or native job ids.
    pub depends_on: Vec<String>,
    /// Source zone (`bronze`, `silver`, `serving`, ...).
    pub source_zone: String,
    /// Source table within `source_zone`.
    pub source_table: String,
    /// Target zone (`silver`, `serving`, ...).
    pub target_zone: String,
    /// Target table within `target_zone`.
    pub target_table: String,
    /// Multi-input table declarations (or legacy single input from `source`).
    pub inputs: Vec<PipelineInput>,
    /// Published intermediate step tables (`BLD-17` P8).
    pub published: Vec<PublishedStep>,
}

#[derive(FromRow)]
struct RunnableTriggerRow {
    id: String,
    status: String,
    tenant_id: Option<Uuid>,
    created_at: OffsetDateTime,
    target_lag_seconds: Option<i32>,
    target_lag_downstream: bool,
    depends_on: Vec<String>,
    source: String,
    target: String,
    inputs: serde_json::Value,
    published: serde_json::Value,
}

/// Every active (`status = 'ready'`) authored pipeline's slim trigger metadata
/// in ONE SQL query (`BLD-24` D4b, `LH-EXTRA-16`).
///
/// Paused and draft pipelines are excluded live so the consolidated
/// `authored_dependency_sensor` and `authored_chain_sensor` never need
/// per-pipeline sensor pause/resume toggling.
///
/// Rows with corrupt `inputs` or `published` JSON are logged and skipped rather
/// than breaking the entire trigger graph fetch.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn list_runnable_pipeline_triggers(
    pool: &PgPool,
) -> Result<Vec<RunnablePipelineTrigger>, StoreError> {
    let rows: Vec<RunnableTriggerRow> = sqlx::query_as(
        "SELECT id, status, tenant_id, created_at, target_lag_seconds, target_lag_downstream, \
             depends_on, source, target, inputs, published \
         FROM pipeline_definition \
         WHERE status = 'ready' \
         ORDER BY created_at, id",
    )
    .fetch_all(pool)
    .await?;
    let mut triggers = Vec::with_capacity(rows.len());
    for row in rows {
        let (source_zone, source_table) = split_zone_table(&row.source);
        let (target_zone, target_table) = split_zone_table(&row.target);
        let Ok(mut inputs) = serde_json::from_value::<Vec<PipelineInput>>(row.inputs) else {
            tracing::warn!(
                pipeline_id = %row.id,
                "skipping runnable pipeline trigger with corrupt inputs JSON"
            );
            continue;
        };
        let Ok(published) = serde_json::from_value::<Vec<PublishedStep>>(row.published) else {
            tracing::warn!(
                pipeline_id = %row.id,
                "skipping runnable pipeline trigger with corrupt published JSON"
            );
            continue;
        };
        if inputs.is_empty() && !source_zone.is_empty() && !source_table.is_empty() {
            inputs.push(PipelineInput {
                name: "source".to_owned(),
                zone: source_zone.clone(),
                table: source_table.clone(),
            });
        }
        triggers.push(RunnablePipelineTrigger {
            id: row.id,
            status: row.status,
            tenant_id: row.tenant_id,
            created_at: iso_millis(row.created_at),
            target_lag: TargetLag::from_columns(row.target_lag_seconds, row.target_lag_downstream),
            depends_on: row.depends_on,
            source_zone,
            source_table,
            target_zone,
            target_table,
            inputs,
            published,
        });
    }
    Ok(triggers)
}

/// Count of runnable (`ready` or `paused`) authored pipelines and the most
/// recent creation or version-change timestamp among them, in one lightweight
/// query (`OPS-42`, `LH-EXTRA-16`).
///
/// Used by `lakehouse-api`'s `Dagster` health probe to detect drift between
/// runnable authored pipelines in `PostgreSQL` and loaded `authored__*` jobs
/// in the code location, while honouring a grace window after a recent write.
/// `pipeline_definition` records `created_at` (not `updated_at`), while edits
/// stamp `pipeline_definition_version.changed_at`; `GREATEST` across both
/// covers creates and updates without adding a schema migration.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn runnable_pipeline_health_summary(
    pool: &PgPool,
) -> Result<(usize, Option<OffsetDateTime>), StoreError> {
    let (count, last_write_at): (i64, Option<OffsetDateTime>) = sqlx::query_as(
        "SELECT \
             COUNT(*) FILTER (WHERE status IN ('ready', 'paused'))::bigint, \
             GREATEST( \
                 MAX(created_at) FILTER (WHERE status IN ('ready', 'paused')), \
                 (SELECT MAX(v.changed_at) \
                    FROM pipeline_definition_version v \
                    JOIN pipeline_definition p ON p.id = v.pipeline_id \
                   WHERE p.status IN ('ready', 'paused')) \
             ) \
         FROM pipeline_definition",
    )
    .fetch_one(pool)
    .await?;
    Ok((usize::try_from(count).unwrap_or(0), last_write_at))
}

/// Recorded dedup of a single orchestrator-emitted pipeline-run event
/// (the `run_failure_sensor` in `dagster/dispar_orchestrate/pipeline_events.py`
/// posts each one to `POST /api/pipelines/events/run-failed`, which calls
/// this BEFORE evaluating alert rules). Keyed by `(run_id, kind)` so a
/// sensor retry never double-alerts: a second INSERT for the same row is
/// a no-op, and the bool returned is `true` only when a row was newly
/// inserted. The same table backs the kinds 1f adds (`slow`,
/// `volume_drop`, `late`) — `record_pipeline_run_event` is the only writer
/// for them too.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the INSERT itself fails.
pub async fn record_pipeline_run_event(
    pool: &PgPool,
    run_id: &str,
    pipeline_id: &str,
    kind: &str,
) -> Result<bool, StoreError> {
    let row: Option<(String,)> = sqlx::query_as(
        "INSERT INTO pipeline_run_event (run_id, pipeline_id, kind) \
         VALUES ($1, $2, $3) \
         ON CONFLICT (run_id, kind) DO NOTHING \
         RETURNING run_id",
    )
    .bind(run_id)
    .bind(pipeline_id)
    .bind(kind)
    .fetch_optional(pool)
    .await?;
    Ok(row.is_some())
}

/// Per-pipeline service-level agreement (plan 1f, migration
/// `0050_pipeline_sla.sql`).
///
/// The detail route, the runs route, and the alert pipeline read this to
/// decide whether a run was over its duration SLA, whether the pipeline is
/// late (no successful run inside `late_after_seconds`), and whether to
/// fire `pipeline_slow` / `pipeline_late` / `pipeline_volume_drop` alerts.
/// Mirrors the camelCase shape returned by `GET /api/pipelines/{id}/sla`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PipelineSla {
    /// Pipeline identifier (Dagster job name or upstream `pl-` slug).
    pub pipeline_id: String,
    /// Per-run duration ceiling, in whole seconds. `None` = no duration
    /// SLA; the runs route emits `overDuration: null` for every run.
    pub max_duration_seconds: Option<i32>,
    /// Late threshold, in whole seconds since the last successful run.
    /// `None` = no late threshold; the detail route emits `late: null`.
    pub late_after_seconds: Option<i32>,
    /// Who last wrote this row.
    pub updated_by: Uuid,
    /// ISO 8601 (millisecond precision, UTC).
    pub updated_at: String,
}

/// Read the SLA for a single pipeline, or `None` if none has been set.
///
/// # Errors
///
/// Returns [`StoreError::Database`] on any query failure.
pub async fn get_pipeline_sla(
    pool: &PgPool,
    pipeline_id: &str,
) -> Result<Option<PipelineSla>, StoreError> {
    let row: Option<SlaRow> = sqlx::query_as(
        "SELECT pipeline_id, max_duration_seconds, late_after_seconds, \
                updated_by, updated_at \
           FROM pipeline_sla WHERE pipeline_id = $1",
    )
    .bind(pipeline_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(PipelineSla::from))
}

/// Read SLAs for many pipelines in one query (plan 1f). Used by the list
/// route to avoid N+1 round trips when the page holds 100+ jobs. Pipelines
/// without an SLA row are simply absent from the returned map.
///
/// # Errors
///
/// Returns [`StoreError::Database`] on any query failure.
pub async fn list_pipeline_slas(
    pool: &PgPool,
    pipeline_ids: &[&str],
) -> Result<std::collections::HashMap<String, PipelineSla>, StoreError> {
    if pipeline_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows: Vec<SlaRow> = sqlx::query_as(
        "SELECT pipeline_id, max_duration_seconds, late_after_seconds, \
                updated_by, updated_at \
           FROM pipeline_sla WHERE pipeline_id = ANY($1)",
    )
    .bind(pipeline_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let sla = PipelineSla::from(r);
            (sla.pipeline_id.clone(), sla)
        })
        .collect())
}

/// Upsert the SLA for a single pipeline.
///
/// `None` for either threshold clears that column (an empty PUT body is a
/// "no SLA at all" request; `Some(0)` is rejected by the CHECK constraint
/// in `0050_pipeline_sla.sql` and surfaces as [`StoreError::Database`]).
/// Idempotent: the PUT route calls this with the authenticated principal
/// so the audit trail records who set what.
///
/// # Errors
///
/// Returns [`StoreError::Database`] on any query failure, including a
/// CHECK-constraint violation when the caller somehow bypassed the
/// route-level guard.
pub async fn upsert_pipeline_sla(
    pool: &PgPool,
    pipeline_id: &str,
    max_duration_seconds: Option<i32>,
    late_after_seconds: Option<i32>,
    updated_by: Uuid,
) -> Result<PipelineSla, StoreError> {
    let row: SlaRow = sqlx::query_as(
        "INSERT INTO pipeline_sla \
            (pipeline_id, max_duration_seconds, late_after_seconds, updated_by) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT (pipeline_id) DO UPDATE SET \
            max_duration_seconds = EXCLUDED.max_duration_seconds, \
            late_after_seconds   = EXCLUDED.late_after_seconds, \
            updated_by           = EXCLUDED.updated_by, \
            updated_at           = now() \
         RETURNING pipeline_id, max_duration_seconds, late_after_seconds, \
                   updated_by, updated_at",
    )
    .bind(pipeline_id)
    .bind(max_duration_seconds)
    .bind(late_after_seconds)
    .bind(updated_by)
    .fetch_one(pool)
    .await?;
    Ok(PipelineSla::from(row))
}

#[derive(Debug, Clone, FromRow)]
struct SlaRow {
    pipeline_id: String,
    max_duration_seconds: Option<i32>,
    late_after_seconds: Option<i32>,
    updated_by: Uuid,
    updated_at: OffsetDateTime,
}

impl From<SlaRow> for PipelineSla {
    fn from(row: SlaRow) -> Self {
        Self {
            pipeline_id: row.pipeline_id,
            max_duration_seconds: row.max_duration_seconds,
            late_after_seconds: row.late_after_seconds,
            updated_by: row.updated_by,
            updated_at: iso_millis(row.updated_at),
        }
    }
}

/// Update an authored pipeline's status (`pausePipeline`/`resumePipeline`
/// for a pipeline that has no backing Dagster job — see
/// `routes::pipelines::pause`/`resume`; and `routes::pipelines::
/// set_status_route`'s draft -> ready transition, WS4 item D4).
///
/// `status` is bound straight into the query with NO validation of its own
/// here — this function relies entirely on `pipeline_definition`'s
/// `pipeline_definition_status_check` CHECK constraint (`0007_pipelines.sql`)
/// to reject anything outside the fixed status vocabulary. **This is
/// defense in depth for THIS function's own callers only, not the real
/// safety boundary for `POST /api/pipelines/{id}/status`**:
/// `routes::pipelines::set_status_route`'s `ALLOWED_TRANSITIONS` table is
/// checked in the ROUTE, before this function is ever called, and is what
/// actually stops a `pipeline:write` principal from setting a run-derived
/// status (`"completed"`/`"running"`/`"failed"`/`"degraded"`/`"partial"`)
/// that fabricates an execution outcome (judge review V9). `pause`/
/// `resume`'s own callers only ever pass the literal `"paused"`/`"ready"`,
/// so the CHECK constraint alone has always been sufficient for them.
///
/// # Errors
///
/// Returns [`StoreError::Database`] on any failure, including the CHECK
/// constraint rejecting a `status` outside its fixed vocabulary.
pub async fn set_status(
    pool: &PgPool,
    id: &str,
    status: &str,
) -> Result<Option<Pipeline>, StoreError> {
    let sql = format!(
        "UPDATE pipeline_definition SET status = $2 WHERE id = $1 RETURNING {PIPELINE_COLUMNS}"
    );
    // safe: only the constant `PIPELINE_COLUMNS` is formatted in; values are bound.
    let row: Option<PipelineRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(id)
        .bind(status)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(Pipeline::from))
}

/// Record the start time of a pipeline's newest *finished* run (BLD-11 F1,
/// D1). Only `run_finished_event`/`run_failed_event` call this, after they
/// have confirmed the run's state with `Dagster`; a run still in progress is
/// shown by the detail page's run list, not by this field, and a cancelled
/// run is reported by neither event. We store the *start*, matching the
/// Dagster-backed rows the list already shows (`routes::pipelines::last_run_for`).
///
/// The write is monotonic (D2): events can arrive out of order on a sensor
/// retry, so the `WHERE` never lets an older run move `last_run_at` back.
/// `started_at` is bound, never formatted into the SQL.
///
/// Returns `true` only when a row's `last_run_at` changed — `false` for an
/// unknown `id` or when a newer run has already set the field.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn record_last_run(
    pool: &PgPool,
    id: &str,
    started_at: OffsetDateTime,
) -> Result<bool, StoreError> {
    let result = sqlx::query(
        "UPDATE pipeline_definition SET last_run_at = $2 \
           WHERE id = $1 AND (last_run_at IS NULL OR last_run_at < $2)",
    )
    .bind(id)
    .bind(started_at)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// List every version row for `pipeline_id`, newest first (largest
/// `version` first; the migration's gap-free allocator means the most
/// recent event is the one with the highest number). The list shape has
/// NO `snapshot` field — `GET /api/pipelines/{id}/versions` is the
/// metadata-only shape a UI lists, and the matching `GET
/// /api/pipelines/{id}/versions/{version}` is the per-row snapshot get.
///
/// An unknown `pipeline_id` returns an empty list, not an error: a
/// caller that has never seen the pipeline (e.g. a UI listing an id the
/// page just navigated to) gets the same shape whether the pipeline has
/// no history yet or has never existed.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn list_definition_versions(
    pool: &PgPool,
    pipeline_id: &str,
) -> Result<Vec<PipelineVersionMeta>, StoreError> {
    let rows: Vec<VersionRow> = sqlx::query_as(
        "SELECT version, event, changed_by, changed_at, restored_from_version, tenant_id \
           FROM pipeline_definition_version \
          WHERE pipeline_id = $1 \
          ORDER BY version DESC",
    )
    .bind(pipeline_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(PipelineVersionMeta::from).collect())
}

/// Read one version's snapshot (the editable state at that moment).
/// `Ok(None)` for an unknown `(pipeline_id, version)` pair — the
/// `restore` route's 404 path.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn get_definition_version(
    pool: &PgPool,
    pipeline_id: &str,
    version: i32,
) -> Result<Option<PipelineDefinitionSnapshot>, StoreError> {
    let row: Option<(serde_json::Value,)> = sqlx::query_as(
        "SELECT snapshot FROM pipeline_definition_version \
          WHERE pipeline_id = $1 AND version = $2",
    )
    .bind(pipeline_id)
    .bind(version)
    .fetch_optional(pool)
    .await?;
    let Some((value,)) = row else {
        return Ok(None);
    };
    let snapshot: PipelineDefinitionSnapshot = serde_json::from_value(value).map_err(|err| {
        // A snapshot we cannot decode into the typed shape is a database
        // corruption symptom — the migration's shape is the single source of
        // truth, and a row that diverges from it is not safe to return as
        // `Ok(Some(_))`. Wrap the serde error in a `sqlx::Error::Decode` so
        // the crate's existing `StoreError::Database` -> `ApiError::Internal`
        // mapping is the honest classifier: "the row exists but its payload
        // is unreadable" is a 500-class condition, not a caller error, and
        // the `Database` variant's `Display` is the fixed `"database error"`
        // — no upstream serde text (column/line/expected-type fragments) ever
        // reaches the wire (see `error.rs`'s no-leak rule). The pipeline_id
        // and version go into the [`tracing`] span at the route layer for
        // the operator who has to reconcile the row.
        StoreError::Database(sqlx::Error::Decode(Box::new(err)))
    })?;
    Ok(Some(snapshot))
}

// ── BLD-2: `pipeline_lag_state` (migration `0084`) ──────────────────────

/// One pipeline's lag state: what it last consumed, what is pending, the
/// run this pipeline was last asked to make, and the check that last ran.
///
/// Deliberately NOT `Serialize`: this is the decision-maker's private state
/// (plan D5), never a payload. The API builds its own `lag: { status,
/// lagSeconds, lastCheckAt, reason }` view from it (plan D8) so the wire
/// shape cannot drift with a column.
#[derive(Debug, Clone, PartialEq)]
pub struct PipelineLagState {
    /// The pipeline this state belongs to.
    pub pipeline_id: String,
    /// Copied from `pipeline_definition.tenant_id` on insert; `None` for an
    /// unassigned pipeline (invisible to every tenant-scoped read, same
    /// rule as the pipeline rows themselves).
    pub tenant_id: Option<Uuid>,
    /// The input tokens the last SUCCESSFUL lag run read, as the JSON
    /// object `{"<zone>.<table>": "<token>"}` the token reader produced
    /// (plan D4). `None` = never consumed anything: a pipeline that has not
    /// yet run under its lag, which plan D5 treats as "run, and behind until
    /// it succeeds" — never as an empty comparison that reports "met".
    pub consumed_tokens: Option<serde_json::Value>,
    /// When the consuming run started.
    pub consumed_at: Option<OffsetDateTime>,
    /// When the first check saw tokens differ from `consumed_tokens`;
    /// `None` once a check found them equal again.
    pub pending_since: Option<OffsetDateTime>,
    /// The `Dagster` run key of the outstanding request, if one is currently in
    /// flight. When a run fails or is canceled, the key is cleared while
    /// `requested_tokens` and `request_attempt` are preserved as the retry anchor
    /// (the table CHECK allows tokens without a key; review R1 decision R2).
    pub requested_run_key: Option<String>,
    /// See [`Self::requested_run_key`].
    pub requested_tokens: Option<serde_json::Value>,
    /// BLD-2 review R1 decision R1: when the request was recorded
    pub requested_at: Option<OffsetDateTime>,
    /// BLD-2 review R1 decision R2: attempt counter for the requested tokens
    pub request_attempt: i32,
    /// When a lag check last ran for this pipeline.
    pub last_check_at: Option<OffsetDateTime>,
    /// `"met" | "behind" | "not_measured"`; `None` before the first check.
    pub last_status: Option<String>,
    /// Consecutive checks that ended `"behind"`. The alert fires when this
    /// EQUALS [`BEHIND_STREAK_ALERT_AFTER`] (plan D9), the same "once per
    /// streak" shape as `connectors.rs`'s repeated-failure streak.
    pub behind_streak: i32,
}

/// BLD-2 plan D9: how many consecutive checks behind their target a
/// pipeline must be before the alert fires. Signed as feature-page decision
/// 3 ("3 checks in a row"), matching `docs/core/features/
/// pipeline-target-lag.md`. A check runs every 30 s (plan D6), so this is
/// about 1.5 minutes behind — see the plan's note 2 for the owner.
pub const BEHIND_STREAK_ALERT_AFTER: i32 = 3;

/// The full row one lag check writes. The handler composes the whole state
/// and hands it over in ONE statement (`upsert_lag_state`), so "a run was
/// requested" and "the status that justified the request" can never be
/// written apart by a half-finished check.
#[derive(Debug, Clone)]
pub struct LagStateUpdate {
    /// The pipeline the check ran for.
    pub pipeline_id: String,
    /// The pipeline's tenant, copied from its definition row.
    pub tenant_id: Option<Uuid>,
    /// See [`PipelineLagState::consumed_tokens`].
    pub consumed_tokens: Option<serde_json::Value>,
    /// See [`PipelineLagState::consumed_at`].
    pub consumed_at: Option<OffsetDateTime>,
    /// See [`PipelineLagState::pending_since`].
    pub pending_since: Option<OffsetDateTime>,
    /// See [`PipelineLagState::requested_run_key`].
    pub requested_run_key: Option<String>,
    /// See [`PipelineLagState::requested_tokens`].
    pub requested_tokens: Option<serde_json::Value>,
    /// See [`PipelineLagState::requested_at`].
    pub requested_at: Option<OffsetDateTime>,
    /// See [`PipelineLagState::request_attempt`].
    pub request_attempt: i32,
    /// See [`PipelineLagState::last_check_at`].
    pub last_check_at: OffsetDateTime,
    /// See [`PipelineLagState::last_status`].
    pub last_status: String,
    /// See [`PipelineLagState::behind_streak`].
    pub behind_streak: i32,
}

#[derive(Debug, FromRow)]
struct LagStateRow {
    pipeline_id: String,
    tenant_id: Option<Uuid>,
    consumed_tokens: Option<serde_json::Value>,
    consumed_at: Option<OffsetDateTime>,
    pending_since: Option<OffsetDateTime>,
    requested_run_key: Option<String>,
    requested_tokens: Option<serde_json::Value>,
    requested_at: Option<OffsetDateTime>,
    request_attempt: i32,
    last_check_at: Option<OffsetDateTime>,
    last_status: Option<String>,
    behind_streak: i32,
}

const LAG_STATE_COLUMNS: &str = "pipeline_id, tenant_id, consumed_tokens, consumed_at, \
     pending_since, requested_run_key, requested_tokens, requested_at, request_attempt, \
     last_check_at, last_status, behind_streak";

impl From<LagStateRow> for PipelineLagState {
    fn from(row: LagStateRow) -> Self {
        Self {
            pipeline_id: row.pipeline_id,
            tenant_id: row.tenant_id,
            consumed_tokens: row.consumed_tokens,
            consumed_at: row.consumed_at,
            pending_since: row.pending_since,
            requested_run_key: row.requested_run_key,
            requested_tokens: row.requested_tokens,
            requested_at: row.requested_at,
            request_attempt: row.request_attempt,
            last_check_at: row.last_check_at,
            last_status: row.last_status,
            behind_streak: row.behind_streak,
        }
    }
}

/// Read one pipeline's lag state, or `None` when no check has ever looked
/// at it. `None` is the honest "never measured" answer the API turns into
/// `status: "not_measured"` (plan D8) — never a default zero.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn get_lag_state(
    pool: &PgPool,
    pipeline_id: &str,
) -> Result<Option<PipelineLagState>, StoreError> {
    let sql = format!("SELECT {LAG_STATE_COLUMNS} FROM pipeline_lag_state WHERE pipeline_id = $1");
    // safe: only the constant `LAG_STATE_COLUMNS` is formatted in; values are bound.
    let row: Option<LagStateRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(pipeline_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(PipelineLagState::from))
}

/// The stored `target` location (`"<zone>.<table>"`) of each named
/// pipeline, one query — the `depends_on` half of a pipeline's input list
/// (BLD-2 plan D4).
///
/// `ids` that name no row are simply absent from the map: a `depends_on`
/// entry may name a `Dagster`-native job (`ingest_job`), which has no
/// `pipeline_definition` row and therefore no stored target to watch. The
/// caller skips those rather than failing the check, because the pipeline
/// still follows such a job through the `_after` sensor.
///
/// BLD-2 review R1 decision R3 / SHOULD-FIX 9 & SHOULD-FIX 10: the lookup is
/// scoped to `tenant_id`, and a `None` tenant answers an empty map — a
/// pipeline that belongs to no tenant links to nothing (fail closed, as
/// migration 0042). One function for both callers (rule 4).
///
/// Read target table names for the given pipeline IDs on an existing connection.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
///
/// BLD-2 review R3 BLOCKER 2 / decision R13: read targets on an existing connection
pub async fn targets_for_conn(
    conn: &mut sqlx::PgConnection,
    tenant_id: Option<Uuid>,
    ids: &[String],
) -> Result<std::collections::HashMap<String, String>, StoreError> {
    if ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let Some(tenant_id) = tenant_id else {
        return Ok(std::collections::HashMap::new());
    };
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, target FROM pipeline_definition WHERE tenant_id = $1 AND id = ANY($2)",
    )
    .bind(tenant_id)
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Read target table names for the given pipeline IDs.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if acquiring a connection or querying fails.
pub async fn targets_for(
    pool: &PgPool,
    tenant_id: Option<Uuid>,
    ids: &[String],
) -> Result<std::collections::HashMap<String, String>, StoreError> {
    let mut conn = pool.acquire().await?;
    targets_for_conn(&mut conn, tenant_id, ids).await
}

/// Read the lag state of many pipelines in one query — the list and detail
/// routes' shape (plan D8). Pipelines with no state row are simply absent
/// from the returned map, and the route reports `not_measured` for them.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn list_lag_states(
    pool: &PgPool,
    pipeline_ids: &[&str],
) -> Result<std::collections::HashMap<String, PipelineLagState>, StoreError> {
    if pipeline_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let sql =
        format!("SELECT {LAG_STATE_COLUMNS} FROM pipeline_lag_state WHERE pipeline_id = ANY($1)");
    // safe: only the constant `LAG_STATE_COLUMNS` is formatted in; values are bound.
    let rows: Vec<LagStateRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(pipeline_ids)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let state = PipelineLagState::from(row);
            (state.pipeline_id.clone(), state)
        })
        .collect())
}

/// Write one lag check's whole outcome, inserting the row on the first
/// check. Idempotent per check: the same [`LagStateUpdate`] written twice
/// leaves the same state, which is what a sensor retry needs (the check
/// itself is decided by the caller, not by this function).
///
/// The `pipeline_id` is bound, never interpolated; every value is bound.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails, including the
/// `pipeline_definition` foreign key when no such pipeline exists and the
/// table CHECK when `last_status` is outside its fixed vocabulary or a
/// request carries only one half of its pair.
pub async fn upsert_lag_state(
    pool: &PgPool,
    update: &LagStateUpdate,
) -> Result<PipelineLagState, StoreError> {
    let mut conn = pool.acquire().await?;
    upsert_lag_state_conn(&mut conn, update).await
}

/// In-transaction variant of [`upsert_lag_state`].
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the database query fails.
pub async fn upsert_lag_state_conn(
    conn: &mut sqlx::PgConnection,
    update: &LagStateUpdate,
) -> Result<PipelineLagState, StoreError> {
    let sql = format!(
        "INSERT INTO pipeline_lag_state (pipeline_id, tenant_id, consumed_tokens, \
         consumed_at, pending_since, requested_run_key, requested_tokens, requested_at, \
         request_attempt, last_check_at, last_status, behind_streak) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
         ON CONFLICT (pipeline_id) DO UPDATE SET \
            tenant_id = EXCLUDED.tenant_id, \
            consumed_tokens = EXCLUDED.consumed_tokens, \
            consumed_at = EXCLUDED.consumed_at, \
            pending_since = EXCLUDED.pending_since, \
            requested_run_key = EXCLUDED.requested_run_key, \
            requested_tokens = EXCLUDED.requested_tokens, \
            requested_at = EXCLUDED.requested_at, \
            request_attempt = EXCLUDED.request_attempt, \
            last_check_at = EXCLUDED.last_check_at, \
            last_status = EXCLUDED.last_status, \
            behind_streak = EXCLUDED.behind_streak \
         RETURNING {LAG_STATE_COLUMNS}"
    );
    // safe: only the constant `LAG_STATE_COLUMNS` is formatted in; values are bound.
    let row: LagStateRow = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(&update.pipeline_id)
        .bind(update.tenant_id)
        .bind(&update.consumed_tokens)
        .bind(update.consumed_at)
        .bind(update.pending_since)
        .bind(&update.requested_run_key)
        .bind(&update.requested_tokens)
        .bind(update.requested_at)
        .bind(update.request_attempt)
        .bind(update.last_check_at)
        .bind(&update.last_status)
        .bind(update.behind_streak)
        .fetch_one(&mut *conn)
        .await?;
    Ok(PipelineLagState::from(row))
}

/// BLD-22 review fix (SHOULD-FIX S4): read lag states for every id in `ids`
/// on an existing connection via a plain `SELECT` — no placeholder
/// `INSERT ... ON CONFLICT` and no `FOR UPDATE` row locks.
///
/// Phase 1 of `run_lag_check` takes a consistent read-only snapshot before
/// releasing the `PostgreSQL` connection for Phase 2 external network I/O;
/// missing-row seeding and `FOR UPDATE` locking happen in Phase 3 via
/// [`lock_lag_states_ordered`].
///
/// Matches [`lock_lag_states_ordered`]'s return contract so Phase 3 can
/// compare the re-locked map directly against the Phase 1 snapshot (`PartialEq`
/// on [`PipelineLagState`]):
/// - keys are every deduplicated id in sorted order,
/// - a missing row or a row whose `last_check_at IS NULL` maps to `None`.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if a query fails.
pub async fn read_lag_states_ordered_conn(
    conn: &mut sqlx::PgConnection,
    ids: &[String],
) -> Result<std::collections::BTreeMap<String, Option<PipelineLagState>>, StoreError> {
    let mut ordered: Vec<&str> = ids.iter().map(String::as_str).collect();
    ordered.sort_unstable();
    ordered.dedup();
    if ordered.is_empty() {
        return Ok(std::collections::BTreeMap::new());
    }

    let sql = format!(
        "SELECT {LAG_STATE_COLUMNS} FROM pipeline_lag_state WHERE pipeline_id = ANY($1) \
         ORDER BY pipeline_id"
    );
    // safe: only the constant `LAG_STATE_COLUMNS` is formatted in; values are bound.
    let rows: Vec<LagStateRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(&ordered)
        .fetch_all(&mut *conn)
        .await?;
    let mut map = std::collections::BTreeMap::new();
    for row in rows {
        let pid = row.pipeline_id.clone();
        let state = if row.last_check_at.is_none() {
            None
        } else {
            Some(PipelineLagState::from(row))
        };
        map.insert(pid, state);
    }
    for id in &ordered {
        map.entry((*id).to_owned()).or_insert(None);
    }
    Ok(map)
}

/// BLD-2 review R3 BLOCKER 2 / decision R12; BLD-2 review R4 SHOULD-FIX 1:
/// lock P's row AND every U row of the chain in ONE statement before any
/// read-modify-write, so two overlapping checks can never hold the same
/// rows in different orders. The function owns the order — it sorts and
/// dedups `ids` itself (the missing-row INSERTs then also run in sorted
/// order) and returns a [`std::collections::BTreeMap`], so a caller
/// observing the map observes the same sorted-key snapshot no matter how
/// it collected the chain.
///
/// A lag state whose row has never been checked (`last_check_at IS NULL`)
/// maps to `None`, the same shape [`PipelineLagState`] picks from.
///
/// BLD-2 review R5 SHOULD-FIX 3, measured on the tests this function is
/// pinned by (both in `tests/pipelines.rs`): the sort below owns the
/// missing-row INSERT order — a `BEFORE INSERT` probe fails without it,
/// because that loop has no `ORDER BY` to save it — while the ROW locks
/// are taken in the order of the statement's own `ORDER BY pipeline_id`.
/// Both halves are asserted rather than assumed; a caller that ever locks
/// the rows one statement at a time inherits the sorted order from HERE,
/// which is what the contention test is there to say.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if a query fails.
pub async fn lock_lag_states_ordered(
    conn: &mut sqlx::PgConnection,
    ids: &[String],
    tenant_id: Option<Uuid>,
) -> Result<std::collections::BTreeMap<String, Option<PipelineLagState>>, StoreError> {
    let mut ordered: Vec<&str> = ids.iter().map(String::as_str).collect();
    // `sort_unstable`: a `&str` slice needs no stable order for this use
    // (inserts then reads, all against one key set); caught mid-round, R4.
    ordered.sort_unstable();
    ordered.dedup();
    if ordered.is_empty() {
        return Ok(std::collections::BTreeMap::new());
    }

    for id in &ordered {
        sqlx::query(
            "INSERT INTO pipeline_lag_state (pipeline_id, tenant_id) VALUES ($1, $2) \
             ON CONFLICT (pipeline_id) DO NOTHING",
        )
        .bind(id)
        .bind(tenant_id)
        .execute(&mut *conn)
        .await?;
    }

    let sql = format!(
        "SELECT {LAG_STATE_COLUMNS} FROM pipeline_lag_state WHERE pipeline_id = ANY($1) \
         ORDER BY pipeline_id FOR UPDATE"
    );
    // safe: only the constant `LAG_STATE_COLUMNS` is formatted in; values are bound.
    let rows: Vec<LagStateRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(&ordered)
        .fetch_all(&mut *conn)
        .await?;
    let mut map = std::collections::BTreeMap::new();
    for row in rows {
        let pid = row.pipeline_id.clone();
        let state = if row.last_check_at.is_none() {
            None
        } else {
            Some(PipelineLagState::from(row))
        };
        map.insert(pid, state);
    }
    for id in &ordered {
        map.entry(id.to_string()).or_insert(None);
    }
    Ok(map)
}

/// How many recent rows [`record_lag_check_cycle`] retains in
/// `pipeline_lag_check_cycle` (`BLD-24` / migration `0166`). Pruning by `id <=
/// new_id - LAG_CHECK_CYCLE_RETENTION` keeps the table O(1) to query without
/// depending on wall-clock time (so tests with synthetic clocks stay clean).
const LAG_CHECK_CYCLE_RETENTION: i64 = 100;

/// One completed batch lag-check cycle recorded in `pipeline_lag_check_cycle`
/// (`BLD-24` / migration `0166`).
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct LagCheckCycle {
    /// Monotonic cycle identifier.
    pub id: i64,
    /// When the batch evaluation started.
    pub started_at: OffsetDateTime,
    /// When the batch evaluation finished.
    pub finished_at: OffsetDateTime,
    /// How many active lag pipelines finished evaluating in this cycle.
    pub checked_count: i32,
    /// How many active lag pipelines were left unchecked when the per-call
    /// time budget expired (`0` when the whole fleet fit inside the budget).
    pub waiting_count: i32,
    /// `true` when the cycle hit its wall-clock time budget before finishing
    /// every active lag pipeline.
    pub budget_exhausted: bool,
}

/// Summary read by `lakehouse-api`'s `Dagster` health probe (`BLD-24` D4a) to
/// detect when batch target-lag checks are falling behind (`waiting_count > 0`
/// or no recent cycle while active lag pipelines exist past the grace window).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LagHealthSummary {
    /// Count of active (`status = 'ready'`) authored pipelines with a
    /// time-based target lag (`target_lag_seconds IS NOT NULL`).
    pub active_lag_count: usize,
    /// Most recent creation or version-change timestamp among active lag
    /// pipelines, used as a grace window before flagging a missing or stale
    /// cycle.
    pub last_lag_write_at: Option<OffsetDateTime>,
    /// Most recent row in `pipeline_lag_check_cycle`, if any cycle has run.
    pub latest_cycle: Option<LagCheckCycle>,
}

/// List every active (`status = 'ready'`) authored pipeline with a time-based
/// target lag (`target_lag_seconds IS NOT NULL`), ordered oldest-checked first
/// (`last_check_at ASC NULLS FIRST, p.id ASC`) so no pipeline starves when a
/// batch cycle exhausts its time budget (`BLD-24` D4a).
///
/// `paused` and `draft` pipelines are excluded, and `target_lag_downstream`
/// pipelines are excluded because they are evaluated through their reading
/// time-lag pipelines rather than polled directly.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn list_active_lag_pipelines_ordered(pool: &PgPool) -> Result<Vec<Pipeline>, StoreError> {
    let sql = format!(
        "SELECT {PIPELINE_COLUMNS_QUALIFIED} \
         FROM pipeline_definition p \
         LEFT JOIN pipeline_lag_state s ON s.pipeline_id = p.id \
         WHERE p.status = 'ready' AND p.target_lag_seconds IS NOT NULL \
         ORDER BY s.last_check_at ASC NULLS FIRST, p.id ASC"
    );
    // safe: only the constant `PIPELINE_COLUMNS_QUALIFIED` is formatted in; there are no caller values.
    let rows: Vec<PipelineRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(Pipeline::from).collect())
}

/// Persist one batch lag-check cycle outcome to `pipeline_lag_check_cycle` and
/// prune rows older than [`LAG_CHECK_CYCLE_RETENTION`] cycles (`BLD-24` D4a).
///
/// # Errors
///
/// Returns [`StoreError::Database`] if inserting or pruning fails.
pub async fn record_lag_check_cycle(
    pool: &PgPool,
    started_at: OffsetDateTime,
    finished_at: OffsetDateTime,
    checked_count: i32,
    waiting_count: i32,
    budget_exhausted: bool,
) -> Result<LagCheckCycle, StoreError> {
    let row: LagCheckCycle = sqlx::query_as(
        "INSERT INTO pipeline_lag_check_cycle \
             (started_at, finished_at, checked_count, waiting_count, budget_exhausted) \
         VALUES ($1, $2, $3, $4, $5) \
         RETURNING id, started_at, finished_at, checked_count, waiting_count, budget_exhausted",
    )
    .bind(started_at)
    .bind(finished_at)
    .bind(checked_count)
    .bind(waiting_count)
    .bind(budget_exhausted)
    .fetch_one(pool)
    .await?;

    let prune_before = row.id.saturating_sub(LAG_CHECK_CYCLE_RETENTION);
    if prune_before > 0 {
        sqlx::query("DELETE FROM pipeline_lag_check_cycle WHERE id <= $1")
            .bind(prune_before)
            .execute(pool)
            .await?;
    }
    Ok(row)
}

/// Return the most recent batch lag-check cycle, or `None` if no cycle has
/// been recorded yet (`BLD-24` D4a).
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn latest_lag_check_cycle(pool: &PgPool) -> Result<Option<LagCheckCycle>, StoreError> {
    let row: Option<LagCheckCycle> = sqlx::query_as(
        "SELECT id, started_at, finished_at, checked_count, waiting_count, budget_exhausted \
         FROM pipeline_lag_check_cycle \
         ORDER BY finished_at DESC, id DESC \
         LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Active lag-pipeline count, most recent lag-pipeline write timestamp, and
/// latest batch cycle in two lightweight queries (`BLD-24` D4a).
///
/// # Errors
///
/// Returns [`StoreError::Database`] if either query fails.
pub async fn lag_check_health_summary(pool: &PgPool) -> Result<LagHealthSummary, StoreError> {
    let (count, last_lag_write_at): (i64, Option<OffsetDateTime>) = sqlx::query_as(
        "SELECT \
             COUNT(*) FILTER (WHERE status = 'ready' AND target_lag_seconds IS NOT NULL)::bigint, \
             GREATEST( \
                 MAX(created_at) FILTER (WHERE status = 'ready' AND target_lag_seconds IS NOT NULL), \
                 (SELECT MAX(v.changed_at) \
                    FROM pipeline_definition_version v \
                    JOIN pipeline_definition p ON p.id = v.pipeline_id \
                   WHERE p.status = 'ready' AND p.target_lag_seconds IS NOT NULL) \
             ) \
         FROM pipeline_definition",
    )
    .fetch_one(pool)
    .await?;
    let latest_cycle = latest_lag_check_cycle(pool).await?;
    Ok(LagHealthSummary {
        active_lag_count: usize::try_from(count).unwrap_or(0),
        last_lag_write_at,
        latest_cycle,
    })
}

/// Re-check which of `ids` are still in `status = 'ready'` in one query
/// (`BLD-24` D4a Opus R1 S2).
///
/// Called by `pipeline_lag::run_batch_with_config` right before returning
/// `Decision::Run` decisions so a pipeline paused mid-batch never gets a stale
/// lag run launched.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn filter_ready_pipeline_ids(
    pool: &PgPool,
    ids: &[String],
) -> Result<std::collections::HashSet<String>, StoreError> {
    if ids.is_empty() {
        return Ok(std::collections::HashSet::new());
    }
    let ready: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM pipeline_definition WHERE id = ANY($1) AND status = 'ready'",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(ready.into_iter().collect())
}

/// How many recent rows [`record_pipeline_trigger_checks`] retains per
/// `(pipeline_id, sensor_kind)` in `pipeline_trigger_check` (`BLD-24` D4b,
/// migration `0167`). Matches `MAX_TICKS` (50) on `/schedule-ticks` so the
/// table stays strictly bounded without losing any visible tick history.
pub const TRIGGER_CHECK_RETENTION_PER_PIPELINE: i64 = 50;

/// One per-pipeline tick outcome emitted by a consolidated trigger sensor
/// (`authored_dependency_sensor` or `authored_chain_sensor`, `BLD-24` D4b).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPipelineTriggerCheck {
    /// Authored pipeline id (`pl-...`).
    pub pipeline_id: String,
    /// `"dependency"` or `"chain"`.
    pub sensor_kind: String,
    /// `"SKIPPED"`, `"SUCCESS"`, `"FAILURE"`, or `"STARTED"`.
    pub status: String,
    /// Tick evaluation timestamp.
    pub checked_at: OffsetDateTime,
    /// Run id launched on this tick, if any.
    pub run_id: Option<String>,
    /// Human-readable skip reason when `status == "SKIPPED"`.
    pub skip_reason: Option<String>,
}

/// One persisted row from `pipeline_trigger_check` (`BLD-24` D4b, migration
/// `0167`).
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct PipelineTriggerCheck {
    /// Monotonic tick identifier.
    pub id: i64,
    /// Authored pipeline id (`pl-...`).
    pub pipeline_id: String,
    /// `"dependency"` or `"chain"`.
    pub sensor_kind: String,
    /// `"SKIPPED"`, `"SUCCESS"`, `"FAILURE"`, or `"STARTED"`.
    pub status: String,
    /// Tick evaluation timestamp.
    pub checked_at: OffsetDateTime,
    /// Run id launched on this tick, if any.
    pub run_id: Option<String>,
    /// Human-readable skip reason when `status == "SKIPPED"`.
    pub skip_reason: Option<String>,
}

/// Insert a batch of per-pipeline trigger checks in one `UNNEST` statement and
/// prune older rows beyond [`TRIGGER_CHECK_RETENTION_PER_PIPELINE`] per
/// `(pipeline_id, sensor_kind)` in the same transaction (`BLD-24` D4b,
/// migration `0167`).
///
/// Joins against `pipeline_definition` during insert so a pipeline deleted
/// concurrently with a sensor tick is silently ignored instead of aborting the
/// rest of the batch on the foreign-key constraint.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if inserting, pruning, or committing fails.
pub async fn record_pipeline_trigger_checks(
    pool: &PgPool,
    checks: &[NewPipelineTriggerCheck],
) -> Result<usize, StoreError> {
    if checks.is_empty() {
        return Ok(0);
    }
    let mut pipeline_ids = Vec::with_capacity(checks.len());
    let mut sensor_kinds = Vec::with_capacity(checks.len());
    let mut statuses = Vec::with_capacity(checks.len());
    let mut checked_ats = Vec::with_capacity(checks.len());
    let mut run_ids = Vec::with_capacity(checks.len());
    let mut skip_reasons = Vec::with_capacity(checks.len());
    let mut touched_ids = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();

    for check in checks {
        pipeline_ids.push(check.pipeline_id.as_str());
        sensor_kinds.push(check.sensor_kind.as_str());
        statuses.push(check.status.as_str());
        checked_ats.push(check.checked_at);
        run_ids.push(check.run_id.as_deref());
        skip_reasons.push(check.skip_reason.as_deref());
        if seen_ids.insert(check.pipeline_id.as_str()) {
            touched_ids.push(check.pipeline_id.as_str());
        }
    }

    let mut tx = pool.begin().await?;
    let inserted = sqlx::query(
        "INSERT INTO pipeline_trigger_check \
             (pipeline_id, sensor_kind, status, checked_at, run_id, skip_reason) \
         SELECT u.pipeline_id, u.sensor_kind, u.status, u.checked_at, u.run_id, u.skip_reason \
         FROM UNNEST($1::text[], $2::text[], $3::text[], $4::timestamptz[], $5::text[], $6::text[]) \
              AS u(pipeline_id, sensor_kind, status, checked_at, run_id, skip_reason) \
         JOIN pipeline_definition p ON p.id = u.pipeline_id",
    )
    .bind(&pipeline_ids)
    .bind(&sensor_kinds)
    .bind(&statuses)
    .bind(&checked_ats)
    .bind(&run_ids)
    .bind(&skip_reasons)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    if inserted > 0 {
        sqlx::query(
            "DELETE FROM pipeline_trigger_check t \
             USING ( \
                 SELECT id, \
                        ROW_NUMBER() OVER ( \
                            PARTITION BY pipeline_id, sensor_kind \
                            ORDER BY checked_at DESC, id DESC \
                        ) AS rn \
                 FROM pipeline_trigger_check \
                 WHERE pipeline_id = ANY($1) \
             ) ranked \
             WHERE t.id = ranked.id \
               AND ranked.rn > $2",
        )
        .bind(&touched_ids)
        .bind(TRIGGER_CHECK_RETENTION_PER_PIPELINE)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(usize::try_from(inserted).unwrap_or(usize::MAX))
}

/// Read the newest `limit` trigger check ticks for `pipeline_id`, newest first
/// (`BLD-24` D4b, backing `GET /api/pipelines/{id}/schedule-ticks`).
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn list_pipeline_trigger_checks(
    pool: &PgPool,
    pipeline_id: &str,
    limit: i64,
) -> Result<Vec<PipelineTriggerCheck>, StoreError> {
    let rows: Vec<PipelineTriggerCheck> = sqlx::query_as(
        "SELECT id, pipeline_id, sensor_kind, status, checked_at, run_id, skip_reason \
         FROM pipeline_trigger_check \
         WHERE pipeline_id = $1 \
         ORDER BY checked_at DESC, id DESC \
         LIMIT $2",
    )
    .bind(pipeline_id)
    .bind(limit.max(0))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Set (or clear, with `None`) a pipeline's target lag — the store half of
/// `PUT /api/pipelines/{id}/target-lag` (plan D8). Returns the updated
/// pipeline, or `None` when no pipeline with `id` exists (the route's 404).
///
/// A `None` target lag clears BOTH columns, which is what makes plan D3's
/// "removing the lag returns the pipeline to its schedule" true: the stored
/// `schedule`/`depends_on` were never touched while the lag was set.
///
/// Deliberately NOT writing a `pipeline_definition_version` row, unlike
/// [`update_pipeline`]: that snapshot type has no target-lag field, so
/// stamping one would record a definition it cannot restore — a restore
/// would silently keep (or drop) a lag the snapshot never carried. The
/// change is recorded by the route's audit event instead
/// (`pipeline.target_lag.set`, plan D8), which names what changed without
/// claiming the history is a complete definition. Adding the field to
/// [`PipelineDefinitionSnapshot`] (and to the COALESCE-based
/// [`UpdatePipelineInput`], whose "absent means unchanged" convention
/// cannot express "restore to no lag") is a separate decision, not one to
/// smuggle in here.
///
/// # Errors
///
/// Returns [`StoreError::Database`] on any failure, including the CHECK
/// constraint rejecting a lag outside `1..=10080` minutes when a caller
/// bypassed the route's own validation.
pub async fn set_target_lag(
    pool: &PgPool,
    id: &str,
    target_lag: Option<TargetLag>,
) -> Result<Option<Pipeline>, StoreError> {
    let mut tx = pool.begin().await?;
    let (seconds, downstream) = target_lag.map_or((None, false), TargetLag::columns);
    let sql = format!(
        "UPDATE pipeline_definition \
         SET target_lag_seconds = $2, target_lag_downstream = $3 \
         WHERE id = $1 RETURNING {PIPELINE_COLUMNS}"
    );
    // safe: only the constant `PIPELINE_COLUMNS` is formatted in; values are bound.
    let row: Option<PipelineRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(id)
        .bind(seconds)
        .bind(downstream)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if target_lag.is_some()
        && let Some(cycle) = find_target_lag_cycle_conn(&mut tx, id).await?
    {
        return Err(StoreError::Validation(format!(
            "target lag would create a cycle: {}",
            cycle.join(" -> ")
        )));
    }
    tx.commit().await?;
    Ok(Some(Pipeline::from(row)))
}

/// The one predicate that answers "does a pipeline with a target lag read
/// this candidate's target, either as its `source` or through `depends_on`?"
///
/// BLD-6 D1: [`count_lag_pipelines_reading`] (one candidate at a time) and
/// [`lag_pipelines_without_readers`] (the batch) used to carry a hand-copied
/// copy of this predicate each — the per-row one spelled with `$1`/`$2`/`$3`,
/// the batched one with `c.id`/`c.target`/`c.tenant_id` — so a change to one
/// silently broke the other while the batched doc still claimed the two
/// answers "cannot drift". They now build their SQL from this one function,
/// so they cannot drift by construction.
///
/// The three arguments are SQL *expressions* naming the candidate, never
/// values: the per-row query passes `"$1"`, `"$2"`, `"$3"`, the batch passes
/// `"c.id"`, `"c.target"`, `"c.tenant_id"`. Every one of them is a
/// compile-time constant, which is what makes the `format!` at the two call
/// sites safe — the candidate's own values stay bound.
fn lag_reader_predicate(
    candidate_id: &str,
    candidate_target: &str,
    candidate_tenant: &str,
) -> String {
    // BLD-17 P8: a lag pipeline reads a candidate when it reads the
    // candidate's target, reads one of the candidate's PUBLISHED tables (a
    // published table is one of its pipeline's outputs everywhere the product
    // asks who writes a table), or names a pipeline whose target it reads
    // through `depends_on`. The `depends_on` clause stays about that
    // pipeline's declared output: a dependency asks for its success, not for
    // every table it writes.
    format!(
        "p.tenant_id = {candidate_tenant} \
         AND p.id != {candidate_id} \
         AND (p.target_lag_seconds IS NOT NULL OR p.target_lag_downstream) \
         AND ({candidate_target} = ANY (p.input_tables) \
              OR EXISTS ( \
                SELECT 1 FROM pipeline_definition c \
                WHERE c.id = {candidate_id} AND c.published_tables && p.input_tables) \
              OR EXISTS ( \
                SELECT 1 FROM unnest(p.depends_on) AS up(id) \
                JOIN pipeline_definition u ON u.id = up.id \
                WHERE u.tenant_id = {candidate_tenant} AND u.target = {candidate_target}))"
    )
}

// BLD-2 review R3 SHOULD-FIX 5: an orphaned `lag_pipelines_reading` paragraph
// (the function it described no longer exists) was glued onto this doc.
/// How many pipelines with a target lag read `target` (other than `pipeline_id`
/// itself) — plan D7's honest note ("Downstream: no pipeline with a target lag
/// reads this table") needs this number, and the page must not have to infer it.
///
/// BLD-6 D1: the reader predicate is written once, in
/// [`lag_reader_predicate`]; the batched form
/// ([`lag_pipelines_without_readers`]) builds its SQL from the same
/// function, so the two answers cannot drift.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
/// BLD-2 review R1 decision R3 / SHOULD-FIX 9: tenant-scoped
pub async fn count_lag_pipelines_reading(
    pool: &PgPool,
    pipeline_id: &str,
    target: &str,
    tenant_id: Option<Uuid>,
) -> Result<i64, StoreError> {
    let Some(tenant_id) = tenant_id else {
        return Ok(0);
    };
    let sql = format!(
        "SELECT count(*)::bigint FROM pipeline_definition p \
         WHERE {}",
        lag_reader_predicate("$1", "$2", "$3")
    );
    // safe: only constant expressions are formatted in; values are bound (SEC-41).
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(pipeline_id)
        .bind(target)
        .bind(tenant_id)
        .fetch_one(pool)
        .await?;
    Ok(count)
}

/// The batched form of [`count_lag_pipelines_reading`]: which of
/// `candidates` — `(id, target, tenant_id)` — no lag pipeline reads.
///
/// `downstream_without_readers` used to call [`count_lag_pipelines_reading`]
/// once per downstream candidate, which is one pool checkout per row. One
/// statement answers all of them, with the SAME predicate (a pipeline with a
/// target lag whose source is the candidate's target, or whose `depends_on`
/// names a pipeline whose target is), so the batched answer cannot drift
/// from the per-row one the check still uses. `unnest` of three parallel
/// arrays rather than `= ANY($1)` because each candidate pairs its own
/// target and tenant, which one array cannot express.
///
/// A tenantless candidate (`tenant_id` NULL) matches no reader, exactly as
/// `count_lag_pipelines_reading` answers `0` for one without querying.
///
/// BLD-6 D1: the predicate is written once, in [`lag_reader_predicate`], and
/// both queries build their SQL from it — that is what makes "cannot drift"
/// true rather than merely intended. D3: the store test
/// `the_batched_lag_reader_check_agrees_with_the_per_row_count` is what
/// keeps the two answers in step, one fixture covering every clause of the
/// predicate.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn lag_pipelines_without_readers(
    pool: &PgPool,
    candidates: &[(&str, &str, Option<Uuid>)],
) -> Result<Vec<String>, StoreError> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<&str> = candidates.iter().map(|c| c.0).collect();
    let targets: Vec<&str> = candidates.iter().map(|c| c.1).collect();
    let tenants: Vec<Option<Uuid>> = candidates.iter().map(|c| c.2).collect();
    let sql = format!(
        "SELECT c.id FROM unnest($1::text[], $2::text[], $3::uuid[]) \
         AS c(id, target, tenant_id) \
         WHERE NOT EXISTS ( \
           SELECT 1 FROM pipeline_definition p \
           WHERE {}) \
         ORDER BY c.id",
        lag_reader_predicate("c.id", "c.target", "c.tenant_id")
    );
    // safe: only constant expressions are formatted in; values are bound (SEC-41).
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(&ids)
        .bind(&targets)
        .bind(&tenants)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Upstream pipelines whose target lag is `downstream`, and whose target is
/// read by `pipeline` (directly as its source, or through `depends_on`).
/// BLD-2 review R1 decision R3 / SHOULD-FIX 9: tenant-scoped.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
/// BLD-2 review R3 BLOCKER 2 / decision R13: read upstream pipelines on existing connection
pub async fn upstream_downstream_pipelines_conn(
    conn: &mut sqlx::PgConnection,
    pipeline: &Pipeline,
) -> Result<Vec<Pipeline>, StoreError> {
    let Some(tenant_id) = pipeline.tenant_id else {
        return Ok(Vec::new());
    };
    // BLD-1 part 1 / D11: every input this pipeline reads, not just the
    // first.
    let mut input_tables = input_tables_of(pipeline);
    for target in targets_for_conn(conn, Some(tenant_id), &pipeline.depends_on)
        .await?
        .into_values()
    {
        input_tables.push(target);
    }
    input_tables.sort();
    input_tables.dedup();

    // BLD-17 P8: a downstream pipeline that publishes one of this pipeline's
    // inputs is as downstream of it as one whose target is that input.
    let sql = format!(
        "SELECT {PIPELINE_COLUMNS} FROM pipeline_definition          WHERE target_lag_downstream = true            AND tenant_id = $4            AND id != $1            AND (target = ANY($2) OR published_tables && $2 OR id = ANY($3))          ORDER BY id"
    );
    // safe: only the constant `PIPELINE_COLUMNS` is formatted in; values are bound.
    let rows: Vec<PipelineRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(&pipeline.id)
        .bind(&input_tables)
        .bind(&pipeline.depends_on)
        .bind(tenant_id)
        .fetch_all(&mut *conn)
        .await?;
    Ok(rows.into_iter().map(Pipeline::from).collect())
}

async fn visit_downstream_chain_conn(
    conn: &mut sqlx::PgConnection,
    node: &Pipeline,
    visited: &mut std::collections::HashSet<String>,
    order: &mut Vec<Pipeline>,
) -> Result<(), StoreError> {
    let upstreams = upstream_downstream_pipelines_conn(conn, node).await?;
    for u in upstreams {
        if visited.insert(u.id.clone()) {
            Box::pin(visit_downstream_chain_conn(conn, &u, visited, order)).await?;
            order.push(u);
        }
    }
    Ok(())
}

/// BLD-2 review R3 BLOCKER 2 / decision R13: discover chain on an existing connection
///
/// # Errors
///
/// Returns [`StoreError::Database`] if any query fails.
pub async fn upstream_downstream_chain_conn(
    conn: &mut sqlx::PgConnection,
    pipeline: &Pipeline,
) -> Result<Vec<Pipeline>, StoreError> {
    if pipeline.tenant_id.is_none() {
        return Ok(Vec::new());
    }
    let mut visited = std::collections::HashSet::new();
    let mut order = Vec::new();

    visit_downstream_chain_conn(conn, pipeline, &mut visited, &mut order).await?;
    Ok(order)
}

/// Read immediate upstream pipelines marked `target_lag_downstream = true`.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if acquiring a connection or querying fails.
pub async fn upstream_downstream_pipelines(
    pool: &PgPool,
    pipeline: &Pipeline,
) -> Result<Vec<Pipeline>, StoreError> {
    let mut conn = pool.acquire().await?;
    upstream_downstream_pipelines_conn(&mut conn, pipeline).await
}

/// The chain of upstream downstream pipelines, deepest first.
///
/// Walks every downstream input (BLD-2 review R1 BLOCKER 6). Because
/// [`find_target_lag_cycle`] refuses cycles among lag pipelines at write time,
/// this walk is guaranteed to terminate.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if any query fails.
pub async fn upstream_downstream_chain(
    pool: &PgPool,
    pipeline: &Pipeline,
) -> Result<Vec<Pipeline>, StoreError> {
    let mut conn = pool.acquire().await?;
    upstream_downstream_chain_conn(&mut conn, pipeline).await
}

/// Helper DFS for cycle detection starting from `current` and looking for
/// `target`, following `upstream_of` (BLD-2 review R1 SHOULD-FIX 10: the
/// upstream set is the tenant-scoped one, so a cycle must be made of
/// pipelines the same tenant owns).
fn dfs_cycle(
    current: &str,
    target: &str,
    upstream_of: &impl Fn(&str) -> Vec<String>,
    path: &mut Vec<String>,
    visited: &mut std::collections::HashSet<String>,
) -> bool {
    for up in upstream_of(current) {
        if up == target {
            path.push(up);
            return true;
        }
        if visited.insert(up.clone()) {
            path.push(up.clone());
            if dfs_cycle(&up, target, upstream_of, path, visited) {
                return true;
            }
            path.pop();
        }
    }
    false
}

/// BLD-2 plan D7's write-time rule: a pipeline with a target lag may not
/// (transitively) read the table it writes. A lag pipeline whose input is
/// another lag pipeline's output would otherwise ask for a run inside the
/// run it is waiting for — forever, in the worst case.
///
/// `Ok(None)` means acyclic, which is every pipeline that is not its own
/// upstream. `Ok(Some(path))` is the cycle, starting and ending at
/// `pipeline_id`, for the refusal message.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if either query fails.
pub async fn find_target_lag_cycle(
    pool: &PgPool,
    pipeline_id: &str,
) -> Result<Option<Vec<String>>, StoreError> {
    let mut conn = pool.acquire().await?;
    find_target_lag_cycle_conn(&mut conn, pipeline_id).await
}

/// In-transaction variant of [`find_target_lag_cycle`], so a write can check
/// before committing.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if either query fails.
pub async fn find_target_lag_cycle_conn(
    conn: &mut sqlx::PgConnection,
    pipeline_id: &str,
) -> Result<Option<Vec<String>>, StoreError> {
    // BLD-2 review R1 decision R3 / SHOULD-FIX 9: tenant-scoped
    let row: Option<(Option<Uuid>,)> =
        sqlx::query_as("SELECT tenant_id FROM pipeline_definition WHERE id = $1")
            .bind(pipeline_id)
            .fetch_optional(&mut *conn)
            .await?;

    let Some((Some(tenant_id),)) = row else {
        return Ok(None);
    };

    // BLD-17 P8: every table a row writes is one of its outputs — its target
    // and its published tables. `target_of` keeps the declared output, which
    // is what a `depends_on` edge asks for.
    let targets = sqlx::query_as::<_, (String, String, Vec<String>)>(
        "SELECT id, target, published_tables FROM pipeline_definition WHERE tenant_id = $1",
    )
    .bind(tenant_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut target_of: std::collections::HashMap<String, String> =
        std::collections::HashMap::with_capacity(targets.len());
    let mut outputs_of: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::with_capacity(targets.len());
    for (id, target, published) in targets {
        let mut outputs = vec![target.clone()];
        outputs.extend(published);
        outputs_of.insert(id.clone(), outputs);
        target_of.insert(id, target);
    }

    // BLD-1 part 1 / D11: a cycle can run through a SECOND input, so the walk
    // reads every input's location; `source` is the fallback for a row that
    // predates the column.
    let lag_rows = sqlx::query_as::<_, (String, Vec<String>, String, Vec<String>)>(
        "SELECT id, input_tables, source, depends_on FROM pipeline_definition \
         WHERE tenant_id = $1 AND (target_lag_seconds IS NOT NULL OR target_lag_downstream)",
    )
    .bind(tenant_id)
    .fetch_all(&mut *conn)
    .await?;

    let upstream_of = |id: &str| -> Vec<String> {
        let Some((_, input_tables, source, depends_on)) =
            lag_rows.iter().find(|(pid, ..)| pid == id)
        else {
            return Vec::new();
        };
        let mut inputs = input_tables_or_source(input_tables, source);
        for up in depends_on {
            if let Some(target) = target_of.get(up) {
                inputs.push(target.clone());
            }
        }
        inputs.sort();
        inputs.dedup();
        lag_rows
            .iter()
            .filter(|(pid, ..)| {
                outputs_of
                    .get(pid)
                    .is_some_and(|outputs| outputs.iter().any(|table| inputs.contains(table)))
            })
            .map(|(pid, ..)| pid.clone())
            .collect()
    };

    let mut path = vec![pipeline_id.to_owned()];
    let mut visited = std::collections::HashSet::new();
    if dfs_cycle(
        pipeline_id,
        pipeline_id,
        &upstream_of,
        &mut path,
        &mut visited,
    ) {
        return Ok(Some(path));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn serialized_field_names_match_the_typescript_contract() {
        let pipeline = Pipeline {
            incremental_column: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            id: "pl-x".to_owned(),
            name: "n".to_owned(),
            kind: "batch".to_owned(),
            status: "draft".to_owned(),
            owner: "o".to_owned(),
            source: "s".to_owned(),
            input_tables: vec!["s".to_owned()],
            published_tables: Vec::new(),
            target: "t".to_owned(),
            connector_id: None,
            source_asset_id: None,
            target_asset_id: None,
            schedule: "manual".to_owned(),
            last_run_at: Some("2026-01-01T00:00:00.000Z".to_owned()),
            next_run_at: None,
            sla_ok: Some(true),
            freshness_lag_seconds: Some(0),
            max_retries: 2,
            description: None,
            depends_on: Vec::new(),
            // F2.3: a `None` here is the default-unassigned case; the
            // `skip_serializing_if = "Option::is_none"` on the struct
            // keeps `tenantId` out of the wire payload, matching the
            // pre-F2.3 assertion that only the listed fields appear.
            tenant_id: None,
            // BLD-2: the no-lag case, which still serializes as an
            // explicit `targetLag: null` (see `Pipeline::target_lag`).
            target_lag: None,
            // BLD-1 / D1: `None` for the same reason as `tenant_id` above —
            // the `skip_serializing_if` keeps `runAs` out of the payload when
            // no author is assigned, so this assertion still holds for an
            // unassigned pipeline.
            run_as: None,
        };
        let value = serde_json::to_value(&pipeline).unwrap();
        for key in [
            "id",
            "name",
            "kind",
            "status",
            "owner",
            "source",
            "target",
            "schedule",
            "lastRunAt",
            "slaOk",
            "freshnessLagSeconds",
            "dependsOn",
            "maxRetries",
            // BLD-12: the materialization config is on every pipeline row,
            // so list/detail and the compile payload share one shape.
            "incrementalStrategy",
            "partitionGranularity",
            "lookbackHours",
            // BLD-2: always present, `null` when the pipeline has no
            // target lag — one shape on every row.
            "targetLag",
        ] {
            assert!(value.get(key).is_some(), "Pipeline is missing `{key}`");
        }
        assert!(value.get("connectorId").is_none());
        assert!(value.get("nextRunAt").is_none());
    }

    /// BLD-12: an incremental pipeline's cursor column is on the wire too
    /// (it is skipped for a batch row), and every value is the real stored
    /// one — never a default substituted by the serializer.
    #[test]
    fn incremental_pipeline_serializes_its_materialization_config_in_camel_case() {
        let mut pipeline = Pipeline {
            id: "pl-x".to_owned(),
            name: "n".to_owned(),
            kind: "incremental".to_owned(),
            status: "ready".to_owned(),
            incremental_column: Some("event_time".to_owned()),
            incremental_strategy: "partition_replace".to_owned(),
            partition_granularity: "month".to_owned(),
            lookback_hours: 36,
            owner: "o".to_owned(),
            source: "s".to_owned(),
            input_tables: vec!["s".to_owned()],
            published_tables: Vec::new(),
            target: "t".to_owned(),
            connector_id: None,
            source_asset_id: None,
            target_asset_id: None,
            schedule: "manual".to_owned(),
            last_run_at: None,
            next_run_at: None,
            sla_ok: None,
            freshness_lag_seconds: None,
            max_retries: 2,
            description: None,
            depends_on: Vec::new(),
            tenant_id: None,
            target_lag: None,
            run_as: None,
        };
        let value = serde_json::to_value(&pipeline).unwrap();
        assert_eq!(value["incrementalColumn"], serde_json::json!("event_time"));
        assert_eq!(
            value["incrementalStrategy"],
            serde_json::json!("partition_replace")
        );
        assert_eq!(value["partitionGranularity"], serde_json::json!("month"));
        assert_eq!(value["lookbackHours"], serde_json::json!(36));
        pipeline.incremental_column = None;
        let value = serde_json::to_value(&pipeline).unwrap();
        assert!(value.get("incrementalColumn").is_none());
    }

    #[test]
    fn authored_pipeline_with_no_stored_run_reports_never_ran_and_no_sla() {
        // `0048_pipeline_never_run.sql` dropped `last_run_at`/
        // `freshness_lag_seconds`'s fabricated `now()`/`0` defaults, so a
        // freshly authored row genuinely stores `NULL` for both — this
        // fixture proves `Pipeline::from` reports that faithfully rather
        // than substituting a placeholder. `sla_ok` still has no migration
        // behind it (`WS5`), so it stays hardcoded `None` regardless of
        // what the row would say.
        let row = PipelineRow {
            incremental_column: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            id: "pl-x".to_owned(),
            name: "n".to_owned(),
            kind: "batch".to_owned(),
            status: "draft".to_owned(),
            owner: "o".to_owned(),
            source: "s".to_owned(),
            input_tables: vec!["s".to_owned()],
            published_tables: Vec::new(),
            target: "t".to_owned(),
            connector_id: None,
            source_asset_id: None,
            target_asset_id: None,
            schedule: "manual".to_owned(),
            last_run_at: None,
            next_run_at: None,
            freshness_lag_seconds: None,
            max_retries: 2,
            description: None,
            depends_on: Vec::new(),
            // F2.3: tenant_id is now a real column on the live row;
            // `None` here matches the "never been assigned a tenant"
            // fixture this test stands for.
            tenant_id: None,
            // BLD-2: a row with neither lag column set.
            target_lag_seconds: None,
            target_lag_downstream: false,
            // BLD-1 / D1: no author assigned (the D2 "does not run" state).
            run_as: None,
        };
        let pipeline = Pipeline::from(row);
        assert_eq!(pipeline.last_run_at, None);
        assert_eq!(pipeline.sla_ok, None);
        assert_eq!(pipeline.freshness_lag_seconds, None);

        let value = serde_json::to_value(&pipeline).unwrap();
        // These must serialize as JSON `null`, not be omitted — `slaOk`/
        // `freshnessLagSeconds` have no `skip_serializing_if`, and
        // `lastRunAt` likewise always appears.
        assert_eq!(value["lastRunAt"], serde_json::Value::Null);
        assert_eq!(value["slaOk"], serde_json::Value::Null);
        assert_eq!(value["freshnessLagSeconds"], serde_json::Value::Null);
    }

    #[test]
    fn authored_pipeline_with_a_stored_run_reports_it_but_still_no_sla() {
        // The mirror of the "never ran" fixture above: once something (a
        // future `WS4` executor) has written a real `last_run_at`/
        // `freshness_lag_seconds`, `Pipeline::from` must surface it — it is
        // no longer a placeholder to override. `sla_ok` still is.
        let ran_at = OffsetDateTime::from_unix_timestamp(1_735_689_600).unwrap();
        let row = PipelineRow {
            incremental_column: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            id: "pl-x".to_owned(),
            name: "n".to_owned(),
            kind: "batch".to_owned(),
            status: "ready".to_owned(),
            owner: "o".to_owned(),
            source: "s".to_owned(),
            input_tables: vec!["s".to_owned()],
            published_tables: Vec::new(),
            target: "t".to_owned(),
            connector_id: None,
            source_asset_id: None,
            target_asset_id: None,
            schedule: "manual".to_owned(),
            last_run_at: Some(ran_at),
            next_run_at: None,
            freshness_lag_seconds: Some(42),
            max_retries: 3,
            description: Some("does a thing".to_owned()),
            depends_on: vec!["pl-up".to_owned(), "ingest_job".to_owned()],
            // F2.3: a row stored with a real tenant surfaces it on
            // the public `Pipeline`. `Some(...)` here exercises the
            // serialization path; `serialized_field_names_match_…` above
            // exercises the `None` / no-serialization path.
            tenant_id: Some(uuid::Uuid::from_u128(42)),
            // BLD-2: the row here stores a 10-minute target, which must
            // come back as the wire union, not as raw seconds.
            target_lag_seconds: Some(600),
            target_lag_downstream: false,
            // BLD-1 / D1: an assigned author round-trips through the row
            // exactly as `tenant_id` above does.
            run_as: Some(uuid::Uuid::from_u128(43)),
        };
        let pipeline = Pipeline::from(row);
        assert_eq!(pipeline.last_run_at, Some(iso_millis(ran_at)));
        assert_eq!(pipeline.sla_ok, None);
        assert_eq!(pipeline.freshness_lag_seconds, Some(42));
        assert_eq!(pipeline.run_as, Some(uuid::Uuid::from_u128(43)));
        assert_eq!(pipeline.description.as_deref(), Some("does a thing"));
        assert_eq!(
            pipeline.depends_on,
            vec!["pl-up".to_owned(), "ingest_job".to_owned()],
            "depends_on must round-trip the text[] column verbatim",
        );
        assert_eq!(pipeline.target_lag, Some(TargetLag::Lag { minutes: 10 }));
    }

    #[test]
    fn slug_id_lowercases_and_strips_punctuation() {
        let id = slug_id("Orders Hourly Rollup!!");
        assert!(id.starts_with("pl-orders-hourly-rollup-"));
    }

    #[test]
    fn slug_id_falls_back_to_new_when_name_has_no_alnum() {
        let id = slug_id("!!!");
        assert!(id.starts_with("pl-new-"));
    }

    #[test]
    fn radix36_matches_js_to_string_36() {
        assert_eq!(radix36(0), "0");
        assert_eq!(radix36(35), "z");
        assert_eq!(radix36(36), "10");
        assert_eq!(radix36(1_787_803_210_075), "mtazvdjv");
    }

    #[test]
    fn pipeline_sla_serializes_camel_case_with_null_for_unset_thresholds() {
        // Mirrors `DatasetSla` in `contracts/pipelines.ts`: the GET
        // response shape must surface both thresholds as nullable so the
        // UI can render `maxDurationSeconds: null` rather than `0`. A
        // `Some(0)` would be an "always over" SLA and the route rejects
        // it; this fixture just proves the NULL case serializes cleanly.
        let sla = PipelineSla {
            pipeline_id: "silver_orders".to_owned(),
            max_duration_seconds: None,
            late_after_seconds: Some(3_600),
            updated_by: Uuid::from_u128(1),
            updated_at: "2026-01-01T00:00:00.000Z".to_owned(),
        };
        let value = serde_json::to_value(&sla).unwrap();
        assert_eq!(value["pipelineId"], "silver_orders");
        assert!(value["maxDurationSeconds"].is_null());
        assert_eq!(value["lateAfterSeconds"], 3_600);
        assert_eq!(value["updatedBy"], Uuid::from_u128(1).to_string());
        assert_eq!(value["updatedAt"], "2026-01-01T00:00:00.000Z");
    }

    #[test]
    fn target_lag_deserialization_rejects_unknown_fields() {
        assert_eq!(
            serde_json::from_str::<TargetLag>(r#"{"kind":"lag","minutes":15}"#).unwrap(),
            TargetLag::Lag { minutes: 15 }
        );
        assert_eq!(
            serde_json::from_str::<TargetLag>(r#"{"kind":"downstream"}"#).unwrap(),
            TargetLag::Downstream
        );
        assert!(
            serde_json::from_str::<TargetLag>(r#"{"kind":"lag","minutes":15,"lagSeconds":60}"#)
                .is_err(),
            "extra keys on lag must be refused"
        );
        assert!(
            serde_json::from_str::<TargetLag>(r#"{"kind":"downstream","minutes":15}"#).is_err(),
            "extra keys on downstream must be refused"
        );
    }
}
