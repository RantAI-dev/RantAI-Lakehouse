//! Console-authored pipelines (`pl-*`) as real orchestrator jobs.
//!
//! # How an authored pipeline runs
//!
//! `dagster/dispar_orchestrate/authored_factory.py` builds one job
//! (`authored__<id>`) and, when the authored schedule is a cron, one
//! schedule (`authored__<id>_schedule`) per pipeline in status `ready` or
//! `paused`. It reads them from [`runnable`] when the code location is
//! imported. So the orchestrator only learns about a change when the code
//! location reloads: every write here that changes what should exist (mark
//! ready, edit, delete, pause, resume) ends by asking it to reload
//! ([`crate::orchestrator_reloader::OrchestratorReloader`]). The code location runs `dagster code-server
//! start`, which re-imports its module on reload; the plain `dagster api
//! grpc` server it used before would not have.
//!
//! A third trigger exists for a pipeline with a target lag (plan D3): while
//! one is set, `authored_factory.py` builds NEITHER the cron schedule nor
//! the `_after` sensor, and an `authored__<id>_lag` sensor asks
//! `POST /api/pipelines/runnable/{id}/lag-check` every 30 seconds instead.
//! `schedule` and `depends_on` stay stored, so removing the lag returns the
//! pipeline to them. What that ask is answered with lives in
//! [`crate::pipeline_lag`]; this module owns the two routes that write the
//! lag and forward the ask, so the console, the assistant's tool and the
//! orchestrator all reach the same decision through one door.
//!
//! # Who may read every tenant's definitions
//!
//! [`runnable`] lists authored pipelines across all tenants, as
//! `GET /api/connectors/ingestible` does for connectors, because the
//! orchestrator runs every tenant's work. The policy floor is
//! `pipeline:read`, which people hold too, so the handler additionally
//! refuses anyone who is neither a service identity nor a Platform Admin
//! (`*:*`, who already reads across tenants: `catalog::is_unrestricted`,
//! the same rule the shared catalog applies). Anyone else reading it would
//! see other tenants' pipelines.
//!
//! [`compile_pipeline`] is under the same rule for a stronger reason: it
//! answers with the rewrite a pipeline's author is allowed to run, so
//! reaching it as an ordinary reader would expose both another tenant's
//! governed schema and the fact of its obligations.
//!
//! # What reaches a response
//!
//! A reload failure is the orchestrator's own text (often a Python
//! traceback). It is logged and never returned; the response says only
//! whether the orchestrator picked the change up (AGENTS.md principle 4).

//! # The rules every write is refused by (DATA-19, BLD-4, BLD-21)
//!
//! `validate_target_zone`, [`validate_target_table`] and
//! [`validate_per_table_upstream`] are the rules a write is checked against
//! before anything is stored. Each has one message, so a reader gets the
//! same sentence whichever route they used. The name rule (BLD-21) runs on
//! all four save routes: create, generate, update and restore. The zone rule
//! and the per-table upstream rule keep their three call sites (create,
//! update and restore). BLD-33: a TARGET zone is only `silver` or `serving`
//! (`bronze` keeps its fixed refusal; `gold` is normalised to `serving` by
//! BLD-19 before this check), and an INPUT zone is only `bronze`, `silver`
//! or `serving` (legacy `gold` normalised to `serving`). The name rule applies
//! `crate::pipeline_compile::valid_name` — the compiler's rule for inputs
//! and steps — to the output table: a rule that holds on one field and not
//! another would let a pipeline save cleanly and fail on its next run. The
//! upstream rule refuses a per-table upstream — `file_ingest_job` (DATA-19)
//! or `ingest_job` (BLD-4) — on a source that is not `bronze`, because each
//! of those jobs loads one Bronze table per chain trigger and the sensor
//! behind the chain counts only the runs that loaded the pipeline's own
//! table — so the chain would be wired and would never fire.

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use lakehouse_auth::{Principal, PrincipalId};
use lakehouse_core::ApiError;
use lakehouse_core::ident::Ident;
use lakehouse_store::PgPool;
use lakehouse_store::pipelines::{self, ConnectorChange, PublishedStep, UpdatePipelineInput};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::{ApiRejection, ApiResult};
use crate::json::ApiJson;
use crate::routes::pipelines::record_pipeline_audit;
use crate::state::AppState;
use crate::upstream_error;

// BLD-19: one canonical spelling of the Gold database at every API write
// boundary and in the compiler. Re-exported here because create/update and
// restore all enter this module to validate their target zone.
pub use crate::pipeline_compile::canonical_clickhouse_zone;

/// Ticks read per request: enough to see a day of a 15-minute schedule.
const MAX_TICKS: u32 = 50;

/// The Dagster job name `authored_factory.py` gives pipeline `id`:
/// `authored__` plus the id with every character outside `[A-Za-z0-9_]`
/// replaced by `_` (Python's `_dagster_safe_name`; ids are ASCII slugs, so
/// `str.isalnum` and `char::is_ascii_alphanumeric` agree on them).
#[must_use]
pub fn job_name(id: &str) -> String {
    format!("authored__{}", dagster_safe_name(id))
}

/// The sanitized id both the job name and the op name use. This is Rust's
/// byte-for-byte equivalent of `authored_factory._dagster_safe_name`: every
/// character outside `[A-Za-z0-9_]` becomes `_`.
#[must_use]
pub fn dagster_safe_name(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The Dagster OP name `authored_factory._op_for_pipeline` gives pipeline
/// `id`: `authored_` plus the sanitized id (ONE underscore, unlike the job
/// name's `authored__`). BLD-12's `fullRefresh` run config addresses this
/// op, so the two sides must share the exact naming rule.
#[must_use]
pub fn op_name(id: &str) -> String {
    format!("authored_{}", dagster_safe_name(id))
}

/// The schedule name `authored_factory.py` gives pipeline `id`'s job.
#[must_use]
pub fn schedule_name(id: &str) -> String {
    format!("{}_schedule", job_name(id))
}

/// Name of the single consolidated `Dagster` target-lag sensor built by
/// `dagster/dispar_orchestrate/authored_factory.py` (`BLD-24` D4a,
/// `LH-BLD-1-12`).
///
/// Replaces per-pipeline `authored__<id>_lag` sensors so sensor daemon work
/// stays `O(1)` regardless of fleet size. Because this sensor is shared by
/// every authored lag pipeline, pause/resume never toggles it — `run_batch`
/// filters `status = 'ready'` live on every tick.
pub const AUTHORED_LAG_SENSOR_NAME: &str = "authored_lag_sensor";

/// Name of the single consolidated `Dagster` dependency sensor built by
/// `dagster/dispar_orchestrate/authored_factory.py` (`BLD-24` D4b,
/// `LH-EXTRA-16`).
///
/// Replaces per-pipeline `authored__<id>_after` sensors; reads live
/// `status = 'ready'` trigger metadata from `GET /api/pipelines/runnable/triggers`
/// on every tick, so pause/resume never toggles it.
pub const AUTHORED_DEPENDENCY_SENSOR_NAME: &str = "authored_dependency_sensor";

/// Name of the single consolidated `Dagster` re-upload chain sensor built by
/// `dagster/dispar_orchestrate/reupload_chain.py` (`BLD-24` D4b,
/// `LH-EXTRA-16`).
///
/// Replaces per-pipeline `authored__<id>_chain` sensors; reads live
/// `status = 'ready'` trigger metadata from `GET /api/pipelines/runnable/triggers`
/// on every tick, so pause/resume never toggles it.
pub const AUTHORED_CHAIN_SENSOR_NAME: &str = "authored_chain_sensor";

/// The id part of an `authored__<id>` Dagster job name (the prefix every
/// authored factory job carries, see [`job_name`]). Used by the
/// runId-keyed pipeline routes (`run_steps` / `run_logs` / `retry_run`)
/// to map a run's `pipelineName` back to its `pl-` row so the F2.1 scope
/// check can apply the per-tenant rule (PR #59 review F2.1).
///
/// Returns `None` when `pipeline_name` is not an authored job name (a
/// `Dagster`-native job is un-tenanted, like every other `Dagster`-native
/// resource, and the route leaves it alone).
#[must_use]
pub fn pipeline_id_from_job_name(pipeline_name: &str) -> Option<&str> {
    pipeline_name.strip_prefix("authored__")
}

/// The scope applied by [`in_scope`] for a caller whose resolved tenant
/// (via [`crate::tenant_scope::resolve`]) was `Some(uuid)`. Carried
/// separately from `Resolved::None` so a tenantless restricted principal
/// (one with no `app_user_tenant` rows) is fail-closed — the helper
/// returns 404 for every `pl-` id, never a wide-open access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerScope {
    /// Restricted caller; only rows whose `tenant_id` matches `Some(t)`
    /// are visible (a row whose `tenant_id IS NULL` is never visible to
    /// a restricted caller, even one whose resolved tenant is `Some(t)`
    /// — the same fail-closed rule [`crate::routes::pipelines::list`]
    /// already applies for the list endpoint).
    Restricted(Option<Uuid>),
    /// Platform Admin (`*:*`) with no active tenant: every row, including
    /// `tenant_id IS NULL` ones, is visible.
    Unrestricted,
}

/// F2.1 / F2.3 (PR #59 review): every per-id pipeline route's scope
/// check. Returns `Ok(())` when `id` is in scope, `Err(ApiError::
/// NotFound)` otherwise. The error body matches the existing
/// "unknown id" 404 body for the route, so a caller cannot tell whether
/// an out-of-scope `pl-` id exists in another tenant or simply has
/// never been authored — same rule the route layer already follows for
/// cross-tenant reads (`tenant_scope::resolve`'s no-existence-leak
/// comment).
///
/// Rule order (matches [`crate::routes::pipelines::list`]'s same logic
/// for `all_tenants`):
///
/// 1. `id` does not start with `pl-` — Dagster-native job name: in
///    scope, no DB row to check (the orchestrator owns it, the DB does
///    not). Caller proceeds with whatever Dagster-side lookup the route
///    was going to make.
/// 2. `pool` is `None` — no Postgres configured: a `pl-` id cannot
///    possibly exist, so 404, same body as case 3.
/// 3. `id` starts with `pl-` but no row matches in
///    `pipeline_definition` — unknown id OR deleted pipeline:
///    F2.3 (PR #59 review) splits this case: (a) if the live row
///    exists, scope by its `tenant_id`; (b) if the live row is gone
///    (deleted pipeline; the `pipeline_definition_version` table
///    retains the history), consult the version rows' `tenant_id`
///    column (migration `0071`). Any version with a tenant that
///    matches the caller's scope makes the row in scope; NULL-tenant
///    versions are visible only to an `Unrestricted` caller (same
///    rule migration `0071` documents in its header). This is the
///    no-existence-oracle rule extended to deleted pipelines — a
///    tenant A caller gets 404 whether tenant B's pipeline exists
///    today, was deleted yesterday, or never existed.
/// 5. Row exists and its `tenant_id IS NULL` AND caller is
///    `Unrestricted` — in scope (an unassigned row is invisible to
///    every restricted caller).
/// 6. Row exists and caller is `Unrestricted` (no resolved tenant —
///    Platform Admin who picked "all tenants") — in scope (this is the
///    same "Platform Admin sees every row" rule `list` uses).
/// 7. Otherwise — 404, same body as case 3.
///
/// # Errors
///
/// Returns `ApiError::NotFound` with the `Pipeline {id} not found`
/// body for the three out-of-scope cases: rules 2, 3, and 7. Rule 1
/// short-circuits with `Ok(())` for a non-`pl-` id (a Dagster-native
/// job name, no DB row to check), and rule 5 also returns `Ok(())`
/// when a `NULL`-tenant row is visible to an `Unrestricted` caller,
/// so neither is an out-of-scope case. The body is identical to the
/// route's genuine "unknown id" 404, so the error is a classification,
/// not an existence oracle. The `?` on the two `sqlx` calls propagates
/// [`StoreError::Database`] as `ApiError::Internal("database error")`
/// — the fixed body the table in [`lakehouse_store::error`] maps
/// `Database` to — never upstream driver text (AGENTS.md principle
/// 4). [`StoreError::Unavailable`] ("no pool configured at all", a
/// deployment problem) is unreachable through the `?` here: the
/// `pool == None` branch returns the 404 directly above it, before
/// any `sqlx` call runs. The `?` on [`resolve_caller_scope`]
/// propagates its own `ApiError::NotFound` for a malformed or
/// foreign `X-Tenant`.
pub async fn in_scope(
    pool: Option<&PgPool>,
    principal: &Principal,
    headers: &HeaderMap,
    id: &str,
) -> ApiResult<()> {
    if !id.starts_with("pl-") {
        return Ok(());
    }
    let Some(pool) = pool else {
        return Err(ApiError::NotFound(format!("Pipeline {id} not found")).into());
    };
    let scope = resolve_caller_scope(principal, headers)?;
    let row: Option<(Option<Uuid>,)> =
        sqlx::query_as("SELECT tenant_id FROM pipeline_definition WHERE id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await
            .map_err(lakehouse_store::StoreError::from)?;
    if let Some((row_tenant,)) = row {
        // Live row exists — F2.1's rule.
        if matches_scope(scope, row_tenant) {
            return Ok(());
        }
        return Err(ApiError::NotFound(format!("Pipeline {id} not found")).into());
    }
    // F2.3 (PR #59 review): the live row is gone — the pipeline has
    // been deleted, but `pipeline_definition_version` still carries
    // the history. Scope by the version rows' tenant_ids so a
    // tenant-A caller cannot list or restore versions of a
    // tenant-B-deleted pipeline. `tenant_id IS NULL` versions stay
    // in the result set so an `Unrestricted` caller (who matches
    // every `Option<Uuid>` per [`matches_scope`]) still sees them;
    // a `Restricted(Some(t))` caller matches only versions stamped
    // with `t` or, transitively, rows whose version's tenant IS
    // NULL never match `Restricted(Some(t))`.
    let version_tenants: Vec<Option<Uuid>> = sqlx::query_scalar(
        "SELECT DISTINCT tenant_id FROM pipeline_definition_version \
         WHERE pipeline_id = $1",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .map_err(lakehouse_store::StoreError::from)?;
    if version_tenants.iter().any(|t| matches_scope(scope, *t)) {
        return Ok(());
    }
    Err(ApiError::NotFound(format!("Pipeline {id} not found")).into())
}

/// F2.1 (PR #59 review): the per-runId routes (`run_steps`,
/// `runs_step_matrix`, `run_logs`, `retry_run`, `cancel_run`) need to
/// apply the same tenant scope check as the per-id routes, but the
/// path's `id` is either missing (cancel/retry have no `{id}` segment)
/// or wrong (`run_steps`/`run_logs` carry an `id` for routing but the
/// orchestrator's scope has to come from the run's owning
/// `pipelineName`). The Dagster factory's
/// `dagster/dispar_orchestrate/authored_factory.py::_dagster_safe_name`
/// replaces every character outside `[A-Za-z0-9_]` with `_` (a `pl-foo-`
/// id's safe form is `pl_foo_`), so the safe form is not round-trippable
/// to the original id.
///
/// Instead of trying to undo `_dagster_safe_name` from the `f` suffix
/// (impossible — the `authored__pl_foo_bar_baz` → `pl_foo_bar_baz` map
/// collapses every `pl-foo-bar` and `pl_foo_bar` to the same suffix),
/// look up the row whose id's safe form matches `suffix` and apply the
/// same `matches_scope` rule [`in_scope`] uses. The match is unique in
/// practice because the row's id is generated as
/// `pl-<slug>-<base36 millis>`, the shape
/// [`lakehouse_store::pipelines::slug_id`]'s doc documents (the store
/// function that mints the id): the
/// `<base36 millis>` suffix is what stops two human-typed ids that
/// collapse to the same safe form from colliding, and a base36
/// millisecond suffix is collision-free for any realistic pipeline
/// creation rate. Plain human-typed ids would NOT be unique here — a
/// route that let a caller name `pl-foo` and `pl_foo` would match both,
/// because the safe-form map is many-to-one by construction.
///
/// Returns the resolved `pipeline_definition.id` on success so callers
/// (such as `POST /api/pipelines/runs/{runId}/retry` and `/cancel`,
/// `BLD-26` / `LH-BLD-15-03`) can report the real `pipelineId` without a
/// second lookup.
///
/// # Errors
///
/// Same `ApiError::NotFound` body as [`in_scope`]: the error names the
/// actual id (resolved from the DB) for a found-but-unassigned row, so
/// a caller can correlate against other 404 bodies. A transport-level
/// failure on the `sqlx::query_as` call maps via
/// [`lakehouse_store::StoreError`] to `ApiError::Internal("database
/// error")` — the [`StoreError::Database`] → [`ApiError::Internal`]
/// row of the table in [`lakehouse_store::error`]. The body is the
/// fixed string `"database error"`, never the `sqlx` driver's text
/// (AGENTS.md principle 4). [`StoreError::Unavailable`] (which maps
/// to the `ApiError::Unavailable(String)` variant in `lakehouse_core`)
/// is unreachable here: that variant fires only when `AppState::pg`
/// is `None` (a deployment problem, "no pool configured at all"),
/// and this fn takes `&PgPool`, not `Option<&PgPool>` — a caller
/// cannot reach this fn with no pool.
pub async fn in_scope_by_safe_name(
    pool: &PgPool,
    principal: &Principal,
    headers: &HeaderMap,
    suffix: &str,
) -> ApiResult<String> {
    // The pipeline id is `pl-<slug>-<base36-millis>`, the shape
    // `lakehouse_store::pipelines::slug_id`'s doc documents (the store
    // function that mints the id); its safe form is
    // `pl_<slug>_<base36_millis>`. Match the
    // suffix against the safe form of every candidate id with a SQL
    // `translate(id, '-', '_') = $1`. The `translate` is a function on
    // the LHS, so the query is a sequential scan and cannot use the PK
    // index — acceptable here because the `pipeline_definition` table
    // is small (one row per authored pipeline, hundreds in practice) and
    // a partial index on the safe form would only help if the id
    // generation rule were lossy enough for collisions to matter, which
    // the `<base36 millis>` suffix already prevents.
    let row: Option<(String, Option<Uuid>)> = sqlx::query_as(
        "SELECT id, tenant_id FROM pipeline_definition \
         WHERE translate(id, '-', '_') = $1",
    )
    .bind(suffix)
    .fetch_optional(pool)
    .await
    .map_err(lakehouse_store::StoreError::from)?;
    let Some((id, row_tenant)) = row else {
        return Err(ApiError::NotFound(format!("Pipeline {suffix} not found")).into());
    };
    let scope = resolve_caller_scope(principal, headers)?;
    if matches_scope(scope, row_tenant) {
        return Ok(id);
    }
    // The 404 body names the resolved id (not the safe suffix), so a
    // caller can correlate it against the per-id read of the same row.
    Err(ApiError::NotFound(format!("Pipeline {id} not found")).into())
}

/// Resolve the F2.1 scope for `principal` against the request's
/// `X-Tenant` header, reusing the same `tenant_scope::resolve` and
/// `catalog::is_unrestricted` helpers [`crate::routes::pipelines::list`]
/// uses so the two per-id and list responses agree on what "in scope"
/// means.
///
/// # Errors
///
/// Propagates `ApiError::NotFound` from [`crate::tenant_scope::resolve`]
/// when `X-Tenant` is malformed (not valid UTF-8, not a UUID) or names a
/// tenant the principal does not belong to. The body is identical in
/// both cases so a caller cannot tell a well-formed UUID that exists
/// from a well-formed UUID that does not — the same no-existence-oracle
/// rule [`in_scope`]'s 404 already applies to a wrapped id.
pub fn resolve_caller_scope(principal: &Principal, headers: &HeaderMap) -> ApiResult<CallerScope> {
    // `Unrestricted` only when BOTH conditions hold: caller is a Platform
    // Admin (`*:*`) AND they have NOT picked a specific tenant via
    // `X-Tenant`. A Platform Admin who sends `X-Tenant: <some-tenant>`
    // is acting as that tenant and gets `Restricted(Some(t))`, not
    // `Unrestricted` — so an `Unrestricted` reader literally sees every
    // tenant's `rows`, the same wide-open posture `list`'s `all_tenants`
    // rule applies.
    let resolved = crate::tenant_scope::resolve(principal, headers)?;
    Ok(match resolved {
        Some(t) => CallerScope::Restricted(Some(t)),
        None if crate::routes::catalog::is_unrestricted(principal) => CallerScope::Unrestricted,
        None => CallerScope::Restricted(None),
    })
}

/// The per-`CallerScope` branch of [`in_scope`]. A pure helper so the
/// rule is unit-testable independently of the DB / Dagster stack.
pub fn matches_scope(scope: CallerScope, row_tenant_id: Option<Uuid>) -> bool {
    match scope {
        CallerScope::Restricted(Some(t)) => row_tenant_id == Some(t),
        // Restricted with no resolved tenant (a tenantless restricted
        // caller, e.g. a freshly-provisioned user with no
        // `app_user_tenant` rows) sees nothing — fail closed.
        CallerScope::Restricted(None) => false,
        // Unrestricted (`*:*` with no `X-Tenant`): every row visible,
        // including `tenant_id IS NULL` (unassigned).
        CallerScope::Unrestricted => true,
    }
}

/// Maximum number of upstream pipelines a downstream may declare. The
/// chosen cap is small enough that an ALL-semantics sensor's per-tick
/// freshness walk stays cheap (10 sequential `instance.get_runs` calls
/// against a local SQLite/Postgres instance — see the dependency sensor
/// in `dagster/dispar_orchestrate/authored_factory.py`) and large enough
/// that no realistic "Bronze → Silver → Gold" chain in this product
/// needs to argue the case with the validator.
pub const MAX_DEPENDS_ON: usize = 10;

/// Load the `(id, depends_on)` for every authored pipeline so
/// [`validate_depends_on`] can run its cycle walk. One query, regardless
/// of how many pipelines exist — the walk is the cheap part, the fetch
/// is the bounded part.
///
/// `exclude_id` lets the create/update paths omit the row they are about
/// to write from the lookup (the validator substitutes the proposed
/// `depends_on` for `exclude_id`); passing `None` includes every row,
/// which is what the detail route uses to compute `downstream`.
///
/// # Errors
///
/// Returns `ApiRejection` (classified to 500/503 — never upstream text,
/// AGENTS.md rule 4) on a database failure, via the same
/// [`lakehouse_store::StoreError`] -> [`ApiError`] mapping every other
/// store call uses.
pub async fn collect_authored_depends_on(
    pool: &lakehouse_store::PgPool,
    exclude_id: Option<&str>,
) -> Result<Vec<(String, Vec<String>)>, ApiRejection> {
    // Routes this function is called from already wrapped the 503/500
    // path in `crate::routes::pipelines::pool(&state)?`. A real failure
    // here would be a database outage, classified through the same
    // [`lakehouse_store::StoreError`] -> [`ApiError`] mapping every
    // other store call uses (AGENTS.md rule 4: never leak upstream text
    // into a response).
    let rows: Vec<(String, Vec<String>)> = sqlx::query_as(
        "SELECT id, depends_on FROM pipeline_definition \
         WHERE ($1::text IS NULL OR id <> $1) ORDER BY created_at",
    )
    .bind(exclude_id)
    .fetch_all(pool)
    .await
    .map_err(lakehouse_store::StoreError::from)?;
    Ok(rows)
}

/// The one refusal a `bronze` target gets everywhere (BLD-3 / D4): the
/// API's create/update/restore routes, and — as wording — the
/// orchestrator's own op
/// (`dagster/dispar_orchestrate/authored_factory.py::BRONZE_TARGET_REFUSED_REASON`,
/// the non-retryable `Failure` a stored pre-refusal pipeline now fails
/// its run with).
///
/// Bronze is written by ingestion and by nothing else. A pipeline
/// targeting `bronze` would otherwise have the job run `CREATE DATABASE
/// IF NOT EXISTS bronze` in `ClickHouse` and fill a `MergeTree` table
/// that is not Bronze
/// (not Iceberg, not in Lakekeeper, read by nobody) — a silent wrong
/// answer, which is worse than a refusal (AGENTS.md principle 3, fail
/// closed). Reads FROM `bronze` are a different question and are
/// supported: the source is read through a `DataLakeCatalog` database.
pub const BRONZE_TARGET_REFUSED: &str =
    "a pipeline cannot write to bronze; bronze is written by ingestion";

/// BLD-33: the one refusal an unknown target zone gets on every save. The
/// sentence names the allowed choices and never echoes the caller's raw
/// value (AGENTS.md principle 4).
pub const TARGET_ZONE_REFUSED: &str = "a pipeline target zone must be silver or serving (Gold)";

/// BLD-33: the one refusal an unknown input zone gets on every save. It is
/// shared with the compiler so the route and the stored-row check answer the
/// same sentence.
pub(crate) const INPUT_ZONE_REFUSED: &str = crate::pipeline_compile::INPUT_ZONE_REFUSED;

/// Whether `target_zone` is a zone a pipeline may write to (BLD-33).
///
/// The closed set is `silver` and `serving` (shown as Gold). `bronze` keeps
/// its own fixed refusal because Bronze is written by ingestion and by
/// nothing else (BLD-3 / D4). Any other value — including `gold` when it
/// reaches this validator unnormalised, and arbitrary text — is refused with
/// [`TARGET_ZONE_REFUSED`], which names the allowed choices and never the
/// caller's value. A stored pipeline that predates the refusal fails loudly
/// here and at run time instead of writing somewhere meaningless.
///
/// BLD-19: the legacy `gold` spelling is NOT a third writable zone. Every
/// caller runs [`canonical_clickhouse_zone`] before this check, so a client
/// or a stored version that says `gold` is validated and written as
/// `serving` — the `ClickHouse` database the catalog lists and lineage
/// names. `bronze` is deliberately left to this check, not normalised.
///
/// # Errors
///
/// [`ApiRejection`] (the route maps it to 400) carrying
/// [`BRONZE_TARGET_REFUSED`] verbatim when `target_zone` is `bronze`, or
/// [`TARGET_ZONE_REFUSED`] for any value outside `silver`/`serving`.
pub fn validate_target_zone(target_zone: &str) -> Result<(), ApiRejection> {
    if target_zone == "bronze" {
        return Err(ApiError::BadRequest(BRONZE_TARGET_REFUSED.to_owned()).into());
    }
    if matches!(target_zone, "silver" | "serving") {
        return Ok(());
    }
    Err(ApiError::BadRequest(TARGET_ZONE_REFUSED.to_owned()).into())
}

/// BLD-21: the one refusal an invalid output table name gets on every
/// pipeline save (create, generate, update and restore).
///
/// One constant for all four routes, so the same bad name yields the same
/// sentence wherever it was submitted. The message names the rule, not the
/// value: a caller-controlled table name never reaches a response
/// (AGENTS.md principle 4).
pub const TARGET_TABLE_REFUSED: &str = "a target table must be letters, digits and underscores (not starting with a digit or __), \
     at most 48 characters";

/// Whether `target_table` is a name the engine and the catalog will accept
/// (BLD-21).
///
/// Delegates to `crate::pipeline_compile::valid_name` — the same D2 rule the
/// compiler applies to an input's or a step's name — rather than
/// paraphrasing it, so a name cannot be accepted on the output of a pipeline
/// and refused on its inputs. The console checks this field too; the API is
/// the authority that refuses it at save time, before the run can.
///
/// # Errors
///
/// [`ApiRejection`] (the route maps it to 400) carrying
/// [`TARGET_TABLE_REFUSED`] verbatim when
/// `crate::pipeline_compile::valid_name` refuses `target_table`.
pub fn validate_target_table(target_table: &str) -> Result<(), ApiRejection> {
    if !crate::pipeline_compile::valid_name(target_table) {
        return Err(ApiError::BadRequest(TARGET_TABLE_REFUSED.to_owned()).into());
    }
    Ok(())
}

// ── BLD-12: materialization validation ──────────────────────────────────

/// The two kinds a pipeline may be authored as today. `"document"` and
/// `"vector"` survive in old rows (they are still readable) but no new row
/// may be created or edited with one.
pub const ACTIVE_PIPELINE_KINDS: [&str; 2] = ["batch", "incremental"];

pub const KIND_REFUSED: &str = "kind must be batch or incremental";
pub const INCREMENTAL_COLUMN_REQUIRED: &str =
    "incrementalColumn is required when kind is incremental";
pub const INCREMENTAL_COLUMN_REFUSED: &str = "incrementalColumn must be a safe ClickHouse column identifier: letters, digits and underscores, not starting with a digit, at most 128 characters";
pub const INCREMENTAL_STRATEGY_REFUSED: &str =
    "incrementalStrategy must be append or partition_replace";
pub const PARTITION_GRANULARITY_REFUSED: &str = "partitionGranularity must be day or month";
pub const LOOKBACK_HOURS_REFUSED: &str = "lookbackHours must be between 0 and 720";

/// A validated materialization config, ready for the store. Kept as one
/// type so create/update/restore cannot forget one of the four fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializationConfig {
    /// Watermark cursor column; `None` for a batch pipeline.
    pub incremental_column: Option<String>,
    pub incremental_strategy: String,
    pub partition_granularity: String,
    pub lookback_hours: i32,
}

/// Whether `column` is a safe `ClickHouse` identifier for the cursor: the
/// same shape `authored_factory._is_safe_ch_identifier` re-checks before it
/// interpolates a column into SQL, with the BLD-12 128-character ceiling.
#[must_use]
pub fn is_safe_incremental_column(column: &str) -> bool {
    !column.is_empty()
        && column.len() <= 128
        && !column.starts_with(|c: char| c.is_ascii_digit())
        && column
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// BLD-12: validate the kind and the materialization fields at every write
/// boundary (create, update, restore and the assistant tool that calls them).
///
/// Fail closed: an active kind outside [`ACTIVE_PIPELINE_KINDS`] is refused,
/// an incremental pipeline without a safe cursor is refused, and an unknown
/// strategy/granularity or an out-of-range lookback is refused — all with
/// fixed messages that never echo the caller's value back (AGENTS.md rule 4).
/// A `batch` save then RESETS the incremental fields, so switching a pipeline
/// back to full rebuild cannot leave a stale strategy behind.
///
/// # Errors
///
/// [`ApiError::BadRequest`] with one of the fixed sentences above.
pub fn validate_materialization(
    kind: &str,
    incremental_column: Option<String>,
    incremental_strategy: Option<String>,
    partition_granularity: Option<String>,
    lookback_hours: Option<i32>,
) -> Result<MaterializationConfig, ApiError> {
    if !ACTIVE_PIPELINE_KINDS.contains(&kind) {
        return Err(ApiError::BadRequest(KIND_REFUSED.to_owned()));
    }
    if kind == "batch" {
        return Ok(MaterializationConfig {
            incremental_column: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
        });
    }
    let Some(column) = incremental_column else {
        return Err(ApiError::BadRequest(INCREMENTAL_COLUMN_REQUIRED.to_owned()));
    };
    let column = column.trim().to_owned();
    if column.is_empty() {
        return Err(ApiError::BadRequest(INCREMENTAL_COLUMN_REQUIRED.to_owned()));
    }
    if !is_safe_incremental_column(&column) {
        return Err(ApiError::BadRequest(INCREMENTAL_COLUMN_REFUSED.to_owned()));
    }
    let strategy = incremental_strategy.unwrap_or_else(|| "append".to_owned());
    if !matches!(strategy.as_str(), "append" | "partition_replace") {
        return Err(ApiError::BadRequest(
            INCREMENTAL_STRATEGY_REFUSED.to_owned(),
        ));
    }
    let granularity = partition_granularity.unwrap_or_else(|| "day".to_owned());
    if !matches!(granularity.as_str(), "day" | "month") {
        return Err(ApiError::BadRequest(
            PARTITION_GRANULARITY_REFUSED.to_owned(),
        ));
    }
    let lookback = lookback_hours.unwrap_or(0);
    if !(0..=720).contains(&lookback) {
        return Err(ApiError::BadRequest(LOOKBACK_HOURS_REFUSED.to_owned()));
    }
    Ok(MaterializationConfig {
        incremental_column: Some(column),
        incremental_strategy: strategy,
        partition_granularity: granularity,
        lookback_hours: lookback,
    })
}

/// BLD-30 (QA `LH-BLD-2-01` F4): the incremental cursor column must exist in
/// the pipeline's source table.
///
/// [`validate_materialization`] checks the column's SHAPE only, so
/// `updated_at` on a source table whose columns are `id, cat, v,
/// _ingested_at` was accepted at save and the run then ignored the setting
/// (the column never appears in the compiled SELECT, so no watermark could
/// be read). The source is the FIRST input, the table the compiler reads and
/// the orchestrator's per-table upstreams watch (BLD-1 / D12).
///
/// The column list comes from the same lookup BLD-25's save-time probe uses
/// ([`crate::policy_engine::PolicyEngineObligations::table_columns`]:
/// `system.columns`, then an Iceberg table through the catalog database), so
/// the two save-time schema checks cannot disagree about a table's columns.
///
/// A column absent from a READABLE table is a 400 naming it on every save,
/// drafts included: the engine answered, so the cursor is simply wrong. A
/// source that cannot be read is different for a draft: a chained pipeline's
/// first input is an upstream pipeline's output, and that table does not
/// exist until the upstream has run, so refusing the draft would make the
/// chain unauthorable. `result_is_draft` therefore lets a draft save pass and
/// leaves the unreadable case to the next `draft -> ready`, where it is a 422
/// (`PR #840 review 1 SHOULD-FIX 2`). A `batch` pipeline has no cursor, so
/// there is nothing to check.
///
/// # Errors
///
/// [`ApiRejection`] 400 when the source table lacks `cursor`; 422 when the
/// source table's columns cannot be read and the save's result is not a
/// draft.
pub(crate) async fn validate_cursor_in_source(
    state: &AppState,
    cursor: Option<&str>,
    first: &lakehouse_store::pipelines::PipelineInput,
    result_is_draft: bool,
) -> Result<(), ApiRejection> {
    let Some(cursor) = cursor else {
        return Ok(());
    };
    let engine = crate::policy_engine::PolicyEngineObligations::from_state(state);
    let Some(columns) = engine.table_columns(&first.zone, &first.table).await else {
        // `table_columns` answers `None` both for an unknown table and for
        // an engine it could not ask. A draft is allowed to name a source
        // that does not exist yet (PR #840 review 1 SHOULD-FIX 2) — the same
        // check runs again on `draft -> ready`. Any other result is refused
        // with the one sentence true of both cases; it is a save-time
        // refusal, not an outage report, so it is 422 like BLD-25's schema
        // refusal.
        if result_is_draft {
            return Ok(());
        }
        return Err(ApiError::Unprocessable(format!(
            "the source table {}.{} could not be read, so the incremental cursor column {cursor} cannot be checked",
            first.zone, first.table
        ))
        .into());
    };
    if columns.iter().any(|column| column == cursor) {
        return Ok(());
    }
    Err(ApiError::BadRequest(format!(
        "incrementalColumn {cursor} does not exist in the source table {}.{}",
        first.zone, first.table
    ))
    .into())
}

/// BLD-30: the cursor check for a version a restore replays. A snapshot may
/// predate the check, so its stored cursor is held to the source table's
/// columns exactly as a save would be; a draft (the row's current status) may
/// still name a source that has not materialized yet.
///
/// # Errors
///
/// See [`validate_cursor_in_source`]: 400 for a missing column, 422 for an
/// unreadable source when the row is not a draft.
async fn validate_snapshot_cursor(
    state: &AppState,
    snapshot: &pipelines::PipelineDefinitionSnapshot,
    first: &lakehouse_store::pipelines::PipelineInput,
    status: &str,
) -> Result<(), ApiRejection> {
    validate_cursor_in_source(
        state,
        snapshot.incremental_column.as_deref(),
        first,
        status == "draft",
    )
    .await
}

/// DATA-19 / D2: the one refusal a `file_ingest_job` upstream gets when the
/// pipeline it would trigger does not read a Bronze table.
///
/// `file_ingest_job` writes ONE Bronze table per run, and its sensor-side
/// filter (`dagster/dispar_orchestrate/authored_factory.py`,
/// `build_authored_dependency_sensor`) counts only the runs whose
/// `ops.ingest_uploaded_file.config.bronze_table_name` is the pipeline's own
/// `sourceTable`. A pipeline whose source is `silver`/`gold`/… has no Bronze
/// table to match, so the upstream could never satisfy the filter: the row
/// would look wired and the chain would silently never fire. Refused here,
/// where the author reads it.
///
/// The constant is a message, not a format string, so the wording is pinned
/// the same way [`BRONZE_TARGET_REFUSED`] is; a unit test below asserts it
/// names [`uploads::FILE_INGEST_JOB`] so the two cannot drift apart.
pub const FILE_INGEST_UPSTREAM_REFUSED: &str =
    "file_ingest_job can only be an upstream of a pipeline whose source is a bronze table";

/// BLD-4 / D2: the same refusal for the other per-table upstream.
///
/// `ingest_job` is ONE static job for every connector and writes EVERY
/// selected object of ONE connector in one run, so its sensor-side filter
/// counts the run that materialized the pipeline's own Bronze table
/// (`authored_factory._latest_record_for_ingest_table`, reading
/// `ingest_factory.py`'s `AssetMaterialization(asset_key=f"bronze.
/// {target}")`). Same consequence as above, one job later: without the
/// refusal a `silver` pipeline could name it and never fire.
///
/// One message per job, in that job's own words, rather than one shared
/// sentence with a substituted name: each names the job it refuses so the
/// console shows a rule the reader can match to the one they typed.
pub const INGEST_UPSTREAM_REFUSED: &str =
    "ingest_job can only be an upstream of a pipeline whose source is a bronze table";

/// The per-table upstreams, each beside the refusal text that names it.
/// One table, so the walk below cannot skip a job that has a message and
/// adding a third is one line.
const PER_TABLE_UPSTREAMS: [(&str, &str); 2] = [
    (
        super::uploads::FILE_INGEST_JOB,
        FILE_INGEST_UPSTREAM_REFUSED,
    ),
    (super::connectors::INGEST_JOB, INGEST_UPSTREAM_REFUSED),
];

/// `BLD-7` / decision 2: a connector on a pipeline means *where its data
/// came from*, never a second read path (`DEC-15`). Such a pipeline reads
/// one of that connector's Bronze tables — the tables its ingest job
/// actually writes — and nothing else.
///
/// A connector that has not loaded anything yet cannot be a source yet.
/// The wording says what to do, not merely what is wrong.
pub const CONNECTOR_HAS_NO_TABLES: &str =
    "This connector has not loaded any table yet; run its ingest first.";

/// `BLD-7` / decision 2, the refusal for a zone/table that is not one of
/// the connector's ingest targets. The list is appended by
/// [`validate_connector_source`]; the rest of the sentence is fixed so
/// create and update say the same thing.
const CONNECTOR_SOURCE_REFUSED_PREFIX: &str = "A pipeline with a connector reads one of that connector's Bronze tables: \
     choose bronze and one of: ";
const CONNECTOR_SOURCE_REFUSED_SUFFIX: &str = ". To read another table, choose No connector.";

/// `BLD-7` / decision 2 + `DEC-15`: whether a pipeline may name
/// `connector_id` with this source. The connector must already be
/// verified to be in the caller's tenant (the routes run that check
/// first), so this only reads its ingest targets.
///
/// `source_zone` must be `bronze` and `source_table` must be one of the
/// connector's `source_objects[].target` values — the tables that
/// connector's ingest job writes. Anything else is a 400 naming the
/// tables that would be accepted, because a connector's data can only be
/// read where it was loaded (there is no direct source read: `DEC-15`).
///
/// # Errors
///
/// [`ApiRejection`] with 400 carrying [`CONNECTOR_HAS_NO_TABLES`] when the
/// connector has no ingest targets, or the fixed
/// [`CONNECTOR_SOURCE_REFUSED_PREFIX`] sentence listing them otherwise.
pub async fn validate_connector_source(
    pool: &PgPool,
    connector_id: &str,
    source_zone: &str,
    source_table: &str,
) -> Result<(), ApiRejection> {
    let spec = lakehouse_store::connectors::get_ingest_spec(pool, connector_id).await?;
    let targets = spec.as_ref().map_or_else(Vec::new, |spec| {
        lakehouse_store::connectors::ingest_targets(&spec.source_objects)
    });
    if targets.is_empty() {
        return Err(ApiError::BadRequest(CONNECTOR_HAS_NO_TABLES.to_owned()).into());
    }
    if source_zone == "bronze" && targets.iter().any(|target| target == source_table) {
        return Ok(());
    }
    Err(ApiError::BadRequest(format!(
        "{CONNECTOR_SOURCE_REFUSED_PREFIX}{}{CONNECTOR_SOURCE_REFUSED_SUFFIX}",
        targets.join(", ")
    ))
    .into())
}

/// BLD-4 / D2 + DATA-19 / D2: whether `depends_on` may list a per-table
/// upstream (`file_ingest_job`, `ingest_job`) given the pipeline's
/// `source_zone`.
///
/// Accepted only for a `bronze` source: that is the only zone whose table
/// one of those jobs' loads produces, and so the only one whose table the
/// sensor's per-table filter can equal. `None` (a `PUT` that did not submit
/// `dependsOn`, so the stored chain is kept) skips, exactly as
/// [`validate_pipeline_input`]'s own `depends_on` argument does: the stored
/// chain was validated when it was written, and re-reading it here would
/// refuse an unrelated edit for a rule that write already applied.
///
/// Called from the three places [`validate_target_zone`] is called — create,
/// update and restore — so one rule, one message, one code path
/// (`AGENTS.md` rule 4: duplicated guards are a finding).
///
/// # Errors
///
/// [`ApiRejection`] (the route maps it to 400) carrying the refusal text
/// for the offending job — [`FILE_INGEST_UPSTREAM_REFUSED`] or
/// [`INGEST_UPSTREAM_REFUSED`] — when `depends_on` lists that job and
/// `source_zone` is not `bronze`.
pub fn validate_per_table_upstream(
    source_zone: &str,
    depends_on: Option<&[String]>,
) -> Result<(), ApiRejection> {
    let Some(deps) = depends_on else {
        return Ok(());
    };
    if source_zone == "bronze" {
        return Ok(());
    }
    for (job, refused) in PER_TABLE_UPSTREAMS {
        if deps.iter().any(|dep| dep == job) {
            return Err(ApiError::BadRequest(refused.to_owned()).into());
        }
    }
    Ok(())
}

/// F2.2 (PR #59 review): every per-id route that touches
/// `depends_on` has to scope its view of the authored graph by tenant,
/// or a tenant-A caller can name tenant-B's pipeline ids. This is the
/// `tenant_id`-carrying twin of [`collect_authored_depends_on`] —
/// same query, same order, one extra column. The cycle walk stays
/// served by the no-trailer form (it doesn't read the tenant).
///
/// # Errors
///
/// Maps a database outage through `lakehouse_store::StoreError` so the
/// route returns a classified `ApiError` (AGENTS.md rule 4: never
/// leak upstream text into a response).
pub async fn collect_authored_depends_on_with_tenants(
    pool: &lakehouse_store::PgPool,
    exclude_id: Option<&str>,
) -> Result<Vec<(String, Vec<String>, Option<Uuid>)>, ApiRejection> {
    let rows: Vec<(String, Vec<String>, Option<Uuid>)> = sqlx::query_as(
        "SELECT id, depends_on, tenant_id FROM pipeline_definition \
         WHERE ($1::text IS NULL OR id <> $1) ORDER BY created_at",
    )
    .bind(exclude_id)
    .fetch_all(pool)
    .await
    .map_err(lakehouse_store::StoreError::from)?;
    Ok(rows)
}

/// F2.2 (PR #59 review): drop every row whose `tenant_id` does not
/// match the caller's [`CallerScope`], so a cross-tenant `pl-` id
/// submitted as a `dependsOn` looks "unknown" to
/// [`validate_depends_on`] — same 400 the validator produces for a
/// genuinely missing id, no existence oracle. Returns the
/// `(id, deps)` view the cycle walk already takes, so callers do not
/// need to refetch.
#[must_use]
pub fn in_scope_depends_on_rows(
    rows: &[(String, Vec<String>, Option<Uuid>)],
    scope: CallerScope,
) -> Vec<(String, Vec<String>)> {
    rows.iter()
        .filter(|(_, _, t)| matches_scope(scope, *t))
        .map(|(id, deps, _)| (id.clone(), deps.clone()))
        .collect()
}

/// F2.2 (PR #59 review): the delete guard has to count
/// cross-tenant dependents (so a tenant-A delete of a pipeline that
/// tenant B depends on still refuses), but must NOT name them in the
/// 400 message — naming the out-of-scope id would leak its existence
/// to the caller. Returns `(in_scope_ids, out_of_scope_count)`; the
/// caller formats the message with both.
#[must_use]
pub fn referencing_downstreams_partition(
    rows: &[(String, Vec<String>, Option<Uuid>)],
    target_id: &str,
    scope: CallerScope,
) -> (Vec<String>, usize) {
    let mut in_scope = Vec::new();
    let mut out_of_scope_count = 0;
    for (id, deps, tenant_id) in rows {
        if !deps.iter().any(|d| d == target_id) {
            continue;
        }
        if matches_scope(scope, *tenant_id) {
            in_scope.push(id.clone());
        } else {
            out_of_scope_count += 1;
        }
    }
    (in_scope, out_of_scope_count)
}

/// Validate `new_depends_on` for pipeline `this_id` against the existing
/// authored graph and the orchestrator's live Dagster jobs. Pure
/// function — every input is passed in by the caller, no I/O here.
///
/// Returns `Ok(())` when the proposed set is acceptable; the route turns
/// `Err(ApiRejection)` into a 400 with the validator's own message,
/// which names the offending id verbatim.
///
/// Rules (in this order, so the cheapest rejection wins):
///
/// 1. No self-reference (`this_id` listed in `new_depends_on`).
/// 2. Each id is an authored pipeline that currently exists in `others`
///    or a Dagster job the orchestrator lists in `dagster_jobs`.
/// 3. At most [`MAX_DEPENDS_ON`] entries.
/// 4. No cycle across authored pipelines (DFS over authored `depends_on`):
///    starting from any of `new_depends_on`'s ids, the walk must never
///    reach `this_id`. The walk treats `this_id` as having
///    `new_depends_on` (the proposed set), not its previous value, so a
///    sequence like `A → B`, `B → C`, `C → A` is caught when the user
///    submits the third edit — not silently allowed by reading the
///    pre-update graph.
/// 5. No entry starts with `authored__` — the orchestrator's reserved
///    namespace for the jobs, schedules and sensors it builds for
///    authored pipelines. `list_jobs()` strips leading-underscore names
///    but not `authored__…`, so this rule catches what the engine-side
///    filter cannot (PR #57 review F1.9).
/// 6. No duplicate entry in the same submission (PR #57 review F1.9) —
///    duplicates would inflate the cycle walk and the count cap, fire
///    two sensors, and persist redundant graph data.
///
/// # Errors
///
/// Returns `ApiRejection` (the route maps to 400) for any rule
/// violation above. Each message names the offending id verbatim so the
/// UI can highlight the input that broke the rule; the caller-supplied
/// list is never echoed back whole (AGENTS.md rule 4).
pub fn validate_depends_on(
    this_id: &str,
    new_depends_on: &[String],
    others: &[(String, Vec<String>)],
    dagster_jobs: &[String],
) -> Result<(), ApiRejection> {
    // Rule 1: self-reference. Not a cycle in the graph-theory sense (it
    // terminates at `this_id`), but a pipeline that depends on itself is
    // semantically broken: the sensor would fire only after a SUCCESS
    // run of itself, which can never start until the sensor fires, so
    // the chain deadlocks forever.
    if new_depends_on.iter().any(|d| d == this_id) {
        return Err(ApiError::BadRequest(format!(
            "depends_on must not include the pipeline's own id ({this_id:?})"
        ))
        .into());
    }

    // Rule 5 (PR #57 review F1.9): refuse `authored__…` names. The
    // `__` prefix is reserved for the orchestrator's internal jobs
    // (asset materialization, sensor ticks); an authored pipeline
    // listing one as an upstream would create a dependency on a job
    // the operator has no way to inspect, edit, or pause. The Dagster
    // `list_jobs()` filter only strips leading-underscore names, not
    // `authored__…`, so the validator has to refuse it explicitly.
    for dep in new_depends_on {
        if dep.starts_with("authored__") {
            return Err(ApiError::BadRequest(format!(
                "depends_on entry {dep:?} uses the reserved authored__ namespace \
                 (these jobs are not addressable as upstreams)"
            ))
            .into());
        }
    }

    // Rule 6 (PR #57 review F1.9): refuse duplicates in the same
    // submission. The cycle walk and the count cap treat duplicates
    // as separate entries, so a list like `[A, A]` could exceed the
    // cap on the size of the row, two duplicate sensors fire, and a
    // chain written to the column ends up redundant.
    let mut sorted = new_depends_on.to_vec();
    sorted.sort();
    if let Some([a, _]) = sorted.windows(2).find(|w| w[0] == w[1]) {
        return Err(
            ApiError::BadRequest(format!("depends_on contains {a:?} more than once")).into(),
        );
    }

    // Rule 3: count cap. Checked before "is every id valid" so an over-cap
    // submission always gets the same error shape regardless of which id
    // is invalid — the route does not echo caller input, but the count
    // cap is a stable invariant every caller can compute from their own
    // input.
    if new_depends_on.len() > MAX_DEPENDS_ON {
        return Err(ApiError::BadRequest(format!(
            "depends_on has {} entries, the maximum is {MAX_DEPENDS_ON}",
            new_depends_on.len()
        ))
        .into());
    }

    // Rule 2: every id resolves to an authored pipeline or a Dagster
    // job. `others` is the full authored set with the caller's prior
    // `depends_on` for this_id (already replaced by `new_depends_on` —
    // see `validate_no_cycle`); the lookup is a linear scan because
    // `others` has at most a few dozen entries and the validator is
    // called once per write.
    for dep in new_depends_on {
        let is_authored = others.iter().any(|(id, _)| id == dep);
        let is_dagster = dagster_jobs.iter().any(|j| j == dep);
        if !is_authored && !is_dagster {
            return Err(ApiError::BadRequest(format!(
                "depends_on references unknown pipeline {dep:?} \
                 (must be an existing authored pipeline id or a Dagster job name)"
            ))
            .into());
        }
    }

    // Rule 4: cycle detection. Build an "effective" view of the graph
    // where `this_id`'s `depends_on` is the proposed new set, then DFS
    // from every proposed upstream; any path that reaches `this_id` is a
    // cycle (a→b→…→a).
    validate_no_cycle(this_id, new_depends_on, others)
}

/// Reverse-reference lookup for the delete guard: every authored
/// pipeline whose `depends_on` lists `target_id`. Used by
/// [`delete`] to refuse removal of an upstream that another pipeline
/// still references (final-review fix, "dangling `depends_on` after
/// upstream deletion"). Pure function, no I/O — extracted from the
/// route so the reverse walk is unit-tested directly: the route
/// itself cannot be tested at this seam without a real pool (the
/// existing `state_without_pool()` test fixture returns 503 before
/// any guard runs), so the guard's correctness lives here.
///
/// Order is preserved from `pairs` (the SQL query behind
/// [`collect_authored_depends_on`] returns `ORDER BY created_at`,
/// which is also the order the user sees them in the UI's pipeline
/// list); a stable, predictable order makes the 400 message
/// diff-friendly across runs.
///
/// F2.2 (PR #59 review): the production caller (`delete`) now uses
/// [`referencing_downstreams_partition`] instead, because it needs to
/// fold cross-tenant dependents into a count and only list in-scope
/// ones in the 400 body. This un-scoped form stays as a unit-tested
/// pure helper — it is the obvious fallback when the caller has no
/// tenant (e.g. tests) and a clean way to assert the partition
/// function's behaviour against a known input set.
#[allow(
    dead_code,
    reason = "kept as a pure un-scoped lookup for unit tests; the tenant-aware delete route uses referencing_downstreams_partition"
)]
#[must_use]
pub fn referencing_downstreams(pairs: &[(String, Vec<String>)], target_id: &str) -> Vec<String> {
    pairs
        .iter()
        .filter(|(_, deps)| deps.contains(&target_id.to_owned()))
        .map(|(id, _)| id.clone())
        .collect()
}

/// DFS over the authored `depends_on` graph with `this_id`'s edges
/// overridden to `new_depends_on`. Pure function, no I/O — extracted
/// from [`validate_depends_on`] so the cycle rule has its own unit
/// tests (the 3-cycle fixture is the regression that proves the
/// "treat the edited row as having the proposed edges" rule is
/// applied at the cycle walk, not at the input check).
///
/// Dagster-native jobs are excluded from the walk: they have no
/// declared `depends_on` and cannot, therefore, be part of a cycle —
/// including them here would either over-restrict or under-restrict
/// depending on whether the walk treated their empty `depends_on` as
/// "dead end" or "self".
///
/// PR #57 review (BLOCKER) F1.7: `update` excluded the row being edited
/// from `others` (`collect_authored_depends_on(pool, Some(&id))`), so an
/// edge back to the edited row would miss the "is this an authored
/// pipeline?" filter and be silently skipped. The walk now checks
/// `next == this_id` BEFORE the filter, so a cycle that closes through
/// the edited row is reported exactly the same way as one that closes
/// through any other authored pipeline. The `visited` set stops the walk
/// from going exponential on a fan-in / layered graph: a node visited
/// via one DFS start is not re-visited from the next.
fn validate_no_cycle(
    this_id: &str,
    new_depends_on: &[String],
    others: &[(String, Vec<String>)],
) -> Result<(), ApiRejection> {
    fn visit(
        current: &str,
        this_id: &str,
        new_depends_on: &[String],
        others: &[(String, Vec<String>)],
        on_stack: &mut Vec<String>,
        visited: &mut std::collections::HashSet<String>,
    ) -> Result<(), String> {
        if on_stack.iter().any(|n| n == current) {
            // `current` is being visited on the current DFS path.
            // `current` is necessarily a different node from the one
            // that pointed at it (the caller pushed a different id),
            // so this is always a cycle, not a self-loop.
            return Err(current.to_owned());
        }
        on_stack.push(current.to_owned());
        // The current node's outgoing edges: the NEW set for `this_id`,
        // every other pipeline's stored set.
        let edges: Vec<String> = if current == this_id {
            new_depends_on.to_vec()
        } else {
            others
                .iter()
                .find(|(id, _)| id == current)
                .map(|(_, deps)| deps.clone())
                .unwrap_or_default()
        };
        for next in edges {
            // PR #57 review (BLOCKER) F1.7: the closing-edge check
            // runs BEFORE the "not authored" skip. `update` excludes
            // the row being edited from `others`
            // (`collect_authored_depends_on(pool, Some(&id))`), so an
            // edge back to `this_id` would otherwise pass through the
            // skip as "unknown" and the cycle would never be reported.
            // The 2-cycle and 3-cycle tests via the update path are
            // the regression evidence; the ordering matters.
            if next == this_id {
                return Err(this_id.to_owned());
            }
            if others.iter().all(|(id, _)| id != &next) {
                continue;
            }
            // Already fully explored from a previous DFS start in this
            // call — no cycle reachable from it, so re-visiting is
            // wasted work that turns a fan-in graph exponential.
            if !visited.insert(next.clone()) {
                continue;
            }
            visit(&next, this_id, new_depends_on, others, on_stack, visited)?;
        }
        on_stack.pop();
        Ok(())
    }
    let mut on_stack = Vec::new();
    let mut visited = std::collections::HashSet::new();
    for start in new_depends_on {
        visit(
            start,
            this_id,
            new_depends_on,
            others,
            &mut on_stack,
            &mut visited,
        )
        .map_err(|cycle_back_to| -> ApiRejection {
            ApiError::BadRequest(format!(
                "depends_on would create a cycle back to pipeline {cycle_back_to:?}"
            ))
            .into()
        })?;
    }
    Ok(())
}

/// F2.8 (PR #59 review, `plans/pipelines/day-1-fixes/
/// f2-tenant-scope-and-run-config.md` Part D): the per-edit field
/// validation that every route's editable write path runs — transform
/// grammar (`parse_transform`), `max_retries` range, and
/// `depends_on` — extracted into one helper so `update` and
/// `restore_version` share the SAME gate. Before this helper,
/// `restore_version` only re-validated `depends_on` and silently
/// accepted a stored snapshot whose `transform` the current grammar
/// would refuse; replaying it persisted an editable state no console
/// edit could reach, and a future edit on the same row would 400 on a
/// field whose value the row already carried (and that the route had
/// already approved by saving).
///
/// `depends_on: None` skips the dependency validator entirely (a
/// `restore` always has a snapshot, so its caller passes `Some(...)`;
/// an `update` that did not touch the chain passes `None` because the
/// COALESCE write below leaves the stored chain alone). `max_retries:
/// None` skips the range check the same way — the column has a `CHECK
/// (max_retries BETWEEN 0 AND 5)` constraint, so a stored value is
/// already in range; only a freshly supplied value can be out.
///
/// # Errors
///
/// Returns `ApiRejection` (the route maps to 400) for any rule
/// violation above. Messages are byte-equal to the ones `update`
/// produced before the extraction, so a body-shape diff in the
/// existing assertion set (every `transforms[i]` / `maxRetries` /
/// `depends_on` 400 case the prior sessions pinned) stays green.
///
/// Pure — every dependency the function takes is passed in by the
/// caller, so it is unit-testable without a real pool, Dagster, or a
/// route (the `validate_depends_on_refuses_self_reference_*` tests in
/// this file already exercise the `depends_on` half; the helper exists
/// to keep `update` and `restore_version` in lock-step at the route
/// layer, not to re-shape those unit tests).
pub fn validate_pipeline_input(
    id: &str,
    transforms: &[String],
    max_retries: Option<i16>,
    depends_on: Option<&[String]>,
    others: &[(String, Vec<String>)],
    dagster_jobs: &[String],
) -> Result<(), ApiRejection> {
    // Transform grammar. Identical to the loop `update` ran inline
    // before the extraction — same per-index error shape, same
    // `invalid transform at transforms[{i}]: {err}` message, so the
    // existing assertion `transforms: ["filter(1=1; DROP TABLE x)"]`
    // 400-still-fires (see
    // `update_transform_grammar_on_a_real_pool::
    // an_in_scope_edit_with_a_transform_outside_the_grammar_is_400`
    // and F2.8's restore-side regression test).
    for (index, transform) in transforms.iter().enumerate() {
        crate::transform_grammar::parse_transform(transform).map_err(|err| {
            ApiError::BadRequest(format!("invalid transform at transforms[{index}]: {err}"))
        })?;
    }
    // `max_retries` range. The CHECK constraint in migration `0051`
    // is the database-level safety net; the route's 400 is the
    // client-facing one. `None` means "leave the stored value alone"
    // (the COALESCE write in [`crate::routes::pipelines::pool`]
    // preserves it), so the validator only sees a freshly bound value
    // and the check is necessary exactly when there is one.
    if let Some(value) = max_retries
        && !(0..=5).contains(&value)
    {
        return Err(ApiError::BadRequest("maxRetries must be between 0 and 5".to_owned()).into());
    }
    // `depends_on`. `None` skips (an update that omitted the field);
    // `Some(deps)` re-validates against the live authored graph and
    // Dagster's job list, identical to the call `update` ran inline.
    // Restore always passes `Some(...)` (the snapshot carries its own
    // chain), so the validator runs on every restore.
    if let Some(deps) = depends_on {
        validate_depends_on(id, deps, others, dagster_jobs)?;
    }
    Ok(())
}

// ── BLD-1 part 1: the definition's shape and the save-time check ───────

/// What a create or an update body said the pipeline IS (D1), whichever of
/// the two body forms it used (D3).
#[derive(Debug, Clone)]
pub(crate) struct DefinitionForm {
    /// The inputs, in the order the person listed them.
    pub inputs: Vec<lakehouse_store::pipelines::PipelineInput>,
    /// The steps, in the order they run.
    pub steps: Vec<lakehouse_store::pipelines::PipelineStep>,
    /// The legacy `transforms` the body sent, when it sent the legacy form.
    /// Kept so a bad transform is still refused as `transforms[<i>]`, the
    /// shape the console already parses (D7).
    pub legacy_transforms: Option<Vec<String>>,
}

/// The refusal when a body sends both forms at once.
const BOTH_FORMS: &str =
    "send either inputs and steps, or sourceZone, sourceTable and transforms, not both";
/// The refusal when a body sends neither.
const NO_SOURCE: &str = "sourceZone and sourceTable are required, or inputs and steps";

/// BLD-1 part 1 review R1-B3 / D3a: today's form cannot describe a pipeline
/// with its own inputs and steps, so an edit that sends it is refused rather
/// than flattening that pipeline to one input and no step — which the next run
/// would use to overwrite the output with a copy of the first input.
pub const LEGACY_FORM_CANNOT_EDIT: &str = "This pipeline has inputs and steps this form cannot hold; edit it in the pipeline editor, \
     which sends inputs and steps.";

/// BLD-1 part 1 / D3: the ONE function that turns either body form into
/// D1's shape.
///
/// Today's three fields become one input and, when there are transforms, one
/// `transform` step ([`pipelines::legacy_definition`]); the new fields are
/// used as given. A body that sends both is a 400, because "which one wins"
/// is not a question a caller should have to guess.
///
/// BLD-19: input zones are normalised here, before the compiler sees them,
/// so a legacy `gold.foo` input compiles to and is stored as
/// `serving.foo` — the name the catalog and lineage use. A `bronze` input
/// is untouched: that zone has its own read path in the compiler.
/// BLD-33: the input zone is then held to the closed set `bronze`, `silver`
/// and `serving`; anything else is refused naming `inputs[i]`.
///
/// # Errors
///
/// [`ApiRejection`] (400) when the body sends both forms, neither, or an
/// input zone outside the closed set.
pub(crate) fn definition_form(
    inputs: Option<Vec<lakehouse_store::pipelines::PipelineInput>>,
    steps: Option<Vec<lakehouse_store::pipelines::PipelineStep>>,
    source_zone: Option<&str>,
    source_table: Option<&str>,
    transforms: Option<&[String]>,
) -> Result<DefinitionForm, ApiRejection> {
    let has_new = inputs.is_some() || steps.is_some();
    let has_old = source_zone.is_some() || source_table.is_some() || transforms.is_some();
    if has_new && has_old {
        return Err(ApiError::BadRequest(BOTH_FORMS.to_owned()).into());
    }
    if has_new {
        let mut inputs = inputs.unwrap_or_default();
        canonicalize_input_zones(&mut inputs);
        validate_input_zones(&inputs)?;
        return Ok(DefinitionForm {
            inputs,
            steps: steps.unwrap_or_default(),
            legacy_transforms: None,
        });
    }
    let (Some(zone), Some(table)) = (source_zone, source_table) else {
        return Err(ApiError::BadRequest(NO_SOURCE.to_owned()).into());
    };
    let transforms = transforms.unwrap_or(&[]);
    // The legacy form's transforms keep the `transforms[<i>]` message the
    // console already parses (D7); the compiler checks the same strings again
    // inside their step.
    for (index, transform) in transforms.iter().enumerate() {
        crate::transform_grammar::parse_transform(transform).map_err(|err| {
            ApiError::BadRequest(format!("invalid transform at transforms[{index}]: {err}"))
        })?;
    }
    let zone = canonical_clickhouse_zone(zone);
    let (inputs, steps) = pipelines::legacy_definition(zone, table, transforms);
    validate_input_zones(&inputs)?;
    Ok(DefinitionForm {
        inputs,
        steps,
        legacy_transforms: Some(transforms.to_vec()),
    })
}

/// BLD-19: the one place input zones are normalised for every body form.
/// A restore of a stored definition (which never goes through
/// [`definition_form`]) calls this too, so an old `gold` input cannot reach
/// the compiler or the orchestrator under that spelling.
pub(crate) fn canonicalize_input_zones(inputs: &mut [lakehouse_store::pipelines::PipelineInput]) {
    for input in inputs {
        input.zone = canonical_clickhouse_zone(&input.zone).to_owned();
    }
}

/// BLD-33: refuse any input zone outside the closed set `bronze`, `silver`,
/// `serving` (with legacy `gold` already folded into `serving` by
/// [`canonicalize_input_zones`]). The refusal keeps the console's
/// `inputs[i]` prefix and never echoes the caller's value.
///
/// # Errors
///
/// [`ApiRejection`] (400) carrying `inputs[i]: <fixed sentence>`.
pub(crate) fn validate_input_zones(
    inputs: &[lakehouse_store::pipelines::PipelineInput],
) -> Result<(), ApiRejection> {
    for (index, input) in inputs.iter().enumerate() {
        if !matches!(
            canonical_clickhouse_zone(&input.zone),
            "bronze" | "silver" | "serving"
        ) {
            return Err(
                ApiError::BadRequest(format!("inputs[{index}]: {INPUT_ZONE_REFUSED}")).into(),
            );
        }
    }
    Ok(())
}

/// BLD-19: the inputs and steps a version snapshot replays, with Gold input
/// zones normalised at the same boundary as every other write path. Kept out
/// of `restore_version` so that route stays within the line budget.
/// BLD-33: the restored input zones are also held to the closed set, so an
/// old row with an unknown zone cannot be replayed into a runnable pipeline.
fn canonical_snapshot_definition(
    snapshot: &lakehouse_store::pipelines::PipelineDefinitionSnapshot,
) -> Result<
    (
        Vec<lakehouse_store::pipelines::PipelineInput>,
        Vec<lakehouse_store::pipelines::PipelineStep>,
    ),
    ApiRejection,
> {
    let (mut inputs, steps) = pipelines::snapshot_definition(snapshot);
    canonicalize_input_zones(&mut inputs);
    validate_input_zones(&inputs)?;
    Ok((inputs, steps))
}

/// The editable row an `update` writes, from the body it read and the shape
/// it validated. One place, so a field cannot be forgotten between the two.
fn update_input_from_body(
    form: &DefinitionForm,
    first: &lakehouse_store::pipelines::PipelineInput,
    body: &UpdateBody,
    connector_change: ConnectorChange,
    run_as: lakehouse_store::pipelines::RunAsChange,
) -> Result<UpdatePipelineInput, ApiError> {
    // BLD-12: an edit may only name an active kind, and an incremental one
    // must carry a safe cursor. A batch save resets the incremental fields;
    // nothing is written until this passes (fail closed, fixed 400 messages).
    let materialization = validate_materialization(
        &body.kind,
        body.incremental_column.clone(),
        body.incremental_strategy.clone(),
        body.partition_granularity.clone(),
        body.lookback_hours,
    )?;
    Ok(UpdatePipelineInput {
        kind: body.kind.clone(),
        source_zone: first.zone.clone(),
        source_table: first.table.clone(),
        incremental_column: materialization.incremental_column.clone(),
        incremental_strategy: materialization.incremental_strategy.clone(),
        partition_granularity: materialization.partition_granularity.clone(),
        lookback_hours: materialization.lookback_hours,
        transforms: form.legacy_transforms.clone().unwrap_or_default(),
        inputs: form.inputs.clone(),
        steps: form.steps.clone(),
        // BLD-17 S1-T3 / D3: `None` keeps what the row stores (the store's
        // `COALESCE`), `Some` replaces it; the route already checked the
        // effective list against this save's steps.
        published: body.published.clone(),
        on_column_change: body.on_column_change.clone(),
        fbic_enabled: body.fbic_enabled,
        target_zone: body.target_zone.clone(),
        target_table: body.target_table.clone(),
        schedule: body.schedule.clone(),
        owner: body.owner.clone().filter(|o| !o.trim().is_empty()),
        description: body.description.clone().filter(|d| !d.trim().is_empty()),
        max_retries: body.max_retries,
        depends_on: body.depends_on.clone(),
        connector_id: connector_change,
        run_as,
    })
}

/// R1-B3 / D3a: a body in today's form, applied to the definition it may
/// edit — or the 409 that says it cannot hold this pipeline.
///
/// Today's form describes one input and at most one `transform` step. On a
/// pipeline of exactly that shape it keeps the stored names and changes only
/// the zone, the table and the transforms; on any other it is refused, because
/// storing one input and no step over (say) the assistant's SQL steps would
/// make the next run overwrite the output with a copy of the first input.
///
/// # Errors
///
/// [`ApiRejection`] 409 with [`LEGACY_FORM_CANNOT_EDIT`], or 400 when the
/// legacy body has no source (which [`definition_form`] has already refused).
fn legacy_form_over_stored(
    form: &DefinitionForm,
    stored: &lakehouse_store::pipelines::AuthoredDefinition,
    source_zone: Option<&str>,
    source_table: Option<&str>,
) -> Result<DefinitionForm, ApiRejection> {
    let (Some(zone), Some(table)) = (source_zone, source_table) else {
        return Err(ApiError::BadRequest(NO_SOURCE.to_owned()).into());
    };
    let Some(input) = stored.inputs.first() else {
        return Err(ApiError::Conflict(LEGACY_FORM_CANNOT_EDIT.to_owned()).into());
    };
    if !crate::pipeline_compile::is_legacy_shape(&stored.inputs, &stored.steps) {
        return Err(ApiError::Conflict(LEGACY_FORM_CANNOT_EDIT.to_owned()).into());
    }
    let input_name = input.name.clone();
    let step_name = stored.steps.first().map_or_else(
        || {
            if input_name.eq_ignore_ascii_case("transformed") {
                "transformed_1".to_owned()
            } else {
                "transformed".to_owned()
            }
        },
        |step| step.name().to_owned(),
    );
    let transforms = form.legacy_transforms.clone().unwrap_or_default();
    let inputs = vec![lakehouse_store::pipelines::PipelineInput {
        name: input_name.clone(),
        // BLD-19: this path rebuilds the input from the RAW body zone,
        // bypassing `definition_form`'s normalisation. A legacy `gold`
        // source must still be stored as `serving`, the Gold database
        // the catalog and lineage name.
        zone: canonical_clickhouse_zone(zone).to_owned(),
        table: table.to_owned(),
    }];
    // BLD-33: the raw body zone was canonicalised just above; hold it to the
    // same closed input-zone set every other write path applies.
    validate_input_zones(&inputs)?;
    Ok(DefinitionForm {
        inputs,
        steps: if transforms.is_empty() {
            Vec::new()
        } else {
            vec![lakehouse_store::pipelines::PipelineStep::Transform {
                name: step_name,
                reads: input_name,
                transforms,
            }]
        },
        legacy_transforms: form.legacy_transforms.clone(),
    })
}

/// The first of a definition's inputs — the one a connector or a per-table
/// upstream watches (D12). The compiler refuses a definition with none; this
/// is the route's own guard for the same case before it reaches the compiler.
/// BLD-13: `pub(crate)` so the `ready` transition reuses this exact guard on
/// a stored definition rather than growing a second copy of it.
pub(crate) fn first_of(
    inputs: &[lakehouse_store::pipelines::PipelineInput],
) -> Result<lakehouse_store::pipelines::PipelineInput, ApiRejection> {
    inputs.first().cloned().ok_or_else(|| {
        ApiError::BadRequest("a pipeline needs at least one input".to_owned()).into()
    })
}

/// [`first_of`] on a normalized body.
pub(crate) fn first_input(
    form: &DefinitionForm,
) -> Result<lakehouse_store::pipelines::PipelineInput, ApiRejection> {
    first_of(&form.inputs)
}

/// The `app_user` a principal acts as, or `None` for a service identity — D10
/// only moves an author to a person.
fn caller_user_id(principal: &Principal) -> Option<Uuid> {
    match principal.id {
        PrincipalId::User(user_id) => Some(user_id),
        PrincipalId::Service(_) => None,
    }
}

/// The one sentence a definition refusal is shown with: the item at fault,
/// then the fixed text that explains it (D7).
///
/// BLD-1 part 1 review R1-CI1: the text is this repository's own — built from
/// `DefinitionError`'s two fields, never from an error's `Display` and never
/// from a parser, a rewriter or `ClickHouse` — and saying so in ONE function
/// is what keeps `tests/sec11_guard.rs` (which flags an error's own text in a
/// response) honest without an allowlist.
pub(crate) fn definition_message(err: &crate::pipeline_compile::DefinitionError) -> String {
    format!("{}: {}", err.path(), err.message())
}

/// BLD-1 part 1 / D2–D6: the compiler's refusal as the route answers it (400).
pub(crate) fn definition_rejection(err: &crate::pipeline_compile::DefinitionError) -> ApiRejection {
    ApiError::BadRequest(definition_message(err)).into()
}

/// The catalog database a Bronze input is read through, when configured
/// (`Config::iceberg_query_db`, the same name the orchestrator is told).
pub(crate) fn catalog_db(state: &AppState) -> Option<&str> {
    state.config.iceberg_query_db.as_ref().map(Ident::as_str)
}

/// Who a pipeline reads as, resolved once for both the save-time check (D9)
/// and the run route (D8).
pub(crate) enum PipelineActor {
    /// A real, active person, with the principal their roles and tenant list
    /// resolve to right now.
    Author(Box<Principal>),
    /// No author, or an author who is no longer active. The save path runs
    /// every check except the rewrite and stores nothing new about who the
    /// pipeline is (D9); the run path refuses with [`NO_AUTHOR_REASON`].
    NoAuthor,
}

/// Load the principal a pipeline reads as — the body of what
/// [`compile_pipeline`] did inline before BLD-1 part 1 (D9 asks the save
/// path and the run route to share it rather than keep two copies).
///
/// # Errors
///
/// [`ApiError`] for a database failure, through `upstream_error` so no driver
/// text reaches the response.
pub(crate) async fn pipeline_actor(
    pool: &PgPool,
    run_as: Option<Uuid>,
) -> Result<PipelineActor, ApiError> {
    let Some(run_as) = run_as else {
        return Ok(PipelineActor::NoAuthor);
    };
    match lakehouse_store::identity::user_status(pool, run_as).await? {
        // `ON DELETE SET NULL` means a deleted author is `None` above; this
        // covers the row that is still there but is not active.
        Some(status) if status == "active" => {}
        _ => return Ok(PipelineActor::NoAuthor),
    }
    match lakehouse_auth::repository::load_principal_for_user(
        pool,
        run_as,
        "local".to_owned(),
        false,
    )
    .await
    {
        Ok(principal) => Ok(PipelineActor::Author(Box::new(principal))),
        // Raced with a delete: it now IS no author.
        Err(lakehouse_auth::AuthError::NotFound) => Ok(PipelineActor::NoAuthor),
        // BLD-1 review BLOCKER 1: a database failure goes through
        // `upstream_error` — fixed message plus a reference id to the caller,
        // the driver's own text to the log only (AGENTS.md principle 4).
        Err(lakehouse_auth::AuthError::Database(source)) => {
            Err(upstream_error::report_sqlx(&upstream_error::STORE, &source)
                .into_api_error(upstream_error::FailedAs::Internal))
        }
        Err(other) => Err(upstream_error::internal_error(
            &upstream_error::STORE,
            &other,
        )),
    }
}

/// Why the gate or the rewrite refused a statement.
///
/// The two callers answer it differently on purpose: the run route (D8) keeps
/// each one's own status, and the save path (D9) answers both as a 422 naming
/// the step, because a person is editing a pipeline and no retry is involved.
pub(crate) enum EnforcementRefusal {
    /// The tenant gate refused — a fixed sentence from the gate, or an outage
    /// that must keep its own status (R1-S1).
    Gate(ApiError),
    /// The policy rewrite refused.
    Rewrite(Box<crate::policy_engine::EnforcementError>),
}

// The conversion to the route's answer lives in `pipeline_refusal_rejection`
// (save/preview) and `gate_refusal_as_unprocessable` (orchestrator compile),
// so the outage/refusal split has one owner per route contract.

/// BLD-34(b) / BLD-1 AC8: the honest sentence the pipeline builder answers
/// when the person authoring it may not read one of its tables.
///
/// The authoring routes are not a data read: the caller already named the
/// table in their own definition, and AC8 asks for an honest refusal. The
/// general `SEC-20`/`GOV-7` "Table not found or not available..." wording
/// still applies everywhere else (Query Studio, dashboards, embeds, alerts,
/// the orchestrator compile route), where the missing-vs-hidden ambiguity is
/// part of the non-disclosure rule. Keeping the change at the pipeline
/// builder site leaves those routes and their tests untouched.
pub(crate) const PIPELINE_TABLE_NOT_READABLE: &str =
    "you may not read this table; ask an administrator for read access";

/// Turn a pipeline builder's gate/rewrite refusal into the route's 422: names
/// the input or step at fault (`inputs[i]`/`steps[i]`, or `published[i]` when
/// forced), maps a hidden table to [`PIPELINE_TABLE_NOT_READABLE`] (BLD-34),
/// and keeps every other fixed sentence as it was.
pub(crate) fn pipeline_refusal_rejection(
    inputs: &[lakehouse_store::pipelines::PipelineInput],
    steps: &[lakehouse_store::pipelines::PipelineStep],
    refusal: EnforcementRefusal,
    forced_path: Option<&str>,
) -> ApiRejection {
    match refusal {
        EnforcementRefusal::Gate(err) => {
            let Some(original) = gate_message(&err) else {
                // Not a refusal: an outage keeps its own status (R1-S1).
                return ApiRejection(err);
            };
            let path = forced_path.map_or_else(
                || refusal_path(inputs, steps, None, &original),
                str::to_owned,
            );
            let message = if crate::policy_engine::is_table_not_available_message(&original) {
                PIPELINE_TABLE_NOT_READABLE.to_owned()
            } else {
                original
            };
            ApiRejection(ApiError::Unprocessable(format!("{path}: {message}")))
        }
        EnforcementRefusal::Rewrite(err) => {
            let table = match err.as_ref() {
                crate::policy_engine::EnforcementError::TableNotReadable(table) => {
                    Some(table.as_str())
                }
                _ => None,
            };
            let original = crate::policy_engine::enforcement_error_message(err.as_ref());
            let path = forced_path.map_or_else(
                || refusal_path(inputs, steps, table, &original),
                str::to_owned,
            );
            let message = if table.is_some() {
                PIPELINE_TABLE_NOT_READABLE.to_owned()
            } else {
                original
            };
            ApiRejection(ApiError::Unprocessable(format!("{path}: {message}")))
        }
    }
}

/// The gate and the rewrite for one statement, as `author` in `tenant_id` —
/// the one path Query Studio, the run route and the save path share.
///
/// # Errors
///
/// [`EnforcementRefusal`] when the tenant gate or the rewrite refuses.
pub(crate) async fn check_and_rewrite(
    state: &AppState,
    author: &Principal,
    tenant_id: Option<Uuid>,
    sql: &str,
) -> Result<String, EnforcementRefusal> {
    crate::routes::query::gate_statement(
        state,
        sql,
        &sqlparser::dialect::ClickHouseDialect {},
        crate::routes::query::GateActor::AsTenant {
            principal: author,
            tenant_id,
        },
    )
    .await
    .map_err(EnforcementRefusal::Gate)?;
    let placeholders = crate::sql_rewrite::PlaceholderValues {
        principal_id: Some(author.id.uuid().to_string()),
        principal_tenant_ids: author.tenant_ids.iter().map(ToString::to_string).collect(),
    };
    let obligations_source = crate::policy_engine::PolicyEngineObligations::from_state(state);
    crate::policy_engine::rewrite_sql_for_roles(
        sql,
        &sqlparser::dialect::ClickHouseDialect {},
        crate::sql_rewrite::Engine::ClickHouse,
        &author.role_names,
        &placeholders,
        &obligations_source,
    )
    .await
    .map_err(|err| EnforcementRefusal::Rewrite(Box::new(err)))
}

/// The tables one step introduces, when it is a SQL step. A `transform` step
/// reads a CTE, so it can never introduce a table of its own.
fn step_tables(step: &lakehouse_store::pipelines::PipelineStep) -> Option<Vec<String>> {
    let lakehouse_store::pipelines::PipelineStep::Sql { sql, .. } = step else {
        return None;
    };
    crate::sql_rewrite::referenced_tables(sql, &sqlparser::dialect::ClickHouseDialect {})
}

/// Which input or step a gate or rewrite refusal belongs to (D7).
///
/// The table the engine refused is the honest answer when the refusal names
/// one; otherwise the first item whose own text mentions a table the message
/// names; otherwise the last step, which is the item a person would look at.
fn refusal_path(
    inputs: &[lakehouse_store::pipelines::PipelineInput],
    steps: &[lakehouse_store::pipelines::PipelineStep],
    table: Option<&str>,
    message: &str,
) -> String {
    if let Some(table) = table {
        if let Some(index) = inputs.iter().position(|i| i.location() == table) {
            return format!("inputs[{index}]");
        }
        if let Some(index) = steps.iter().position(|step| {
            step_tables(step).is_some_and(|tables| tables.iter().any(|t| t == table))
        }) {
            return format!("steps[{index}]");
        }
    }
    for (index, input) in inputs.iter().enumerate() {
        if message.contains(&input.location()) {
            return format!("inputs[{index}]");
        }
    }
    for (index, step) in steps.iter().enumerate() {
        if step_tables(step).is_some_and(|tables| tables.iter().any(|t| message.contains(t))) {
            return format!("steps[{index}]");
        }
    }
    steps
        .len()
        .checked_sub(1)
        .map_or_else(|| "inputs[0]".to_owned(), |index| format!("steps[{index}]"))
}

/// The fixed sentence inside a gate refusal — or `None` when the gate did not
/// refuse at all.
///
/// BLD-1 part 1 review R1-S1: only the gate's own refusals (the `SEC-20` table
/// sentence, the listing sentence, a tenant the author may not act as) are a
/// 422 at save. An outage — an unreachable database, a failed count — keeps its
/// own status, exactly as it does on the run route
/// (`gate_refusal_as_unprocessable`): an outage must not read as a bad
/// request.
fn gate_message(err: &ApiError) -> Option<String> {
    match err {
        ApiError::NotFound(message) | ApiError::Unprocessable(message) => Some(message.clone()),
        _ => None,
    }
}

/// BLD-36: how the `DESCRIBE` schema probe treats a table `ClickHouse` does
/// not know (`60` `UNKNOWN_TABLE` / `81` `UNKNOWN_DATABASE`).
///
/// A chained pipeline may be authored as a draft before its upstream's
/// output table has materialized (BLD-25), so `create`/`update`/`restore`
/// keep that allowance on a save. `generate` and `draft -> ready` are
/// different: an LLM draft must not store a nonexistent table, and a stored
/// draft must never be promoted to `ready` while its compiled SQL names an
/// unknown column or table (BLD-36). One case keeps the allowance on
/// `draft -> ready`: a Bronze-only pipeline chained behind an ingest job
/// (`ingest_job` / `file_ingest_job`) is legitimately ready before its
/// first load creates that Bronze table — the dependency sensor starts it
/// only after the ingest run lands, as the G7 gate exercises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TableProbePolicy {
    /// `60`/`81` is logged and skipped so a draft can name an upstream output
    /// that has not run yet.
    AllowUnmaterialized,
    /// `60`/`81` is refused like every other `ClickHouse` statement error.
    RequireMaterialized,
}

/// BLD-36: the `draft -> ready` probe policy. A Bronze-only pipeline that
/// waits on a per-table ingest upstream must be promotable before the first
/// ingest creates its table; everything else must have its tables and
/// columns materialized.
pub(crate) fn draft_ready_probe_policy(
    inputs: &[lakehouse_store::pipelines::PipelineInput],
    depends_on: &[String],
) -> TableProbePolicy {
    let waits_for_ingest = depends_on
        .iter()
        .any(|dep| PER_TABLE_UPSTREAMS.iter().any(|(job, _)| dep == job));
    if waits_for_ingest
        && !inputs.is_empty()
        && inputs
            .iter()
            .all(|input| canonical_clickhouse_zone(&input.zone) == "bronze")
    {
        TableProbePolicy::AllowUnmaterialized
    } else {
        TableProbePolicy::RequireMaterialized
    }
}

/// `BLD-25` (QA `LH-BLD-15-06`): probe the rewritten pipeline SQL against
/// `ClickHouse` using the shared [`crate::routes::support::describe_columns`]
/// `DESCRIBE (SELECT * FROM (...))` helper — the exact probe
/// `pipeline_preview` and `dashboard_sources` already use, so schema checks
/// stay in one place (`AGENTS.md` rule 4).
///
/// Runs only AFTER the tenant gate and policy rewrite succeed, so un-gated SQL
/// never reaches `ClickHouse`.
///
/// - `Ok(_)` — `ClickHouse` resolved every referenced table, column and type.
/// - `ChError::Server` with a statement error (e.g. `47` `UNKNOWN_IDENTIFIER`,
///   `16` `NO_SUCH_COLUMN_IN_TABLE`, `62` `SYNTAX_ERROR`, `43`/`53`/`386`
///   type mismatch): refused with `422` using
///   [`upstream_error::ch_failure_for_console`] (fixed sentence + reference,
///   never raw engine text, `SEC-11`) and the D7 step/input path.
/// - `60` (`UNKNOWN_TABLE`) / `81` (`UNKNOWN_DATABASE`): skipped only under
///   [`TableProbePolicy::AllowUnmaterialized`], so chained drafts can be
///   authored before their upstream has run; refused under
///   [`TableProbePolicy::RequireMaterialized`] (BLD-36 `generate` and
///   `draft -> ready`).
/// - Transport / cancelled / non-statement errors (e.g. offline test harness
///   where `ClickHouse` is unreachable or mocked without `DESCRIBE`): logged
///   at `debug` and skipped honestly so offline suites keep working.
async fn validate_compiled_schema(
    state: &AppState,
    inputs: &[lakehouse_store::pipelines::PipelineInput],
    steps: &[lakehouse_store::pipelines::PipelineStep],
    rewritten: &str,
    path: Option<&str>,
    policy: TableProbePolicy,
) -> Result<(), ApiRejection> {
    let Err(err) = crate::routes::support::describe_columns(&state.clickhouse, rewritten).await
    else {
        return Ok(());
    };
    if let lakehouse_clickhouse::ChError::Server(ref text) = err
        && upstream_error::is_statement_error(text)
    {
        if matches!(err.server_code(), Some(60 | 81))
            && policy == TableProbePolicy::AllowUnmaterialized
        {
            tracing::debug!(
                code = err.server_code(),
                "pipeline schema check skipped: referenced table is not yet materialized in ClickHouse"
            );
            return Ok(());
        }
        let failure = upstream_error::ch_failure_for_console(&upstream_error::DATABASE, &err);
        let target_path = path.map_or_else(
            || refusal_path(inputs, steps, None, &failure.recorded),
            str::to_owned,
        );
        return Err(ApiError::Unprocessable(format!("{target_path}: {}", failure.recorded)).into());
    }
    tracing::debug!(
        error = %err,
        "pipeline schema check skipped: ClickHouse unavailable or did not answer DESCRIBE"
    );
    Ok(())
}

/// BLD-1 part 1 / D9 + `BLD-25` (`LH-BLD-15-06`): the gate, the policy
/// rewrite, and the `ClickHouse` `DESCRIBE` column/schema probe for the whole
/// compiled statement, as the person the pipeline will read as, answered as a
/// 422 that names the input or step at fault (D7).
///
/// No author is not a refusal here: a pipeline created by a service identity
/// has nobody to read as, and D9 stores it compiled-but-unchecked until an
/// administrator assigns an author. It does not run in the meantime (D2, the
/// run route's 409).
///
/// # Errors
///
/// [`ApiRejection`] (422) with `<inputs[i]|steps[i]>: <fixed sentence>` when
/// the gate, the rewrite, or the `ClickHouse` schema probe refuses. `path`
/// names the item instead when the caller is checking a statement that is not
/// the output (a published step, which the pipeline does not name in
/// `inputs`/`steps` but under `published[i]`).
pub(crate) async fn save_check_compiled(
    state: &AppState,
    tenant_id: Option<Uuid>,
    run_as: Option<Uuid>,
    inputs: &[lakehouse_store::pipelines::PipelineInput],
    steps: &[lakehouse_store::pipelines::PipelineStep],
    compiled: &str,
    path: Option<&str>,
    policy: TableProbePolicy,
) -> Result<(), ApiRejection> {
    let actor = pipeline_actor(crate::routes::pipelines::pool(state)?, run_as).await?;
    let PipelineActor::Author(author) = actor else {
        return Ok(());
    };
    let rewritten = match check_and_rewrite(state, &author, tenant_id, compiled).await {
        Ok(rewritten) => rewritten,
        Err(refusal) => {
            return Err(pipeline_refusal_rejection(inputs, steps, refusal, path));
        }
    };
    validate_compiled_schema(state, inputs, steps, &rewritten, path, policy).await
}

/// The upstream half of a creation: refuse `depends_on` entries that are not
/// this deployment's pipelines or `Dagster` jobs, that form a cycle, or that
/// name the id being created.
///
/// Dagster unreachable degrades to "no Dagster upstreams accepted" rather
/// than 500ing the write — the rule "no cycle through authored pipelines"
/// still fires, and the "every id is a live job" rule fires again on the next
/// edit once Dagster is back.
///
/// # Errors
///
/// [`ApiRejection`] (400) from [`validate_depends_on`], with its own message.
pub(crate) async fn validate_upstreams(
    state: &AppState,
    id: &str,
    depends_on: &[String],
    route: &'static str,
) -> Result<(), ApiRejection> {
    let dagster_jobs = match state.dagster.list_jobs().await {
        Ok(jobs) => jobs,
        Err(err) => {
            tracing::warn!(%err, route, "dagster unreachable, depends_on accepts authored upstreams only");
            Vec::new()
        }
    };
    let others = crate::routes::authored_pipelines::collect_authored_depends_on(
        crate::routes::pipelines::pool(state)?,
        None,
    )
    .await?;
    validate_depends_on(id, depends_on, &others, &dagster_jobs)
}

/// BLD-1 part 1 / D2–D6 + D9: compile a definition and run the save-time gate
/// and rewrite as `run_as`, in that order — the one step `create`, `update`
/// and `restore_version` all run before a write.
///
/// Returns the compiled statement, which the caller does not need yet but
/// which the run route's answer (D8) is built from, so keeping it makes the
/// two answers provably the same text.
///
/// # Errors
///
/// [`ApiRejection`]: 400 naming the input or step at fault for D2–D6, 422 for
/// the gate or the rewrite (D7, D9).
pub(crate) async fn compile_and_save_check(
    state: &AppState,
    tenant_id: Option<Uuid>,
    run_as: Option<Uuid>,
    inputs: &[lakehouse_store::pipelines::PipelineInput],
    steps: &[lakehouse_store::pipelines::PipelineStep],
    target: (&str, &str),
    policy: TableProbePolicy,
) -> Result<String, ApiRejection> {
    let compiled = crate::pipeline_compile::validate_and_compile(
        inputs,
        steps,
        Some(target),
        catalog_db(state),
    )
    .map_err(|err| definition_rejection(&err))?;
    save_check_compiled(
        state, tenant_id, run_as, inputs, steps, &compiled, None, policy,
    )
    .await?;
    Ok(compiled)
}

/// BLD-17 D6: the one refusal an `onColumnChange` outside the three choices
/// gets on every save — the same sentence on create, update and restore.
pub(crate) const ON_COLUMN_CHANGE_REFUSED: &str = "onColumnChange must be fail, add or replace";

/// BLD-17 D3/P9: parse a wire `onColumnChange` into its stored spelling.
///
/// # Errors
///
/// [`ApiRejection`] (400) with [`ON_COLUMN_CHANGE_REFUSED`] for anything else.
pub(crate) fn parse_on_column_change(value: &str) -> Result<String, ApiRejection> {
    lakehouse_store::pipelines::OnColumnChange::parse(value)
        .map(|choice| choice.as_str().to_owned())
        .ok_or_else(|| ApiError::BadRequest(ON_COLUMN_CHANGE_REFUSED.to_owned()).into())
}

/// BLD-17 S1-T3 / D3 + P3: the published list's save-time half, shared by
/// create, update, restore, generate and `draft -> ready` so every save
/// answers the same sentences.
///
/// 1. Each zone is canonicalised (`BLD-19`: `gold` → `serving`) and refused
///    with [`validate_target_zone`] — one zone rule, as for the output.
/// 2. [`crate::pipeline_compile::check_published`] applies P1/P3's rules and
///    names `published[i].step` / `published[i].table`.
/// 3. Each published statement (the pipeline up to that step, D4) is compiled
///    and put through the SAME gate and rewrite as the output, through
///    [`save_check_compiled`] with the path `published[i]` — a masked column
///    of the author is masked there too (D4, security rule 1).
///
/// Returns the canonicalised list, which is what the caller stores.
///
/// # Errors
///
/// [`ApiRejection`] 400 for a rule of [`crate::pipeline_compile`], 422 for a
/// gate or rewrite refusal, and the zone sentence for a Bronze entry.
pub(crate) async fn check_published_definition(
    state: &AppState,
    tenant_id: Option<Uuid>,
    run_as: Option<Uuid>,
    inputs: &[lakehouse_store::pipelines::PipelineInput],
    steps: &[lakehouse_store::pipelines::PipelineStep],
    target: (&str, &str),
    published: &[PublishedStep],
    policy: TableProbePolicy,
) -> Result<Vec<PublishedStep>, ApiRejection> {
    let mut canonical: Vec<PublishedStep> = Vec::with_capacity(published.len());
    for (index, entry) in published.iter().enumerate() {
        let zone = canonical_clickhouse_zone(&entry.zone).to_owned();
        validate_target_zone(&zone).map_err(|rejection| match rejection.0 {
            ApiError::BadRequest(message) => ApiRejection(ApiError::BadRequest(format!(
                "published[{index}].zone: {message}"
            ))),
            other => ApiRejection(other),
        })?;
        canonical.push(PublishedStep {
            zone,
            ..entry.clone()
        });
    }
    crate::pipeline_compile::check_published(inputs, steps, target, &canonical)
        .map_err(|err| definition_rejection(&err))?;
    let statements =
        crate::pipeline_compile::compile_published(inputs, steps, &canonical, catalog_db(state))
            .map_err(|err| definition_rejection(&err))?;
    for (index, statement) in statements.iter().enumerate() {
        save_check_compiled(
            state,
            tenant_id,
            run_as,
            inputs,
            steps,
            statement,
            Some(&format!("published[{index}]")),
            policy,
        )
        .await?;
    }
    Ok(canonical)
}

/// BLD-17 S1-T3: a NEW pipeline's save-time checks — the published list
/// (canonicalised, P1/P3-checked, gated as the author) and the output's own
/// compile/gate/rewrite, plus the parsed column choice.
///
/// `published` absent is "none" and `on_column_change` absent is P10's
/// `add`, the choice a new pipeline starts with. One function so `create`
/// and the assistant's `generate` route cannot check one and skip the other
/// (`BLD-13`).
///
/// # Errors
///
/// [`ApiRejection`] from [`check_published_definition`],
/// [`compile_and_save_check`] or [`parse_on_column_change`].
#[allow(
    clippy::too_many_arguments,
    reason = "the save-time gate takes one parameter per definition field (state, tenant, author, inputs, steps, target, published, column choice) plus the BLD-36 probe policy; grouping them would only move the list into a struct"
)]
pub(crate) async fn check_new_pipeline_definition(
    state: &AppState,
    tenant_id: Option<Uuid>,
    run_as: Option<Uuid>,
    inputs: &[lakehouse_store::pipelines::PipelineInput],
    steps: &[lakehouse_store::pipelines::PipelineStep],
    target: (&str, &str),
    published: &[PublishedStep],
    on_column_change: Option<&str>,
    policy: TableProbePolicy,
) -> Result<(Vec<PublishedStep>, String), ApiRejection> {
    let published = check_published_definition(
        state, tenant_id, run_as, inputs, steps, target, published, policy,
    )
    .await?;
    compile_and_save_check(state, tenant_id, run_as, inputs, steps, target, policy).await?;
    let choice = parse_on_column_change(
        on_column_change.unwrap_or(lakehouse_store::pipelines::OnColumnChange::Add.as_str()),
    )?;
    Ok((published, choice))
}

/// BLD-17 S1-T3/D3: an EDIT's save-time checks — the published list this save
/// ENDS with (the body's when it sent one, the stored list otherwise) checked
/// against this save's steps, the output's compile/gate/rewrite, and the
/// parsed column choice (`None` keeps the stored one).
///
/// A client that does not know `published` and renames a published step is
/// refused at `published[i].step` instead of leaving the entry dangling.
///
/// # Errors
///
/// [`ApiRejection`] from the three checks named in
/// [`check_new_pipeline_definition`].
pub(crate) async fn check_edited_definition(
    state: &AppState,
    tenant_id: Option<Uuid>,
    run_as: Option<Uuid>,
    inputs: &[lakehouse_store::pipelines::PipelineInput],
    steps: &[lakehouse_store::pipelines::PipelineStep],
    body: &mut UpdateBody,
    stored_published: &[PublishedStep],
) -> Result<(), ApiRejection> {
    let target = (body.target_zone.clone(), body.target_table.clone());
    let effective = body
        .published
        .clone()
        .unwrap_or_else(|| stored_published.to_vec());
    let canonical = check_published_definition(
        state,
        tenant_id,
        run_as,
        inputs,
        steps,
        (&target.0, &target.1),
        &effective,
        TableProbePolicy::AllowUnmaterialized,
    )
    .await?;
    compile_and_save_check(
        state,
        tenant_id,
        run_as,
        inputs,
        steps,
        (&target.0, &target.1),
        TableProbePolicy::AllowUnmaterialized,
    )
    .await?;
    if body.published.is_some() {
        body.published = Some(canonical);
    }
    if let Some(text) = body.on_column_change.clone() {
        body.on_column_change = Some(parse_on_column_change(&text)?);
    }
    Ok(())
}

/// The author the pipeline has AFTER this write, for the save-time check
/// (D9): `Set` is that person, `Clear` is nobody, `Keep` is the stored one.
fn effective_run_as(
    change: lakehouse_store::pipelines::RunAsChange,
    current: Option<Uuid>,
) -> Option<Uuid> {
    match change {
        lakehouse_store::pipelines::RunAsChange::Set(user_id) => Some(user_id),
        lakehouse_store::pipelines::RunAsChange::Clear => None,
        lakehouse_store::pipelines::RunAsChange::Keep => current,
    }
}

/// BLD-1 part 1 / D10 (`SEC-71`) and D10a: what an edit does to the author.
///
/// - the inputs or steps did not change: `Keep` — an edit of the schedule, the
///   description or the retries asks for nothing else;
/// - a person who is not already the author changed them: `Set` that person,
///   because reading as someone else after their edit is how an editor would
///   see rows they may not see;
/// - an identity that cannot be read as changed them (a service identity):
///   `Clear`, unless it holds the unrestricted (`*:*`) grant, which D10a
///   leaves alone. The pipeline then does not run until an administrator
///   assigns who it reads as.
pub(crate) fn author_after_edit(
    current: Option<Uuid>,
    caller: Option<Uuid>,
    caller_is_unrestricted: bool,
    reads_changed: bool,
) -> lakehouse_store::pipelines::RunAsChange {
    use lakehouse_store::pipelines::RunAsChange;
    if !reads_changed {
        return RunAsChange::Keep;
    }
    match caller {
        Some(user_id) if Some(user_id) != current => RunAsChange::Set(user_id),
        Some(_) => RunAsChange::Keep,
        None if caller_is_unrestricted => RunAsChange::Keep,
        None => RunAsChange::Clear,
    }
}

/// The `create` side of [`check_connector_for_definition`]: a body that names
/// a connector has that connector checked against the tenant and the first
/// input; a body without one has nothing to check.
///
/// # Errors
///
/// [`ApiRejection`] (400) from [`check_connector_for_definition`].
pub(crate) async fn check_named_connector(
    state: &AppState,
    connector_id: Option<&str>,
    tenant_id: Option<Uuid>,
    inputs: &[lakehouse_store::pipelines::PipelineInput],
) -> Result<(), ApiRejection> {
    let Some(connector_id) = connector_id else {
        return Ok(());
    };
    let pool = crate::routes::pipelines::pool(state)?;
    check_connector_for_definition(
        pool,
        &ConnectorChange::Set(connector_id.to_owned()),
        None,
        tenant_id,
        inputs,
    )
    .await
}

/// BLD-1 part 1 / D12 + BLD-9 decision 7: a connector names the one Bronze
/// table its ingest job writes, so a pipeline that keeps or sets one reads
/// exactly one input, and that input must be a table the connector loads.
///
/// # Errors
///
/// [`ApiRejection`] (400) when the definition has more than one input or the
/// input is not one of the connector's tables — the same sentences `create`
/// and `update` answer with, from this one helper.
pub(crate) async fn check_connector_for_definition(
    pool: &PgPool,
    change: &ConnectorChange,
    current_connector: Option<&str>,
    tenant_id: Option<Uuid>,
    inputs: &[lakehouse_store::pipelines::PipelineInput],
) -> Result<(), ApiRejection> {
    // Absent `connectorId` keeps the stored one, and the source may still
    // change in the same body, so the rule is checked against the connector
    // the row will END with (BLD-7 review SHOULD-FIX 1). A kept connector's
    // tenant was checked when it was set; a newly named one is checked here.
    let (connector_id, check_tenant) = match change {
        ConnectorChange::Clear => return Ok(()),
        ConnectorChange::Set(connector_id) => (connector_id.clone(), true),
        ConnectorChange::Keep => match current_connector {
            Some(connector_id) => (connector_id.to_owned(), false),
            None => return Ok(()),
        },
    };
    if inputs.len() != 1 {
        return Err(ApiError::BadRequest(
            "a pipeline with a connector has exactly one input".to_owned(),
        )
        .into());
    }
    if check_tenant {
        crate::routes::pipelines::require_connector_in_tenant(pool, &connector_id, tenant_id)
            .await?;
    }
    let first = first_of(inputs)?;
    validate_connector_source(pool, &connector_id, &first.zone, &first.table).await
}

/// Whether the orchestrator has a job for pipeline `id` right now.
pub async fn job_is_loaded(state: &AppState, id: &str) -> bool {
    let name = job_name(id);
    state
        .dagster
        .list_jobs()
        .await
        .is_ok_and(|jobs| jobs.contains(&name))
}

/// `GET /api/pipelines/runnable` — every `ready`/`paused` authored
/// pipeline with its definition, for the orchestrator's job factory.
///
/// # Errors
///
/// 403 for anyone but a service identity or a Platform Admin (see the
/// module doc); 503 with
/// no database; 500 on a database failure.
pub async fn runnable(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    if !matches!(principal.id, PrincipalId::Service(_))
        && !crate::routes::catalog::is_unrestricted(&principal)
    {
        return Err(ApiError::PermissionDenied(
            "only the orchestrator's service identity reads every tenant's pipelines".to_owned(),
        )
        .into());
    }
    let pool = crate::routes::pipelines::pool(&state)?;
    let page = pipelines::list_runnable_pipelines(pool).await?;
    if !page.skipped.is_empty() {
        let skipped_ids: Vec<&str> = page.skipped.iter().map(|s| s.id.as_str()).collect();
        tracing::warn!(
            skipped_count = page.skipped.len(),
            skipped_ids = ?skipped_ids,
            "GET /api/pipelines/runnable skipped corrupt pipeline definitions"
        );
    }
    Ok(ApiJson(json!({
        "pipelines": page.pipelines,
        "skipped": page.skipped,
    })))
}

/// `GET /api/pipelines/runnable/triggers` — slim live trigger metadata for all
/// `status = 'ready'` authored pipelines across every tenant (`BLD-24` D4b,
/// `LH-EXTRA-16`).
///
/// Called on each tick by `authored_dependency_sensor` and
/// `authored_chain_sensor` so paused and draft pipelines are excluded live
/// without per-pipeline sensor toggling.
///
/// # Errors
///
/// `403` for anyone other than a service identity or a Platform Admin; `503`
/// when no `PostgreSQL` pool is configured; `500` on a database failure.
pub async fn runnable_triggers(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    if !matches!(principal.id, PrincipalId::Service(_))
        && !crate::routes::catalog::is_unrestricted(&principal)
    {
        return Err(ApiError::PermissionDenied(
            "only the orchestrator's service identity reads every tenant's pipeline triggers"
                .to_owned(),
        )
        .into());
    }
    let pool = crate::routes::pipelines::pool(&state)?;
    let triggers = pipelines::list_runnable_pipeline_triggers(pool).await?;
    Ok(ApiJson(json!({
        "pipelines": triggers,
    })))
}

/// Maximum number of per-pipeline trigger checks accepted in one batch POST.
const MAX_TRIGGER_CHECK_BATCH: usize = 5_000;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum CheckedAtWire {
    UnixSeconds(f64),
    Rfc3339(String),
}

impl CheckedAtWire {
    fn into_offset_date_time(self) -> Result<time::OffsetDateTime, ApiError> {
        match self {
            Self::UnixSeconds(secs) => {
                if !secs.is_finite() {
                    return Err(ApiError::BadRequest(
                        "checkedAt must be a finite Unix timestamp or RFC 3339 string".to_owned(),
                    ));
                }
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "validated finite Unix seconds converted to integer nanoseconds for OffsetDateTime"
                )]
                let nanos = (secs * 1_000_000_000.0) as i128;
                time::OffsetDateTime::from_unix_timestamp_nanos(nanos).map_err(|_| {
                    ApiError::BadRequest("checkedAt timestamp is out of supported range".to_owned())
                })
            }
            Self::Rfc3339(raw) => {
                time::OffsetDateTime::parse(&raw, &time::format_description::well_known::Rfc3339)
                    .map_err(|_| {
                        ApiError::BadRequest(
                            "checkedAt must be a valid Unix timestamp or RFC 3339 string"
                                .to_owned(),
                        )
                    })
            }
        }
    }
}

/// One per-pipeline tick summary posted to `POST
/// /api/pipelines/runnable/trigger-checks` (`BLD-24` D4b).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TriggerCheckItem {
    /// Authored pipeline id (`pl-...`).
    pub pipeline_id: String,
    /// `"dependency"` or `"chain"`.
    pub sensor_kind: String,
    /// `"SKIPPED"`, `"SUCCESS"`, `"FAILURE"`, or `"STARTED"`.
    pub status: String,
    /// Unix timestamp (seconds) or RFC 3339 timestamp when the tick ran.
    pub checked_at: CheckedAtWire,
    /// Launched run id, when `status` is `"SUCCESS"`.
    #[serde(default)]
    pub run_id: Option<String>,
    /// Skip explanation, when `status` is `"SKIPPED"`.
    #[serde(default)]
    pub skip_reason: Option<String>,
}

/// Batch body accepted by `POST /api/pipelines/runnable/trigger-checks`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordTriggerChecksBody {
    /// Per-pipeline tick summaries to persist.
    pub checks: Vec<TriggerCheckItem>,
}

/// `POST /api/pipelines/runnable/trigger-checks` — persist a batch of
/// per-pipeline trigger tick outcomes from `authored_dependency_sensor` or
/// `authored_chain_sensor` (`BLD-24` D4b, `LH-EXTRA-16`).
///
/// Orchestrator-only, matching [`lag_checks`]: `POLICY_TABLE` enforces the
/// `pipeline:read` floor, and this handler refuses anyone who is neither a
/// service identity nor a Platform Admin (`403`).
///
/// # Errors
///
/// `403` for a non-orchestrator human caller; `400` on invalid JSON, invalid
/// `sensorKind`/`status`/`checkedAt`, or oversized batch; `503` when no
/// `PostgreSQL` pool is configured; `500` on a database failure.
pub async fn record_trigger_checks(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    if !matches!(principal.id, PrincipalId::Service(_))
        && !crate::routes::catalog::is_unrestricted(&principal)
    {
        return Err(ApiError::PermissionDenied(
            "only the orchestrator's service identity records pipeline trigger checks".to_owned(),
        )
        .into());
    }
    let payload: RecordTriggerChecksBody = serde_json::from_slice(&body)
        .map_err(|_| ApiError::BadRequest("invalid trigger-checks payload".to_owned()))?;
    if payload.checks.len() > MAX_TRIGGER_CHECK_BATCH {
        return Err(ApiError::BadRequest(format!(
            "trigger-checks batch exceeds limit of {MAX_TRIGGER_CHECK_BATCH} items"
        ))
        .into());
    }
    let mut rows = Vec::with_capacity(payload.checks.len());
    for item in payload.checks {
        if item.pipeline_id.trim().is_empty() {
            return Err(ApiError::BadRequest("pipelineId must not be empty".to_owned()).into());
        }
        if !matches!(item.sensor_kind.as_str(), "dependency" | "chain") {
            return Err(ApiError::BadRequest(
                "sensorKind must be 'dependency' or 'chain'".to_owned(),
            )
            .into());
        }
        if !matches!(
            item.status.as_str(),
            "SKIPPED" | "SUCCESS" | "FAILURE" | "STARTED"
        ) {
            return Err(ApiError::BadRequest(
                "status must be one of SKIPPED, SUCCESS, FAILURE, STARTED".to_owned(),
            )
            .into());
        }
        let checked_at = item.checked_at.into_offset_date_time()?;
        rows.push(pipelines::NewPipelineTriggerCheck {
            pipeline_id: item.pipeline_id,
            sensor_kind: item.sensor_kind,
            status: item.status,
            checked_at,
            run_id: item.run_id,
            skip_reason: item.skip_reason,
        });
    }
    let pool = crate::routes::pipelines::pool(&state)?;
    let recorded = pipelines::record_pipeline_trigger_checks(pool, &rows).await?;
    Ok(ApiJson(json!({
        "recorded": recorded,
    })))
}

/// `POST /api/pipelines/runnable/{id}/lag-check` — one target-lag check
/// for one authored pipeline (plan D5). The orchestrator's `lag` sensor
/// calls it every [`crate::pipeline_lag::CHECK_INTERVAL_SECONDS`] seconds
/// and launches the job the answer names.
///
/// Orchestrator-only, exactly like [`runnable`]: the `pipeline:read` row in
/// `POLICY_TABLE` is a floor, and this handler refuses anyone but a
/// service identity or a Platform Admin. A `pipeline:write` user is not the
/// orchestrator.
///
/// The gate runs first, so a human caller is told "you are not the
/// orchestrator" (403) whatever id it asked for — which is plan D5's
/// "another tenant's id and an unknown id are the same answer" in its
/// strongest form: for every non-admitted caller the answer is identical,
/// so this route cannot be used to learn whether an id exists. Only after
/// it, and only for the one admitted non-service caller shape (a Platform
/// Admin acting inside one tenant), does the per-id scope check run: an
/// orchestrator is cross-tenant by design — it runs every tenant's
/// pipelines, the whole point of `runnable` — so the scope check must not
/// be applied to it.
///
/// # Errors
///
/// 403 for a caller that is neither the orchestrator nor a Platform Admin;
/// 404 for an unknown id, a `Dagster`-native job name, or an id outside the
/// caller's tenant; 503 when no Postgres is configured; 500 on a store
/// failure; 503 when the orchestrator could not be asked about an
/// outstanding run (the sensor skips that tick and asks again).
#[allow(
    clippy::too_many_lines,
    reason = "orchestrates lag-check permissions, inputs resolution, state preservation, and alert evaluation"
)]
pub async fn lag_check(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    if !matches!(principal.id, PrincipalId::Service(_))
        && !crate::routes::catalog::is_unrestricted(&principal)
    {
        return Err(ApiError::PermissionDenied(
            "only the orchestrator's service identity checks a pipeline's target lag".to_owned(),
        )
        .into());
    }
    let pool = crate::routes::pipelines::pool(&state)?;
    if !matches!(principal.id, PrincipalId::Service(_)) {
        in_scope(Some(pool), &principal, &headers, &id).await?;
    }
    authored_only(&id)?;
    let Some(pipeline) = pipelines::get_pipeline(pool, &id).await? else {
        return Err(ApiError::NotFound(format!("Pipeline {id} not found")).into());
    };
    // BLD-2 review R2 SHOULD-FIX 2: guard: pipeline has no target lag configured
    let (target_seconds, downstream) = crate::pipeline_lag::target_of(&pipeline);
    if target_seconds.is_none() && !downstream {
        return Ok(ApiJson(serde_json::json!({
            "decision": "wait",
            "runKey": serde_json::Value::Null,
            "jobName": crate::routes::authored_pipelines::job_name(&pipeline.id),
            "status": "not_measured",
            "lagSeconds": serde_json::Value::Null,
            "targetSeconds": serde_json::Value::Null,
            "behindStreak": 0,
            "reason": "pipeline has no target lag configured",
        })));
    }

    let Some(inputs) = crate::pipeline_lag::inputs_of(pool, &pipeline).await? else {
        // BLD-2 review R2 SHOULD-FIX 2: unparseable source preserves existing row and propagates errors
        let now = time::OffsetDateTime::now_utc();
        let existing = pipelines::get_lag_state(pool, &pipeline.id).await?;
        // BLD-2 review R3 SHOULD-FIX 6: the shared builder, not a hand-built copy.
        let p_update = crate::pipeline_lag::make_lag_update(
            &pipeline,
            &crate::pipeline_lag::CheckState::from_stored(existing.as_ref()),
            now,
            "not_measured",
            0,
        );
        // BLD-2 review R2 SHOULD-FIX 2: do not let _ = a database error; propagate it
        pipelines::upsert_lag_state(pool, &p_update).await?;
        return Ok(ApiJson(serde_json::json!({
            "decision": "wait",
            "runKey": serde_json::Value::Null,
            "jobName": crate::routes::authored_pipelines::job_name(&pipeline.id),
            "status": "not_measured",
            "lagSeconds": serde_json::Value::Null,
            "targetSeconds": serde_json::Value::Null,
            "behindStreak": 0,
            "reason": "pipeline source is not a valid <zone>.<table> location",
        })));
    };
    let outcome = crate::pipeline_lag::run_lag_check(
        pool,
        &state.dagster,
        &crate::pipeline_lag::StateTokenReader { state: &state },
        &pipeline,
        &inputs,
        time::OffsetDateTime::now_utc(),
    )
    .await?;
    if crate::pipeline_lag::behind_alert_due(outcome.behind_streak) {
        maybe_fire_behind_target_alert(&state, &id, &outcome).await;
    }
    Ok(ApiJson(json!({
        "decision": match outcome.decision {
            crate::pipeline_lag::Decision::Run => "run",
            crate::pipeline_lag::Decision::Wait => "wait",
        },
        "runKey": outcome.run_key,
        "jobName": outcome.job_name,
        "status": outcome.status.as_str(),
        "lagSeconds": outcome.lag_seconds,
        "targetSeconds": outcome.target_seconds,
        "behindStreak": outcome.behind_streak,
        "reason": outcome.reason,
    })))
}

async fn maybe_fire_behind_target_alert(
    state: &AppState,
    pipeline_id: &str,
    outcome: &crate::pipeline_lag::LagCheckOutcome,
) {
    // Plan D9: the alert rides the check that completes the streak.
    // SEC-10: the sender checks every webhook target and never follows
    // a redirect, like every other rule evaluation in this crate.
    let http = state.webhook_sender();
    let email =
        lakehouse_notify::EmailSender::new(crate::runtime_settings::email(state).await.smtp());
    let silence_source: Option<Box<dyn lakehouse_alerts::SilenceSource>> =
        state.pg.as_deref().map(|pg| {
            Box::new(crate::routes::alerts::ApiSilenceSource { pg })
                as Box<dyn lakehouse_alerts::SilenceSource>
        });
    // SRC-71 / LH-SRC-7-09: the full address when the deployment has one.
    let console_base = crate::runtime_settings::console_base(state).await;
    // BLD-2 review R3 BLOCKER 1 / decision R14: pass check's reason to alert
    if let Err(err) = lakehouse_alerts::evaluate_pipeline_behind_target(
        &state.clickhouse,
        &http,
        &email,
        pipeline_id,
        outcome.lag_seconds,
        outcome.target_seconds,
        outcome.reason.as_deref(),
        silence_source.as_deref(),
        console_base.as_deref(),
    )
    .await
    {
        // Best-effort, and deliberately NOT turned into a 5xx: the
        // check's decision and its state row are already written, so a
        // refusal here would make the sensor repeat a check that has
        // run — the streak would advance twice for one tick. The gap
        // is logged rather than hidden, and the next streak fires
        // again from zero.
        tracing::warn!(%err, pipeline_id = %pipeline_id, "target lag: the behind-target alert rules could not be evaluated");
    }
}

/// `POST /api/pipelines/runnable/lag-checks` — consolidated batch target-lag
/// check for every active (`status = 'ready'`, numeric `target_lag`) authored
/// pipeline (`BLD-24` D4a, `LH-BLD-1-12` & `LH-EXTRA-16`).
///
/// Called once every [`crate::pipeline_lag::CHECK_INTERVAL_SECONDS`] seconds
/// by the single consolidated `authored_lag_sensor` instead of `N` serial
/// per-pipeline `_lag` sensors. Evaluates pipelines oldest-checked first
/// (`last_check_at ASC NULLS FIRST`) with bounded concurrency strictly below
/// the `PostgreSQL` pool size and a per-call wall-clock time budget, records
/// the cycle outcome in `pipeline_lag_check_cycle` for `/api/health`, and
/// returns the launch decisions (`jobName`, `pipelineId`, `runKey`, `tags`).
///
/// Orchestrator-only, matching [`runnable`] and [`lag_check`]: `POLICY_TABLE`
/// enforces the `pipeline:read` floor, and this handler refuses anyone who is
/// neither a service identity nor a Platform Admin (`403`).
///
/// # Errors
///
/// `403` for a caller that is neither the orchestrator's service identity nor
/// a Platform Admin; `503` when no `PostgreSQL` pool is configured; `500` on
/// a database failure reading active lag pipelines or recording the cycle row.
pub async fn lag_checks(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    if !matches!(principal.id, PrincipalId::Service(_))
        && !crate::routes::catalog::is_unrestricted(&principal)
    {
        return Err(ApiError::PermissionDenied(
            "only the orchestrator's service identity runs batch target-lag checks".to_owned(),
        )
        .into());
    }
    let pool = crate::routes::pipelines::pool(&state)?;
    let batch = crate::pipeline_lag::run_batch(
        pool,
        &state.dagster,
        &crate::pipeline_lag::StateTokenReader { state: &state },
        time::OffsetDateTime::now_utc(),
    )
    .await?;
    // BLD-24 D4a Opus R1 S4: run behind-target alert evaluation in a detached
    // background task after the batch completes so slow ClickHouse queries or
    // webhook deliveries never push `POST /api/pipelines/runnable/lag-checks`
    // past the consolidated sensor's 25 s HTTP timeout.
    if !batch.alert_candidates.is_empty() {
        let alert_state = state.clone();
        let candidates = batch.alert_candidates;
        tokio::spawn(async move {
            for (pipeline_id, outcome) in candidates {
                maybe_fire_behind_target_alert(&alert_state, &pipeline_id, &outcome).await;
            }
        });
    }
    Ok(ApiJson(json!({
        "checked": batch.checked,
        "waiting": batch.waiting,
        "errors": batch.errors,
        "budgetExhausted": batch.budget_exhausted,
        "decisions": batch.decisions,
    })))
}

fn deserialize_required_target_lag<'de, D>(
    deserializer: D,
) -> Result<Option<pipelines::TargetLag>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<pipelines::TargetLag>::deserialize(deserializer)
}

/// Body accepted by `PUT /api/pipelines/{id}/target-lag`.
///
/// `BLD-25` (QA `LH-BLD-1-12`): unknown keys (e.g. a misspelled
/// `{"lagSeconds": 60}`) and an empty object `{}` are refused with `400`
/// rather than silently clearing the stored target lag. Clearing the lag
/// still works explicitly with `{"targetLag": null}`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetTargetLagBody {
    #[serde(deserialize_with = "deserialize_required_target_lag")]
    pub target_lag: Option<pipelines::TargetLag>,
}

// BLD-2 review R3 BLOCKER 3: 1 minute floor citing R8 logs and R6/R6a history
/// The smallest target lag a pipeline may be given, in whole minutes.
///
/// BLD-2 review round 1 R6b / round 2 R8, plan D11: the spec's floor is 1 minute (60 seconds).
/// Under R6b it was temporarily set to 2 minutes, but with R6a (request-to-land budget),
/// the R8 gate measurements on the compose stack (`bld2-gate-r8-1min.log` and
/// `bld2-gate-r8-final.log`) confirmed that 1 minute passes all 5 samples (worst 32.70 s).
/// It is a measured floor, not a preference: change it only with a new measurement
/// behind it, and change `0084_pipeline_target_lag.sql`'s CHECK in the same PR
/// so the route and the column cannot disagree.
pub const MIN_TARGET_LAG_MINUTES: i32 = 1;

/// The largest target lag a pipeline may be given: 7 days, Snowflake's.
pub const MAX_TARGET_LAG_MINUTES: i32 = 10_080;

/// Validates an optional `target_lag` value. Minutes must be between
/// [`MIN_TARGET_LAG_MINUTES`] and [`MAX_TARGET_LAG_MINUTES`] (1 minute to
/// 7 days; the top of the range is Snowflake's, the bottom is the measured
/// floor — plan D11).
///
/// # Errors
///
/// Returns 400 if minutes is outside
/// `MIN_TARGET_LAG_MINUTES..=MAX_TARGET_LAG_MINUTES`.
pub fn validate_target_lag(lag: Option<pipelines::TargetLag>) -> Result<(), ApiError> {
    if let Some(pipelines::TargetLag::Lag { minutes }) = lag
        && !(MIN_TARGET_LAG_MINUTES..=MAX_TARGET_LAG_MINUTES).contains(&minutes)
    {
        return Err(ApiError::BadRequest(format!(
            "targetLag minutes must be between {MIN_TARGET_LAG_MINUTES} and {MAX_TARGET_LAG_MINUTES} (1 minute to 7 days)"
        )));
    }
    Ok(())
}

/// Core logic for setting target lag on an authored pipeline (shared between
/// `PUT /api/pipelines/{id}/target-lag` and the assistant's `set_pipeline_target_lag` tool).
///
/// # Errors
///
/// Returns 404 if the pipeline does not exist; 400 on cycle or invalid lag; 503 if store is down.
// BLD-2 review R2 BLOCKER 1: pass caller headers so X-Tenant is preserved
pub async fn apply_set_target_lag(
    state: &AppState,
    principal: &Principal,
    headers: &HeaderMap,
    pipeline_id: &str,
    target_lag: Option<pipelines::TargetLag>,
) -> ApiResult<pipelines::Pipeline> {
    // BLD-2 review R1 BLOCKER 1: authored_only and in_scope checks inside apply_set_target_lag
    // BLD-2 review R2 BLOCKER 1: in_scope uses passed caller headers
    authored_only(pipeline_id)?;
    in_scope(state.pg.as_deref(), principal, headers, pipeline_id).await?;
    validate_target_lag(target_lag)?;
    let pool = crate::routes::pipelines::pool(state)?;
    let updated = pipelines::set_target_lag(pool, pipeline_id, target_lag)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Pipeline {pipeline_id} not found")))?;
    // BLD-37: a new/changed lag starts from the inputs' current content, so
    // unchanged inputs read `met` with no run; a later change still runs.
    crate::pipeline_lag::seed_baseline_best_effort(state, pool, &updated).await;
    // BLD-2 review R1 SHOULD-FIX 13: audit action name pipeline.target_lag.set
    record_pipeline_audit(
        state,
        principal,
        "pipeline.target_lag.set",
        pipeline_id,
        serde_json::to_value(target_lag).unwrap_or(Value::Null),
    )
    .await;
    Ok(updated)
}

/// `PUT /api/pipelines/{id}/target-lag` — set or clear an authored pipeline's
/// target lag.
///
/// # Errors
///
/// Returns 404 for an unknown or non-authored id or an id outside the caller's tenant;
/// 400 for minutes outside `1..=10080` or if the lag would create a cycle;
/// 503 if the store is unavailable.
pub async fn set_target_lag(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    authored_only(&id)?;
    in_scope(state.pg.as_deref(), &principal, &headers, &id).await?;
    let body: SetTargetLagBody = crate::routes::pipelines::parse_body(&body)?;
    let updated = apply_set_target_lag(&state, &principal, &headers, &id, body.target_lag).await?;
    state.orchestrator_reloader.request_reload();
    Ok(ApiJson(with_orchestrator(&updated, false)))
}

/// The refusal D2 fixes for every pipeline that has no usable author, in
/// both its cases (no `run_as` at all; an author who is deactivated). One
/// constant for both, because the fix is the same and an operator reading
/// a run log should not have to tell which case it was: someone has to
/// assign an author before this pipeline can read anything.
pub const NO_AUTHOR_REASON: &str =
    "this pipeline has no author to read as; an administrator must assign one";

/// `SEC-50` R3: the refusal for a pipeline that belongs to no tenant.
///
/// Its own sentence, not the gate's: the gate's table sentence would
/// blame a table for a pipeline that was never assigned a tenant, and it
/// would say nothing about the one thing that can be fixed. A 409 is
/// final for the orchestrator, so the operator is told the refusal is
/// final and what to do about it.
pub const NO_TENANT_REASON: &str = "This pipeline belongs to no tenant. An administrator assigns one with PUT /api/pipelines/{id}/tenant.";

/// BLD-17 S1-T7 (security rule 2) + BLD-1 part 1 / D8: the caller narrowing
/// and author resolution `compile_pipeline` and the publish check share —
/// moved into one helper so the two doors cannot admit different callers
/// (rule 4).
///
/// Only the orchestrator's service identity or a Platform Admin reaches
/// either route (`pipeline:read` alone is not enough: the answers reveal how a
/// governed table rewrites and whether a pipeline's rules pass). The pipeline
/// must then have an author to read as (D2, fail closed) and, unless that
/// author is unrestricted, a tenant (SEC-50 R3).
///
/// # Errors
///
/// `403` for a caller who is neither a service identity nor an admin, `404`
/// for an unknown pipeline, `409` for no usable author or no tenant.
pub(crate) async fn runnable_pipeline_as_author(
    state: &AppState,
    principal: &Principal,
    id: &str,
) -> Result<(pipelines::Pipeline, Principal), ApiError> {
    if !matches!(principal.id, PrincipalId::Service(_))
        && !crate::routes::catalog::is_unrestricted(principal)
    {
        return Err(ApiError::PermissionDenied(
            "only the orchestrator's service identity compiles or checks a pipeline's queries"
                .to_owned(),
        ));
    }
    let pool = crate::routes::pipelines::pool(state)?;
    let pipeline = pipelines::get_pipeline(pool, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Pipeline {id} not found")))?;
    // D2, fail closed: no author, or an author who cannot log in any more.
    // Both refuse rather than run the query unrewritten, and neither is
    // retryable from the orchestrator's side -- what changes the answer is an
    // administrator assigning an author, not another attempt.
    //
    // BLD-1 part 1 / D9: this is the same resolution the save path runs
    // (`pipeline_actor`), so "who reads" has one implementation.
    let PipelineActor::Author(author) = pipeline_actor(pool, pipeline.run_as).await? else {
        return Err(ApiError::Conflict(NO_AUTHOR_REASON.to_owned()));
    };
    // SEC-50 R3: a pipeline in NO tenant is refused with its own sentence
    // before the gate, because the gate's table sentence would blame a table
    // for a pipeline that was never assigned a tenant. An unrestricted author
    // is exempt (R1), which keeps the G7 harness's admin pipelines runnable.
    if pipeline.tenant_id.is_none() && !crate::routes::catalog::is_unrestricted(&author) {
        return Err(ApiError::Conflict(NO_TENANT_REASON.to_owned()));
    }
    Ok((pipeline, *author))
}

/// `SEC-50` R2: a tenant-gate refusal on this route answers **422**, not
/// 404.
///
/// The sentence is the gate's own — the same fixed sentence the gate
/// would have answered, so nothing new is written here and nothing about
/// another tenant's data is added — and the STATUS is the only thing that
/// changes.
///
/// Why the status changes here and nowhere else: `SEC-20` answers 404 for
/// a table a caller may not read because a 403 would confirm the table
/// exists, and because Query Studio's *Run all* reads a 404 as "this
/// table is missing" rather than "you may not read it". Neither reason
/// applies to a route only the orchestrator calls: there is no person to
/// confuse and no oracle to leak. What does apply is the orchestrator's
/// own contract — it treats only 409 and 422 as final
/// (`dagster/dispar_orchestrate/authored_factory.py`'s
/// `_ENFORCE_REFUSAL_STATUSES`) and retries a 404 as a transient failure,
/// which would show the operator a generic `HTTPError` for a refusal that
/// no retry can repair.
///
/// An upstream failure keeps its own status: a database that cannot be
/// read is not a refusal, it is an outage, and it must stay retryable.
///
/// BLD-1 part 1 / D16: the pipeline preview answers the gate's refusals this
/// same way (its contract is a 422 for "refused by the gate"), and the console
/// must not have to read two statuses for one class of refusal.
pub(crate) fn gate_refusal_as_unprocessable(err: ApiError) -> ApiError {
    match err {
        // The gate's own refusals, every one of them a fixed sentence
        // written in this repository: a table out of reach, a tenant the
        // author may not act as, a listing the actor may not list.
        ApiError::NotFound(message) | ApiError::Unprocessable(message) => {
            ApiError::Unprocessable(message)
        }
        // Everything else — an unreachable database, an unreadable count —
        // travels as it is.
        other => other,
    }
}

/// `POST /api/pipelines/runnable/{id}/compile` — the one statement the
/// orchestrator runs for this pipeline, compiled from its stored definition
/// and rewritten as its author (BLD-1 part 1 / D4, D8).
///
/// # Why the API compiles and rewrites, and not the orchestrator
///
/// The compiler ([`crate::pipeline_compile`]) and the masking and row-filter
/// rewrite ([`crate::policy_engine::rewrite_sql_for_roles`], the same function
/// Query Studio, dashboards, embeds, alerts and the Gold export go through)
/// must answer identically at save time (D9), at preview time (S2) and at run
/// time (D8). A second implementation inside the `Dagster` code location would
/// be a second answer to the same question, free to drift, and would have to
/// be given the run token's own privileges to read the policies at all. So
/// the orchestrator asks, and runs what comes back — it no longer sends SQL.
///
/// The principal is the pipeline's AUTHOR (`pipeline_definition.run_as`),
/// resolved through the same `load_principal_for_user` a session principal is
/// built from, so a pipeline's reads are governed by the author's real roles
/// and tenant list, live, not by a copy taken when the pipeline was created.
///
/// # Which tenant the statement acts as (`SEC-50`)
///
/// The pipeline's OWN tenant (`pipeline_definition.tenant_id`), not the
/// caller's: the caller is the orchestrator, which has no tenant of its own. A
/// pipeline with no tenant at all reaches nothing, unless its author holds the
/// unrestricted (`*:*`) grant, which is `SEC-20`'s own rule (R1).
///
/// # Who may call it
///
/// A service identity or a Platform Admin, nobody else: anyone else could ask
/// the API to reveal how any tenant's governed table rewrites, for any
/// pipeline, without holding that pipeline's tenant.
///
/// # Errors
///
/// 403 for anyone but a service identity or a Platform Admin; 404 for an
/// unknown pipeline id; 409 with [`NO_AUTHOR_REASON`] when the pipeline has no
/// author or its author is deactivated, and with [`NO_TENANT_REASON`] when the
/// pipeline belongs to no tenant and its author is not unrestricted (SEC-50
/// R3); 422 with a fixed sentence naming the input or step at fault when the
/// stored definition no longer compiles (D7), with the tenant gate's fixed
/// sentence, or with
/// [`crate::policy_engine::enforcement_error_message`] when the rewrite is
/// refused; 503 if no pool is configured or Postgres is unreachable; 500 on
/// any other database failure. No error body ever carries the parser's, the
/// rewriter's, `ClickHouse`'s or the database driver's text (AGENTS.md rule
/// 4).
pub async fn compile_pipeline(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    let (pipeline, author) = runnable_pipeline_as_author(&state, &principal, &id).await?;
    let pool = crate::routes::pipelines::pool(&state)?;
    let definition = pipelines::get_definition(pool, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Pipeline {id} not found")))?;
    // D4: the stored definition becomes one statement. A definition stored
    // before the compiler existed (or edited around it) is refused here with
    // the item at fault named, never with a parser's text (D7).
    let compiled = crate::pipeline_compile::validate_and_compile(
        &definition.inputs,
        &definition.steps,
        None,
        catalog_db(&state),
    )
    .map_err(|err| ApiError::Unprocessable(definition_message(&err)))?;
    // SEC-50: the tenant gate runs BEFORE the policy rewrite, so a statement
    // that reads a table the pipeline's own tenant may not read is refused
    // before the policy's own prefetch asks the engine about that table.
    //
    // R2: a gate refusal here answers 422, not 404 — see
    // `gate_refusal_as_unprocessable`. GOV-7 D5: a table the author's roles do
    // not include answers the tenant gate's own 404, as it does for
    // every other surface.
    let rewritten = check_and_rewrite(&state, &author, pipeline.tenant_id, &compiled)
        .await
        .map_err(|refusal| match refusal {
            EnforcementRefusal::Gate(err) => gate_refusal_as_unprocessable(err),
            EnforcementRefusal::Rewrite(err) => {
                crate::routes::support::enforcement_refusal(&compiled, &err)
            }
        })?;
    // DATA-13 (F2): the API sees the run's real SELECT only here. Keep the
    // COMPILED SQL (not `rewritten`: masking wraps the source in subqueries,
    // which would make every column partial); the mapping is written when the
    // run is reported successful.
    //
    // DATA-57 review R5: #619 is merged, so its form steps are present now.
    // DATA-57 D9: every compiled statement is noted. The mapper reads a
    // `WITH`, so SQL steps, several inputs, several steps and join, aggregate
    // and filter steps all yield mappings; anything it cannot prove is stored
    // as a partial row with its reason, never a guessed edge.
    super::lineage::columns::note_pipeline_sql(pool, &id, &compiled).await;
    // BLD-17 D4/P5: each published step is the pipeline up to that step, put
    // through the same gate and rewrite as the output — the text the
    // orchestrator runs for that table. A refusal of any of them refuses the
    // whole compile, naming the entry. Published statements are deliberately
    // NOT noted for column lineage (P8): a published table's columns are a
    // follow-up to `DATA-57`.
    let published_statements = crate::pipeline_compile::compile_published(
        &definition.inputs,
        &definition.steps,
        &definition.published,
        catalog_db(&state),
    )
    .map_err(|err| ApiError::Unprocessable(definition_message(&err)))?;
    let mut published = Vec::with_capacity(published_statements.len());
    for (index, statement) in published_statements.iter().enumerate() {
        let rewritten_published = check_and_rewrite(&state, &author, pipeline.tenant_id, statement)
            .await
            .map_err(|refusal| published_refusal(index, statement, refusal))?;
        let entry = &definition.published[index];
        published.push(json!({
            "step": entry.step,
            "zone": entry.zone,
            "table": entry.table,
            "sql": rewritten_published,
            // D4: whether any input THIS statement reads is Bronze. The
            // compiler emits every input into every statement's `WITH`, so
            // today this is the output's answer; computing it from the
            // statement's own inputs keeps the field honest if the compiler
            // ever prunes them.
            "readsIceberg": statement_reads_bronze(&definition.inputs, statement),
        }));
    }
    Ok(ApiJson(json!({
        "sql": rewritten,
        // D8: whether any input is Bronze decides `allow_database_iceberg` on
        // the statements the orchestrator runs.
        "readsIceberg": definition.inputs.iter().any(|input| input.zone == "bronze"),
        // BLD-17 D4: one entry per published step, in the stored order.
        "published": published,
        "onColumnChange": definition.on_column_change,
        // BLD-12 & BLD-22 review fix (SHOULD-FIX S1): the live materialization
        // config travels with the compiled SQL alongside `target`, so an
        // orchestrator running from a cached catalog applies live merge and
        // partition rules rather than stale rules captured at load time.
        "kind": pipeline.kind,
        "incrementalColumn": definition.incremental_column,
        "incrementalStrategy": definition.incremental_strategy,
        "partitionGranularity": definition.partition_granularity,
        "lookbackHours": definition.lookback_hours,
        // BLD-22 / LH-EXTRA-16: live target travels with the compiled SQL so
        // the orchestrator never writes new SQL into a stale target captured
        // at code-location load time (e.g. from a last-known-good cached catalog).
        "target": {
            "zone": definition.target_zone,
            "table": definition.target_table,
        },
    })))
}

/// BLD-17 D4: whether the `ClickHouse` statement reads a Bronze input —
/// decided from the statement's own text, so a published statement that does
/// not carry a Bronze input's CTE answers `false` while the output's answer is
/// `true`.
fn statement_reads_bronze(
    inputs: &[lakehouse_store::pipelines::PipelineInput],
    statement: &str,
) -> bool {
    inputs.iter().any(|input| {
        input.zone == "bronze" && statement.contains(&format!("`{}` AS (", input.name))
    })
}

/// BLD-17 D4: a gate or rewrite refusal for `published[i]`, named at the
/// entry and otherwise answered exactly as the output's is (`gate_refusal_as_unprocessable`
/// for the gate, `enforcement_refusal` for the rewrite).
fn published_refusal(index: usize, statement: &str, refusal: EnforcementRefusal) -> ApiError {
    let err = match refusal {
        EnforcementRefusal::Gate(err) => gate_refusal_as_unprocessable(err),
        EnforcementRefusal::Rewrite(err) => {
            crate::routes::support::enforcement_refusal(statement, &err)
        }
    };
    match err {
        ApiError::Unprocessable(message) => {
            ApiError::Unprocessable(format!("published[{index}]: {message}"))
        }
        other => other,
    }
}

/// `PUT /api/pipelines/{id}` body: an authored pipeline's editable fields.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateBody {
    kind: String,
    /// BLD-1 part 1 / D3: the legacy form's first field; absent when the body
    /// sent `inputs` and `steps`.
    #[serde(default)]
    source_zone: Option<String>,
    /// See [`Self::source_zone`].
    #[serde(default)]
    source_table: Option<String>,
    #[serde(default)]
    incremental_column: Option<String>,
    /// BLD-12: the materialization fields, validated together with `kind`
    /// by [`validate_materialization`] before any store write.
    #[serde(default)]
    incremental_strategy: Option<String>,
    #[serde(default)]
    partition_granularity: Option<String>,
    #[serde(default)]
    lookback_hours: Option<i32>,
    /// The legacy form's transforms (absent is the same as empty).
    #[serde(default)]
    transforms: Option<Vec<String>>,
    /// BLD-1 part 1 / D1: the definition's inputs, the new form.
    #[serde(default)]
    inputs: Option<Vec<lakehouse_store::pipelines::PipelineInput>>,
    /// BLD-1 part 1 / D1: the definition's steps, the new form.
    #[serde(default)]
    steps: Option<Vec<lakehouse_store::pipelines::PipelineStep>>,
    /// BLD-17 D2/D3: the steps this save publishes as their own tables.
    /// Absent keeps the stored list (a console or script that does not know
    /// the field cannot unpublish a step by saving); the stored list is
    /// still checked against this save's steps, so a rename or a removal is
    /// refused at `published[i].step` rather than left dangling.
    #[serde(default)]
    published: Option<Vec<lakehouse_store::pipelines::PublishedStep>>,
    /// BLD-17 P9/D3: `fail`, `add` or `replace`. Absent keeps the stored
    /// choice; an unknown spelling is a 400 with D6's sentence.
    #[serde(default)]
    on_column_change: Option<String>,
    #[serde(default)]
    fbic_enabled: bool,
    target_zone: String,
    target_table: String,
    schedule: String,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    description: Option<String>,
    /// Plan 1c: per-pipeline retry cap (`max_retries`, migration 0051).
    /// Validated here against `0..=5` — the same range the column CHECK
    /// and `dagster.RetryPolicy.max_retries` accept — so the client
    /// receives a 400 with the field name rather than a 500 from the
    /// database constraint. `None` leaves the stored value alone
    /// (`UpdatePipelineInput::max_retries` is "unchanged", matching
    /// `owner`/`description`/`incremental_column`'s "absent means
    /// leave it alone" convention).
    #[serde(default)]
    max_retries: Option<i16>,
    /// Upstream pipeline ids (authored `pl-…` or Dagster job names). R3
    /// plan 2a, migration `0052`. PR #57 review F1.8: `None` keeps the
    /// stored chain (a console save that does not touch `dependsOn`
    /// used to write `[]` and erase every author-wired upstream).
    /// `Some(vec)` replaces it; an explicit empty `Some(vec![])` clears
    /// it. The route validates every id and the resulting graph BEFORE
    /// calling the store (see [`validate_depends_on`]); an invalid
    /// list is refused with 400 and writes nothing.
    #[serde(default)]
    depends_on: Option<Vec<String>>,
    /// The pipeline's connector (`BLD-9` / decision 7). Three states, and
    /// all three are meaningful: absent keeps the stored connector (a
    /// save that does not mention it), JSON `null` clears it, and a
    /// non-empty string sets or replaces it. An empty string is treated as
    /// `null` — a form that submits an empty picker means "no connector".
    ///
    /// The field is [`ConnectorChange`], not an `Option<Option<String>>`:
    /// serde cannot tell "absent" from "null" with the latter without a
    /// custom helper, and `clippy::option_option` refuses that shape
    /// (`PR #247 CI`). `#[serde(default)]` is what makes "absent" mean
    /// [`ConnectorChange::Keep`].
    #[serde(default)]
    connector_id: ConnectorChange,
}

fn authored_only(id: &str) -> Result<(), ApiRejection> {
    if id.starts_with("pl-") {
        Ok(())
    } else {
        // A Dagster job is defined in code; it is edited there, not here.
        Err(ApiError::NotFound(format!("Pipeline {id} not found")).into())
    }
}

/// The body every authored write returns: the pipeline, plus whether the
/// orchestrator picked the change up.
pub(crate) fn with_orchestrator(pipeline: &pipelines::Pipeline, reloaded: bool) -> Value {
    let mut body = serde_json::to_value(pipeline).unwrap_or_else(|_| json!({}));
    if let Value::Object(obj) = &mut body {
        obj.insert("orchestratorReloaded".to_owned(), json!(reloaded));
    }
    body
}

/// `PUT /api/pipelines/{id}` — replace an authored pipeline's definition.
/// Transforms go through the same grammar as `POST /api/pipelines`.
///
/// # Errors
///
/// 404 for an unknown or non-authored id; 400 for a malformed body or a
/// transform outside the grammar; 503/500 from the store.
pub async fn update(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;

    authored_only(&id)?;
    // F2.1 (PR #59 review): tenant scope check after the `pl-` prefix
    // check. The route mutates the row AND reloads the orchestrator
    // — both leak out of scope (the row's existing payload, and the
    // fact that the orchestrator rebuilds a job) without it.
    crate::routes::authored_pipelines::in_scope(state.pg.as_deref(), &principal, &headers, &id)
        .await?;
    let mut body: UpdateBody = crate::routes::pipelines::parse_body(&body)?;
    // BLD-19: a legacy `gold` target is stored (and compiled) as `serving`
    // instead of making the orchestrator create an orphan `gold` database.
    // Done before the Bronze refusal so the one zone that must stay refused
    // is the only one this helper leaves alone.
    body.target_zone = canonical_clickhouse_zone(&body.target_zone).to_owned();
    // BLD-3 / D4: a `bronze` target is refused with the same message
    // `create` and `restore_version` use, before the store is touched.
    //
    // Order against the tenant scope check is deliberate: this runs
    // AFTER `in_scope` (F2.1), so an out-of-scope id answers 404
    // whatever the body says — the existence answer never depends on
    // the caller's payload. The transform grammar, the `max_retries`
    // range and the `depends_on` walk are NOT repeated here: F2.8
    // (PR #59 review) moved them into the shared `validate_pipeline_input`
    // that this route and `restore_version` both call below.
    validate_target_zone(&body.target_zone)?;
    // BLD-21: the output table is held to the same name rule the compiler
    // applies to inputs and steps, here before any store or orchestrator
    // call. It sits beside the zone guard so all four save routes answer
    // the same bad name with the same sentence.
    validate_target_table(&body.target_table)?;
    // BLD-1 part 1 / D3: one function turns either body form into D1's shape.
    let mut form = definition_form(
        body.inputs.clone(),
        body.steps.clone(),
        body.source_zone.as_deref(),
        body.source_table.as_deref(),
        body.transforms.as_deref(),
    )?;
    let pool = crate::routes::pipelines::pool(&state)?;
    let stored = pipelines::get_definition(pool, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Pipeline {id} not found")))?;
    // BLD-1 part 1 review R1-B3 / D3a: today's form cannot hold a pipeline
    // with its own inputs and steps (see `legacy_form_over_stored`).
    if form.legacy_transforms.is_some() {
        form = legacy_form_over_stored(
            &form,
            &stored,
            body.source_zone.as_deref(),
            body.source_table.as_deref(),
        )?;
    }
    // The first input is the one the per-table upstreams and the connector
    // watch (D12).
    let first = first_input(&form)?;
    // DATA-19 / D2 + BLD-4 / D2: the same shape as the guard above, on the
    // upstream side. `None` here means the body omitted `dependsOn` and the
    // stored chain is kept, so there is nothing new to check. D12: the FIRST
    // input is the table one of those jobs loads.
    validate_per_table_upstream(&first.zone, body.depends_on.as_deref())?;
    let current = pipelines::get_pipeline(pool, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Pipeline {id} not found")))?;
    // BLD-9 / decision 7 + BLD-1 part 1 / D12: `connectorId` has three
    // states -- absent keeps the stored connector, `null` or an empty string
    // clears it, a value sets it in the pipeline's own tenant (the row
    // `in_scope` already vouched for). Whichever it is, a pipeline that ends
    // with a connector reads exactly one input, the Bronze table that
    // connector's ingest writes.
    let connector_change = body.connector_id.clone();
    check_connector_for_definition(
        pool,
        &connector_change,
        current.connector_id.as_deref(),
        current.tenant_id,
        &form.inputs,
    )
    .await?;
    // F2.8 (PR #59 review): the shared validator runs the transform grammar,
    // the `max_retries` range, and (when present) the dependency walk, scoped
    // to the caller's tenant so a cross-tenant `pl-` id reads as "unknown"
    // (F2.2). `None` skips the walk: the COALESCE write preserves the chain.
    let dagster_jobs = match state.dagster.list_jobs().await {
        Ok(jobs) => jobs,
        Err(err) => {
            tracing::warn!(%err, "update: dagster unreachable, depends_on accepts authored upstreams only");
            Vec::new()
        }
    };
    let scope = resolve_caller_scope(&principal, &headers)?;
    let others_rows = collect_authored_depends_on_with_tenants(pool, Some(&id)).await?;
    let others = in_scope_depends_on_rows(&others_rows, scope);
    validate_pipeline_input(
        &id,
        form.legacy_transforms.as_deref().unwrap_or(&[]),
        body.max_retries,
        body.depends_on.as_deref(),
        &others,
        &dagster_jobs,
    )?;
    // BLD-1 part 1 / D10 (`SEC-71`): an edit that changes what the pipeline
    // reads moves the author to the editor; one that changes neither the
    // inputs nor the steps leaves the author alone.
    let inputs_changed = stored.inputs != form.inputs || stored.steps != form.steps;
    let caller = caller_user_id(&principal);
    let new_run_as = author_after_edit(
        current.run_as,
        caller,
        crate::routes::catalog::is_unrestricted(&principal),
        inputs_changed,
    );
    // BLD-1 part 1 / D2–D6 and D9: compiled, gated and rewritten as the
    // person the pipeline will read as after this edit.
    let effective_author = effective_run_as(new_run_as, current.run_as);
    check_edited_definition(
        &state,
        current.tenant_id,
        effective_author,
        &form.inputs,
        &form.steps,
        &mut body,
        &stored.published,
    )
    .await?;
    let input = update_input_from_body(&form, &first, &body, connector_change, new_run_as)?;
    // BLD-30 F4 + PR #840 review 1 SHOULD-FIX 2: a draft may name a source
    // that has not materialized yet; the check returns at draft -> ready.
    let cursor = input.incremental_column.as_deref();
    validate_cursor_in_source(&state, cursor, &first, current.status == "draft").await?;
    let updated = pipelines::update_pipeline(pool, &id, &input, Some(principal.id.uuid()))
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Pipeline {id} not found")))?;
    // D10: the audit entry of an edit records the author it moved from and
    // to, because that is a change of who the output is written as.
    let audit_args = if matches!(new_run_as, lakehouse_store::pipelines::RunAsChange::Keep) {
        Value::Null
    } else {
        json!({
            "runAsBefore": current.run_as,
            "runAsAfter": updated.run_as,
        })
    };
    record_pipeline_audit(&state, &principal, "pipeline.update", &id, audit_args).await;
    // A draft has no job; only a runnable pipeline's job has to be rebuilt.
    if updated.status != "draft" {
        state.orchestrator_reloader.request_reload();
    }
    Ok(ApiJson(with_orchestrator(&updated, false)))
}

/// `DELETE /api/pipelines/{id}` — delete an authored pipeline. Its past
/// runs stay in the orchestrator's history; its job and schedule go away
/// on the reload that follows.
///
/// Refused with 400 when another authored pipeline lists `id` in its
/// `depends_on` — that downstream keeps the id in its graph, so
/// deleting the upstream would leave a dangling reference the validator
/// refuses the next time the downstream is edited, AND a sensor that
/// watches a job that no longer exists. Better to fail closed and let
/// the author remove the references first (final-review fix, "dangling
/// `depends_on` after upstream deletion"). The 400 names every
/// downstream id verbatim so the UI can highlight what to edit.
///
/// # Errors
///
/// 404 for an unknown or non-authored id; 400 when `id` is still
/// referenced as an upstream by another authored pipeline; 503/500
/// from the store.
pub async fn delete(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(err) = crate::routes::support::require_full_install(&state) {
        return crate::error::ApiRejection(err).into_response();
    }

    if let Err(rejection) = authored_only(&id) {
        return rejection.into_response();
    }
    // F2.1 (PR #59 review): tenant scope check before any store read.
    // The 400 refusal message in F2.2 names in-scope dependents only
    // and falls back to a count for out-of-scope ones — that fallback
    // needs `in_scope` to have run first.
    if let Err(rejection) =
        crate::routes::authored_pipelines::in_scope(state.pg.as_deref(), &principal, &headers, &id)
            .await
    {
        return ApiRejection(rejection.0).into_response();
    }
    let pool = match crate::routes::pipelines::pool(&state) {
        Ok(pool) => pool,
        Err(err) => return ApiRejection(err).into_response(),
    };
    // F2.2 (PR #59 review): the guard has to count cross-tenant
    // dependents (so a tenant-A delete of a pipeline that tenant B
    // depends on still refuses, otherwise a stale chain stays live
    // after the upstream is gone) but must NOT name them in the 400
    // message — naming the out-of-scope id leaks its existence.
    // Partition via [`referencing_downstreams_partition`] so the
    // message lists in-scope ids verbatim (the UI highlights them)
    // and folds out-of-scope ones into a single count.
    let others_rows = match collect_authored_depends_on_with_tenants(pool, Some(&id)).await {
        Ok(rows) => rows,
        Err(err) => return err.into_response(),
    };
    let scope = match crate::routes::authored_pipelines::resolve_caller_scope(&principal, &headers)
    {
        Ok(scope) => scope,
        Err(err) => return err.into_response(),
    };
    let (referencing, out_of_scope_count) =
        referencing_downstreams_partition(&others_rows, &id, scope);
    let total_count = referencing.len() + out_of_scope_count;
    if total_count > 0 {
        // The message names ONLY in-scope ids; out-of-scope ones are
        // folded into a count. An unrestricted caller sees every
        // dependent named (count = total), a restricted caller sees
        // only their own.
        return ApiRejection(ApiError::BadRequest(format!(
            "cannot delete pipeline {id:?}: it is still referenced as an \
             upstream by {total_count} other pipeline(s){}; remove \
             those references before deleting",
            if referencing.is_empty() {
                String::new()
            } else {
                format!(": {referencing:?}")
            }
        )))
        .into_response();
    }
    match pipelines::delete_pipeline(pool, &id, Some(principal.id.uuid())).await {
        Ok(true) => {
            // PR #106 review R1 SHOULD-FIX DATA-13 4: forget column lineage when pipeline is deleted
            crate::routes::lineage::columns::forget_pipeline(&state, &id).await;
            record_pipeline_audit(&state, &principal, "pipeline.delete", &id, Value::Null).await;
            state.orchestrator_reloader.request_reload();
            (
                StatusCode::OK,
                ApiJson(json!({ "id": id, "deleted": true, "orchestratorReloaded": false })),
            )
                .into_response()
        }
        Ok(false) => {
            ApiRejection(ApiError::NotFound(format!("Pipeline {id} not found"))).into_response()
        }
        Err(err) => ApiRejection(err.into()).into_response(),
    }
}

/// `POST /api/pipelines/{id}/versions/{version}/restore` — replay a
/// stored snapshot back into the live row (Plan R4 2b). Reads the
/// snapshot via `pipelines::get_definition_version`, rebuilds an
/// `UpdatePipelineInput` from it (everything except `name` and
/// `status`, which the spec excludes from restore), and goes through
/// `pipelines::restore_pipeline` so the write is wrapped in a single
/// tx that also captures the resulting version row with `event =
/// "restored"` — the governance trail records the restore as a
/// distinct event from a plain `update`.
///
/// The restore does NOT change `name` or `status`: renaming or
/// re-promoting a pipeline is a separate, deliberate action. A
/// restore of the original `created` snapshot on a currently-`paused`
/// pipeline leaves the pipeline paused.
///
/// The orchestrator is reloaded on success, like every other
/// definition-mutating route, because the rebuilt job may differ
/// from the one currently running.
///
/// F2.8 (PR #59 review), restore side: the tenant-scoped validation walk
/// `update` also runs — Dagster's job names best effort (an unreachable
/// orchestrator narrows `depends_on` to authored ids only), the caller's
/// scope, the other authored chains, then the shared `validate_pipeline_input`
/// over the snapshot's transforms, `max_retries` and `depends_on`. A
/// cross-tenant `pl-` id reads as "unknown" (F2.2).
///
/// # Errors
///
/// [`ApiRejection`] (400) from the shared validator, and whatever the
/// Dagster list or the chain query surface — both classified by their
/// own layers first.
async fn validate_snapshot_pipeline_input(
    state: &AppState,
    pool: &PgPool,
    principal: &Principal,
    headers: &HeaderMap,
    id: &str,
    transforms: &[String],
    max_retries: i16,
    depends_on: &[String],
) -> Result<(), ApiRejection> {
    let dagster_jobs = match state.dagster.list_jobs().await {
        Ok(j) => j,
        Err(err) => {
            tracing::warn!(%err, "restore_version: dagster unreachable, depends_on accepts authored upstreams only");
            Vec::new()
        }
    };
    let scope = crate::routes::authored_pipelines::resolve_caller_scope(principal, headers)?;
    let others_rows = collect_authored_depends_on_with_tenants(pool, Some(id)).await?;
    let others = in_scope_depends_on_rows(&others_rows, scope);
    validate_pipeline_input(
        id,
        transforms,
        Some(max_retries),
        Some(depends_on),
        &others,
        &dagster_jobs,
    )
}

/// # Errors
///
/// 404 for a non-`pl-` id or for an unknown `(id, version)` pair;
/// 500/503 from the store or the orchestrator.
pub async fn restore_version(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path((id, version)): Path<(String, i32)>,
) -> ApiResult<ApiJson<Value>> {
    crate::routes::support::require_full_install(&state)?;
    authored_only(&id)?;
    // F2.1 (PR #59 review): tenant scope check before the version snapshot
    // read; a restore replays the row's editable state, so it must be visible.
    in_scope(state.pg.as_deref(), &principal, &headers, &id).await?;
    let pool = crate::routes::pipelines::pool(&state)?;
    let mut snapshot = pipelines::get_definition_version(pool, &id, version)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Pipeline {id} version {version} not found")))?;
    // BLD-19: a version snapshot can predate Gold-is-serving; replaying `gold`
    // verbatim would write a target no catalog or lineage query lists.
    snapshot.target_zone = canonical_clickhouse_zone(&snapshot.target_zone).to_owned();
    // BLD-3 / D4: a stored snapshot can predate the Bronze-target refusal,
    // so a restore is refused on the same rule `update` and `create`
    // apply — replaying such a version would write the Bronze target
    // straight back into the row the refusal exists to keep clean. It
    // runs AFTER `in_scope` (F2.1), like `update`, so an out-of-scope
    // id answers 404 whatever the snapshot holds. The snapshot's
    // `depends_on`, transform grammar and `max_retries` are NOT
    // validated here inline: F2.8 (PR #59 review) moved all three into
    // the shared `validate_pipeline_input` this route calls below,
    // which also takes the tenant-scoped `others`.
    validate_target_zone(&snapshot.target_zone)?;
    // BLD-21: a stored snapshot can predate this rule too, so a restore is
    // held to the same output-name check as create, generate and update.
    // Refuse replaying a name the engine would refuse on the next run.
    validate_target_table(&snapshot.target_table)?;
    // BLD-1 part 1 / D13: the inputs and steps this version held. A snapshot
    // written before the shape existed is turned into it by D3's rule, so a
    // restore of an old version reproduces what that version's pipeline was.
    let (restored_inputs, restored_steps) = canonical_snapshot_definition(&snapshot)?;
    let first = first_of(&restored_inputs)?;
    // DATA-19 / D2 + BLD-4 / D2: the snapshot is replayed whole, so its
    // `depends_on` is checked against its own source zone on every restore
    // (a stored version can predate the rule, the same reason the
    // Bronze-target refusal above is re-applied here). Always `Some(...)`: a
    // restore always carries the snapshot's chain. D12: the FIRST input is
    // the table a per-table upstream loads.
    validate_per_table_upstream(&first.zone, Some(&snapshot.depends_on))?;
    let current = pipelines::get_pipeline(pool, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Pipeline {id} not found")))?;
    // BLD-30 F4; PR #840 review 1 SHOULD-FIX 2: a draft may name an unmade source.
    validate_snapshot_cursor(&state, &snapshot, &first, &current.status).await?;
    // PR review (BLD-7, SHOULD-FIX 1): a restore keeps the row's current
    // connector (`ConnectorChange::Keep` below) but replays the snapshot's
    // source, which may predate the connector — the same rule, through the
    // same helper `create` and `update` use. `Keep` never re-checks the
    // tenant: it was checked when the connector was set.
    check_connector_for_definition(
        pool,
        &ConnectorChange::Keep,
        current.connector_id.as_deref(),
        current.tenant_id,
        &restored_inputs,
    )
    .await?;
    // F2.8 (PR #59 review): the shared validator runs the transform grammar,
    // the `max_retries` range, and the snapshot's dependency walk, scoped to
    // the caller's tenant through [`validate_snapshot_pipeline_input`] — the
    // restore side of the walk `update` runs, so a cross-tenant `pl-` id
    // reads as "unknown" (F2.2).
    validate_snapshot_pipeline_input(
        &state,
        pool,
        &principal,
        &headers,
        &id,
        &snapshot.transforms,
        snapshot.max_retries,
        &snapshot.depends_on,
    )
    .await?;
    // BLD-1 part 1 / D10 (`SEC-71`): a version that reads differently from
    // the current definition, restored by someone other than the current
    // author, makes that person the author -- the same rule an edit follows.
    let stored = pipelines::get_definition(pool, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Pipeline {id} not found")))?;
    let inputs_changed = stored.inputs != restored_inputs || stored.steps != restored_steps;
    let new_run_as = author_after_edit(
        current.run_as,
        caller_user_id(&principal),
        crate::routes::catalog::is_unrestricted(&principal),
        inputs_changed,
    );
    // BLD-1 part 1 / D2–D6 and D9: the same compile, gate and rewrite
    // `create` and `update` run. BLD-17 D3: the version's published list and
    // column choice are replayed and checked here too — zones canonicalised,
    // statements gated as the author, a published step the version's own
    // steps no longer hold refused rather than restored.
    let (restored_published, restored_on_column_change) = check_new_pipeline_definition(
        &state,
        current.tenant_id,
        effective_run_as(new_run_as, current.run_as),
        &restored_inputs,
        &restored_steps,
        (&snapshot.target_zone, &snapshot.target_table),
        &snapshot.published,
        Some(&snapshot.on_column_change),
        TableProbePolicy::AllowUnmaterialized,
    )
    .await?;
    // Rebuild an `UpdatePipelineInput` from the snapshot. `name` and
    // `status` are deliberately excluded: a restore is a replay of the
    // editable fields, not a rename/re-promotion (Plan R4 2b).
    let input = UpdatePipelineInput {
        // BLD-12: a restore replays the stored configuration verbatim. A
        // snapshot taken before migration `0156` already carries the three
        // defaults (serde `default` on `PipelineDefinitionSnapshot`), so a
        // legacy row restores to full rebuild without a validation the
        // caller never asked for.
        incremental_strategy: snapshot.incremental_strategy.clone(),
        partition_granularity: snapshot.partition_granularity.clone(),
        lookback_hours: snapshot.lookback_hours,
        kind: snapshot.kind,
        source_zone: first.zone.clone(),
        source_table: first.table.clone(),
        incremental_column: snapshot.incremental_column,
        transforms: snapshot.transforms,
        inputs: restored_inputs,
        steps: restored_steps,
        // BLD-17 D3: a restore replays the version's published list (zones
        // canonicalised, statements checked above) and its column choice.
        published: Some(restored_published),
        on_column_change: Some(restored_on_column_change),
        fbic_enabled: snapshot.fbic_enabled,
        target_zone: snapshot.target_zone,
        target_table: snapshot.target_table,
        schedule: snapshot.schedule,
        owner: Some(snapshot.owner),
        description: snapshot.description,
        max_retries: Some(snapshot.max_retries),
        // Restore is an authoritative replay: the stored snapshot's
        // chain always replaces the cleared one. `Some(vec)` is
        // necessary so `COALESCE($N, depends_on)` writes the
        // restored chain and not the stored chain (which is what
        // `None` would do). PR #57 review F1.8.
        depends_on: Some(snapshot.depends_on.clone()),
        // BLD-9 / decision 7: a version snapshot holds the editable
        // definition, not the connector, so a restore leaves whatever
        // connector the pipeline has now alone -- same posture as
        // `name`/`status` above. Clearing it here would silently break
        // a pipeline the restore never touched.
        connector_id: ConnectorChange::Keep,
        run_as: new_run_as,
    };
    let updated =
        pipelines::restore_pipeline(pool, &id, &input, Some(principal.id.uuid()), version)
            .await?
            .ok_or_else(|| ApiError::NotFound(format!("Pipeline {id} not found")))?;
    // F2.10 (PR #59 review): the audit action was `pipeline.restore.{N}`
    // — encoding the version in the action NAME. That couples the audit
    // table's action vocabulary to per-event values, which makes it
    // impossible to grep "all restores" and forces every UI / log
    // search to know about the suffix. Move the version into the
    // structured `args` object (the same side-channel
    // `trigger_records_config_keys_in_audit_args` uses for `configKeys`)
    // and use the stable action `pipeline.restore.version` — the same
    // shape every other audit row carries.
    record_pipeline_audit(
        &state,
        &principal,
        "pipeline.restore.version",
        &id,
        json!({ "version": version }),
    )
    .await;
    // Drafts have no job; only runnable pipelines need a reload.
    if updated.status != "draft" {
        state.orchestrator_reloader.request_reload();
    }
    Ok(ApiJson(with_orchestrator(&updated, false)))
}

/// `GET /api/pipelines/{id}/schedule-ticks` — the schedule's recent
/// evaluations, newest first. A Dagster job's schedule is its first one
/// (the same rule `schedule_label` follows); an authored pipeline's is
/// `authored__<id>_schedule`. R3 plan 2a also merges in the
/// `authored__<id>_after` sensor's ticks when the pipeline has
/// `depends_on`; each tick is tagged `kind:"schedule"` or `kind:"sensor"`,
/// and consolidated sensor ticks also carry the additive `sensorKind`
/// (`"dependency"` or `"chain"`, `BLD-28`) so the UI can render each
/// sensor's `SkipReason` separately from the schedule's launch / skip / fail
/// outcomes. No schedule reads
/// as an empty list with `schedule: null`; an unreachable orchestrator as
/// `unavailable`.
pub async fn schedule_ticks(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(err) = crate::routes::support::require_full_install(&state) {
        return crate::error::ApiRejection(err).into_response();
    }

    // F2.1 (PR #59 review): tenant scope check on `pl-` ids. The
    // schedule's existence (and the sensor's ticks, when the pipeline
    // has `depends_on`) are derivable from the row, so the same
    // out-of-scope posture the read routes already apply applies here.
    if let Err(rejection) =
        crate::routes::authored_pipelines::in_scope(state.pg.as_deref(), &principal, &headers, &id)
            .await
    {
        return ApiRejection(rejection.0).into_response();
    }
    let schedule = if id.starts_with("pl-") {
        Some(schedule_name(&id))
    } else {
        match state.dagster.list_jobs_with_schedules().await {
            Ok(jobs) => jobs
                .iter()
                .find(|j| j.name == id)
                .and_then(|j| j.schedules.first())
                .map(|s| s.name.clone()),
            Err(err) => {
                tracing::warn!(%err, "schedule ticks: orchestrator unreachable");
                return unavailable();
            }
        }
    };
    let Some(schedule) = schedule else {
        return (
            StatusCode::OK,
            ApiJson(json!({ "schedule": Value::Null, "ticks": [], "unavailable": Value::Null })),
        )
            .into_response();
    };
    // BLD-24 D4b (`LH-EXTRA-16`): per-pipeline `_after` and `_chain` sensors
    // are consolidated into `authored_dependency_sensor` and
    // `authored_chain_sensor`. Read the pipeline's recent trigger checks from
    // `pipeline_trigger_check` in parallel with its cron schedule ticks so
    // `GET /api/pipelines/{id}/schedule-ticks` keeps the exact same merged
    // JSON shape (`kind: "sensor"`) for the console and G7.
    let is_authored = id.starts_with("pl-");
    let (schedule_ticks, trigger_checks) =
        tokio::join!(state.dagster.schedule_ticks(&schedule, MAX_TICKS), async {
            if !is_authored {
                return Vec::new();
            }
            let Some(pool) = state.pg.as_deref() else {
                return Vec::new();
            };
            pipelines::list_pipeline_trigger_checks(pool, &id, i64::from(MAX_TICKS))
                .await
                .map_err(|err| {
                    tracing::warn!(
                        %err,
                        pipeline_id = %id,
                        "schedule ticks: failed reading pipeline_trigger_check"
                    );
                    err
                })
                .unwrap_or_default()
        });
    let mut ticks: Vec<Value> =
        Vec::with_capacity(schedule_ticks.as_ref().map_or(0, Vec::len) + trigger_checks.len());
    match schedule_ticks {
        Ok(t) => ticks.extend(t.into_iter().map(|t| {
            let mut v = serde_json::to_value(&t).unwrap_or_else(|_| json!({}));
            if let Value::Object(obj) = &mut v {
                obj.insert("kind".to_owned(), json!("schedule"));
            }
            v
        })),
        Err(err) => {
            tracing::warn!(%err, "schedule ticks: orchestrator unreachable");
            return unavailable();
        }
    }
    // Emit each persisted trigger check in the exact `ScheduleTick` + `kind: "sensor"`
    // wire shape expected by the console tick list and G7 (`_dependency_sensor_has_ticked`).
    // BLD-28 (PR #819 Opus review): include the additive `sensorKind`
    // (`"dependency"` or `"chain"`) so callers can tell the consolidated
    // sensors apart without breaking the existing schedule/sensor shape.
    ticks.extend(trigger_checks.into_iter().map(|check| {
        #[allow(
            clippy::cast_precision_loss,
            reason = "Unix seconds in f64 match Dagster ScheduleTick.timestamp precision"
        )]
        let timestamp = (check.checked_at.unix_timestamp() as f64)
            + f64::from(check.checked_at.nanosecond()) / 1_000_000_000.0;
        let run_ids: Vec<String> = check.run_id.into_iter().collect();
        json!({
            "tickId": check.id.to_string(),
            "status": check.status,
            "timestamp": timestamp,
            "runIds": run_ids,
            "skipReason": check.skip_reason,
            "failed": check.status == "FAILURE",
            "kind": "sensor",
            "sensorKind": check.sensor_kind,
        })
    }));
    (
        StatusCode::OK,
        ApiJson(json!({ "schedule": schedule, "ticks": ticks, "unavailable": Value::Null })),
    )
        .into_response()
}

fn unavailable() -> Response {
    (
        StatusCode::OK,
        ApiJson(json!({
            "schedule": Value::Null,
            "ticks": [],
            "unavailable": "the orchestrator could not be reached",
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    /// Derive a BLD-21-valid output table from a test pipeline name.
    ///
    /// BLD-20 made fixtures derive the target table from the unique pipeline
    /// name (two pipelines may not claim one output table). BLD-21 then made
    /// the engine's identifier rule apply at save time: a hyphen in a name
    /// like `down-pipeline` produced `down-pipeline_tgt`, which is refused
    /// with a 400 before the route under test can return its intended 404.
    /// Fold every non-identifier character to `_`, keep the name within the
    /// compiler's limit, and prefix so it can never start with a digit.
    fn safe_test_target_table(name: &str) -> String {
        let mut out = String::from("t_");
        let mut last_underscore = false;
        for ch in name.chars() {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                out.push(ch);
                last_underscore = ch == '_';
            } else if !last_underscore {
                out.push('_');
                last_underscore = true;
            }
        }
        out.truncate(crate::pipeline_compile::MAX_NAME_CHARS);
        out
    }

    #[test]
    fn safe_test_target_table_satisfies_bld21_for_every_fixture_name_shape() {
        let long = "x".repeat(crate::pipeline_compile::MAX_NAME_CHARS + 10);
        for name in ["down-pipeline", "a--b", "9lead", "__prefix", long.as_str()] {
            let table = safe_test_target_table(name);
            assert!(
                super::validate_target_table(&table).is_ok(),
                "{name} derived an invalid target table {table:?}"
            );
        }
    }

    /// BLD-1 part 1 review R1-B9 / D10a: who an edit makes the author.
    ///
    /// A person who is not the author and changes what the pipeline reads
    /// becomes the author; the author itself and an edit that changes nothing
    /// leave it alone; an identity that cannot be read as clears it unless it
    /// holds `*:*`.
    #[test]
    fn the_author_after_an_edit_follows_d10_and_d10a() {
        use lakehouse_store::pipelines::RunAsChange;

        let author = Uuid::from_u128(7);
        let editor = Uuid::from_u128(9);
        assert_eq!(
            super::author_after_edit(Some(author), Some(editor), false, true),
            RunAsChange::Set(editor),
        );
        assert_eq!(
            super::author_after_edit(Some(author), Some(editor), false, false),
            RunAsChange::Keep,
            "an edit that changes neither the inputs nor the steps leaves the author",
        );
        assert_eq!(
            super::author_after_edit(Some(author), Some(author), false, true),
            RunAsChange::Keep,
        );
        assert_eq!(
            super::author_after_edit(Some(author), None, false, true),
            RunAsChange::Clear,
            "a restricted service identity cannot be read as",
        );
        assert_eq!(
            super::author_after_edit(Some(author), None, true, true),
            RunAsChange::Keep,
            "an unrestricted identity leaves the author as it is (D10a)",
        );
        assert_eq!(
            super::author_after_edit(Some(author), None, false, false),
            RunAsChange::Keep,
        );
    }

    use std::collections::HashMap;

    use lakehouse_auth::PermissionSet;
    use uuid::Uuid;

    use super::*;
    use crate::config::Config;

    fn principal(id: PrincipalId) -> Principal {
        Principal {
            id,
            tenant_ids: Vec::new(),
            display_name: "fixture".to_owned(),
            permissions: PermissionSet::parse("pipeline:read pipeline:write"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    /// F2.1: a `*:*` Platform-Admin fixture so the `in_scope` checks added
    /// in PR #59 see every pipeline. The pool-backed tests under
    /// `validate_depends_on::` create rows with `tenant_id = None` (the
    /// default), which a restricted principal would now 404 on; this
    /// helper keeps their pre-F2.1 assertions intact.
    fn unrestricted_principal() -> Principal {
        Principal {
            // BLD-1 part 1 / D9 and D10: a save may now store `run_as`, which
            // has a foreign key to `app_user`, and the save-time check reads
            // the pipeline as that user's REAL roles. A made-up uuid would
            // fail the key, so this fixture is the seeded
            // `fajar@meridian.example` (`0002_seed_identity.sql`), whose
            // Platform Admin role is the `*:*` the gate needs.
            id: PrincipalId::User(Uuid::parse_str("33333333-3333-4333-8333-000000000006").unwrap()),
            tenant_ids: Vec::new(),
            display_name: "fixture".to_owned(),
            permissions: PermissionSet::parse("*:*"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    /// A logged-in human principal for the two `create` tests that must
    /// fail (or pass) a guard BEFORE the store is touched: the same shape
    /// `routes::pipelines`'s own `fixture_user_principal` builds, kept
    /// local because that one lives in a private test module.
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

    fn state_without_pool() -> AppState {
        let mut env = HashMap::new();
        env.insert("DATABASE_URL".to_owned(), "not a postgres url".to_owned());
        AppState::new(Config::from_map(&env).expect("a valid test Config"))
    }

    #[test]
    fn job_and_schedule_names_match_the_python_factory() {
        // `authored_factory._dagster_safe_name("pl-ui-check-flow-mumidzub")`.
        assert_eq!(
            job_name("pl-ui-check-flow-mumidzub"),
            "authored__pl_ui_check_flow_mumidzub"
        );
        assert_eq!(schedule_name("pl-a-1"), "authored__pl_a_1_schedule");
        // BLD-24 D4a: one consolidated sensor replaces per-pipeline `_lag` sensors.
        assert_eq!(AUTHORED_LAG_SENSOR_NAME, "authored_lag_sensor");
    }

    /// R3 plan 2a: a 3-cycle `A → B → C → A` is caught when the user
    /// edits C's `depends_on` to `[A]`, not silently allowed because the
    /// pre-edit `depends_on` of C is read instead. The cycle walk treats
    /// the edited row as having the proposed edges; this is the
    /// regression that proves the override is at the cycle walk, not at
    /// the input check.
    ///
    /// Pre-fix (#57 F1.7): the walk skipped `current == this_id` edges as
    /// "not an authored pipeline", and `others` from
    /// `collect_authored_depends_on(pool, Some(&id))` excludes the edited
    /// row, so a 3-cycle where the edited row sits BETWEEN the entry and
    /// the closing edge would close only on the edited row (excluded from
    /// `others`), the walk skipped it, and the route returned 200. The
    /// fix checks `next == this_id` BEFORE the "not authored" skip.
    #[test]
    fn validate_depends_on_detects_a_three_cycle_when_editing_the_closing_edge() {
        // Pre-edit authored state: A→B, B→C; C has no `depends_on` yet.
        let others = vec![
            ("pl-a".to_owned(), vec!["pl-b".to_owned()]),
            ("pl-b".to_owned(), vec!["pl-c".to_owned()]),
            ("pl-c".to_owned(), Vec::new()),
        ];
        let dagster = vec!["ingest_job".to_owned()];
        // The edit: C depends on A → A→B→C→A is a cycle. The walk
        // detects the cycle when an edge (B→C, the stored edge) points
        // back to the edited pipeline (`this_id` = "pl-c") and returns
        // its id verbatim — the node the dependency graph closes into,
        // which is also the node the user just submitted the edit on.
        let err = validate_depends_on("pl-c", &["pl-a".to_owned()], &others, &dagster).unwrap_err();
        let message = err.0.to_string();
        assert!(
            message.contains("cycle"),
            "error must name the rule that fired: {message:?}"
        );
        assert!(
            message.contains("pl-c"),
            "error must name the edited pipeline the cycle closes into: {message:?}"
        );
    }

    /// PR #57 review (BLOCKER) F1.7: `update` calls
    /// `collect_authored_depends_on(pool, Some(&id))`, which excludes the
    /// row being edited. Pre-fix the walk's "not an authored pipeline"
    /// skip treated the excluded row as missing and never closed a cycle
    /// that returns to it, so `A → B; PUT B with dependsOn:[A]` returned
    /// 200. The fix checks `next == this_id` BEFORE the skip. `others`
    /// here mirrors the route's `collect_authored_depends_on(..., Some(&id))`
    /// call shape EXACTLY (the pipeline being edited does NOT appear).
    #[test]
    fn validate_depends_on_refuses_a_two_cycle_via_update_path() {
        // Pre-edit authored state: A→B; B has no `depends_on` yet.
        // The PUT on B excludes B from `others` (this matches the
        // route's `Some(&id)` exclusion; production never passes an
        // `others` containing the row being edited).
        let others = vec![("pl-a".to_owned(), vec!["pl-b".to_owned()])];
        let dagster: Vec<String> = Vec::new();
        // The edit: B depends on A → A→B→A. The walk visits A, follows
        // its stored edge to B, sees `next == this_id`, and reports the
        // cycle as "B" (the edited pipeline).
        let err = validate_depends_on("pl-b", &["pl-a".to_owned()], &others, &dagster).unwrap_err();
        let message = err.0.to_string();
        assert!(
            message.contains("cycle"),
            "a 2-cycle through the edited pipeline must be refused as a cycle, not silently allowed: {message:?}"
        );
        assert!(
            message.contains("pl-b"),
            "the error must name the pipeline the cycle closes into (the edited one): {message}"
        );
    }

    /// PR #57 review (BLOCKER) F1.7: the same fix as the 2-cycle, for a
    /// 3-cycle where the edited pipeline sits BETWEEN the walk's start
    /// and the closing edge. Same `others` shape as the route's update
    /// path — the edited row is excluded.
    #[test]
    fn validate_depends_on_refuses_a_three_cycle_via_update_path() {
        // Pre-edit authored state: A→B, B→C; C has no `depends_on` yet.
        // The PUT on C excludes C from `others`, matching the route's
        // `Some(&id)` shape.
        let others = vec![
            ("pl-a".to_owned(), vec!["pl-b".to_owned()]),
            ("pl-b".to_owned(), vec!["pl-c".to_owned()]),
        ];
        let dagster: Vec<String> = Vec::new();
        // The edit: C depends on A → A→B→C→A. The walk visits A,
        // follows A→C via B, sees `next == this_id` (C, the edited
        // pipeline), and reports "C" verbatim.
        let err = validate_depends_on("pl-c", &["pl-a".to_owned()], &others, &dagster).unwrap_err();
        let message = err.0.to_string();
        assert!(
            message.contains("cycle"),
            "a 3-cycle through the edited pipeline must be refused as a cycle: {message:?}"
        );
        assert!(
            message.contains("pl-c"),
            "the error must name the pipeline the cycle closes into: {message}"
        );
    }

    /// PR #57 review (BLOCKER) F1.7: a fan-in (diamond) shape — A → {B,
    /// C} → D — is acyclic and must be accepted. The walk's `visited`
    /// set prevents the layered graph from being walked exponentially:
    /// once D is marked visited via the B→D leg, the C→D leg skips it.
    /// `others` excludes A (the edited row) to mirror the route's update
    /// shape.
    #[test]
    fn validate_depends_on_accepts_a_diamond_via_update_path() {
        // Pre-edit authored state: B→D, C→D; D has no edges. A is the
        // row being edited (excluded from `others`).
        let others = vec![
            ("pl-b".to_owned(), vec!["pl-d".to_owned()]),
            ("pl-c".to_owned(), vec!["pl-d".to_owned()]),
            ("pl-d".to_owned(), Vec::new()),
        ];
        let dagster: Vec<String> = Vec::new();
        // The edit: A → {B, C}. B→D, C→D — D is reachable via two paths
        // but the walk must terminate without flagging a cycle.
        assert!(
            validate_depends_on(
                "pl-a",
                &["pl-b".to_owned(), "pl-c".to_owned()],
                &others,
                &dagster,
            )
            .is_ok(),
            "a fan-in graph is acyclic: A → B → D and A → C → D share D, but D has no outgoing edge"
        );
    }

    /// A pipeline that lists itself in its own `depends_on` is refused
    /// before the cycle walk, with a message that names the offending
    /// id (not a generic "invalid input" — see the route's 400 contract
    /// for cycle/unknown-id/cap cases, all of which name the id).
    #[test]
    fn validate_depends_on_refuses_self_reference() {
        let others = vec![("pl-a".to_owned(), Vec::new())];
        let dagster: Vec<String> = Vec::new();
        let err = validate_depends_on("pl-a", &["pl-a".to_owned()], &others, &dagster).unwrap_err();
        let message = err.0.to_string();
        assert!(
            message.contains("own id") && message.contains("pl-a"),
            "self-reference must be named plainly: {message:?}"
        );
    }

    /// PR #57 review (SHOULD-FIX) F1.9: a `depends_on` entry starting
    /// with the orchestrator's reserved `authored__` namespace is
    /// refused with a 400 that names the offending entry. The
    /// orchestrator's `list_jobs()` filter strips leading-underscore
    /// names but not `authored__…`, so the validator rejects explicitly
    /// (rule 5). `authored__<id>` is the job name the factory builds
    /// for the pipeline that owns `<id>` — depending on your own job
    /// would deadlock, and depending on someone else's is not an
    /// addressable author intent.
    #[test]
    fn validate_depends_on_refuses_an_authored_underscore_entry() {
        let others = vec![("pl-a".to_owned(), Vec::new())];
        let dagster = vec!["ingest_job".to_owned()];
        let err = validate_depends_on("pl-a", &["authored__pl_a".to_owned()], &others, &dagster)
            .unwrap_err();
        let message = err.0.to_string();
        assert!(
            message.contains("authored__") && message.contains("authored__pl_a"),
            "the 400 must name the reserved namespace AND the offending entry: {message:?}"
        );
    }

    /// PR #57 review (SHOULD-FIX) F1.9: a list with a duplicate entry
    /// is refused with a 400 that names the duplicated id (rule 6). A
    /// list like `[A, A]` could exceed the count cap on a row with two
    /// copies of A in it, fire the chain sensor twice for A, and persist
    /// a redundant edge in the column.
    #[test]
    fn validate_depends_on_refuses_duplicate_entries() {
        let others = vec![
            ("pl-a".to_owned(), Vec::new()),
            ("pl-b".to_owned(), Vec::new()),
        ];
        let dagster: Vec<String> = Vec::new();
        let err = validate_depends_on(
            "pl-c",
            &["pl-a".to_owned(), "pl-b".to_owned(), "pl-a".to_owned()],
            &others,
            &dagster,
        )
        .unwrap_err();
        let message = err.0.to_string();
        assert!(
            message.contains("pl-a"),
            "the 400 must name the duplicated id: {message:?}"
        );
    }

    /// An upstream id that names neither an authored pipeline nor a
    /// Dagster job is refused with a 400 that quotes the offending id
    /// verbatim (the route's contract — see the spec for the "400 naming
    /// the offending id" requirement).
    #[test]
    fn validate_depends_on_refuses_unknown_id_naming_it() {
        let others = vec![("pl-a".to_owned(), Vec::new())];
        let dagster = vec!["ingest_job".to_owned()];
        let err =
            validate_depends_on("pl-a", &["pl-ghost".to_owned()], &others, &dagster).unwrap_err();
        let message = err.0.to_string();
        assert!(
            message.contains("pl-ghost"),
            "unknown id must appear verbatim in the error: {message:?}"
        );
    }

    /// At most [`MAX_DEPENDS_ON`] upstreams. The cap is the cheap,
    /// upfront rejection — tested here against the boundary (`>10`) so
    /// the validator's behavior at the limit is also exercised below.
    #[test]
    fn validate_depends_on_refuses_more_than_max_upstreams() {
        let others = vec![("pl-a".to_owned(), Vec::new())];
        let dagster: Vec<String> = Vec::new();
        let too_many: Vec<String> = (0..=MAX_DEPENDS_ON).map(|i| format!("pl-up-{i}")).collect();
        let err = validate_depends_on("pl-a", &too_many, &others, &dagster).unwrap_err();
        let message = err.0.to_string();
        assert!(
            message.contains(&format!("maximum is {MAX_DEPENDS_ON}")),
            "cap error must name the limit: {message:?}"
        );
    }

    /// Exactly `MAX_DEPENDS_ON` upstreams is accepted — the boundary
    /// belongs to `MAX_DEPENDS_ON`, not to `< MAX_DEPENDS_ON - 1`.
    #[test]
    fn validate_depends_on_accepts_exactly_max_upstreams() {
        let mut others: Vec<(String, Vec<String>)> = (0..MAX_DEPENDS_ON)
            .map(|i| (format!("pl-up-{i}"), Vec::<String>::new()))
            .collect();
        others.push(("pl-a".to_owned(), Vec::new()));
        let at_limit: Vec<String> = (0..MAX_DEPENDS_ON).map(|i| format!("pl-up-{i}")).collect();
        assert!(
            validate_depends_on("pl-a", &at_limit, &others, &[]).is_ok(),
            "exactly {MAX_DEPENDS_ON} upstreams must be accepted"
        );
    }

    /// A Dagster-native upstream is accepted alongside authored ones; the
    /// cycle walk skips Dagster jobs because they have no `depends_on`
    /// (they cannot close a cycle).
    #[test]
    fn validate_depends_on_accepts_a_dagster_native_upstream() {
        let others = vec![("pl-a".to_owned(), Vec::new())];
        let dagster = vec!["ingest_job".to_owned()];
        assert!(
            validate_depends_on("pl-a", &["ingest_job".to_owned()], &others, &dagster).is_ok(),
            "a Dagster job from list_jobs must be a valid upstream"
        );
    }

    /// A chain `A → B → C` (C depends on nothing yet, A depends on B,
    /// B depends on C) is acyclic when the user edits A's `depends_on`
    /// to `[B, ingest_job]` — the validator must not report a cycle.
    /// This is the negative test paired with the 3-cycle case above:
    /// the validator doesn't false-positive on every DAG that happens
    /// to mention C twice.
    #[test]
    fn validate_depends_on_accepts_a_valid_chain() {
        let others = vec![
            ("pl-b".to_owned(), vec!["pl-c".to_owned()]),
            ("pl-c".to_owned(), Vec::new()),
        ];
        let dagster = vec!["ingest_job".to_owned()];
        assert!(
            validate_depends_on(
                "pl-a",
                &["pl-b".to_owned(), "ingest_job".to_owned()],
                &others,
                &dagster,
            )
            .is_ok(),
            "A -> [B, ingest_job] with B -> C is not a cycle"
        );
    }

    /// The delete guard refuses removal of an upstream that is still
    /// referenced. With no downstreams, the helper returns an empty
    /// list — the guard would let the delete through. Without this
    /// negative case the helper would never be proven to handle "no
    /// match" cleanly (a helper that always returned empty would pass
    /// no test until the multi-downstream case was added).
    #[test]
    fn referencing_downstreams_returns_empty_when_no_pipeline_references_the_target() {
        let others = vec![
            ("pl-a".to_owned(), Vec::new()),
            ("pl-b".to_owned(), vec!["pl-c".to_owned()]),
        ];
        assert!(
            referencing_downstreams(&others, "pl-zzz").is_empty(),
            "no pipeline lists pl-zzz in its depends_on"
        );
    }

    /// A single pipeline that lists the target in its `depends_on`
    /// is returned verbatim. This is the basic positive case the
    /// delete guard's 400 message will quote.
    #[test]
    fn referencing_downstreams_returns_a_pipeline_that_depends_on_the_target() {
        let others = vec![
            ("pl-a".to_owned(), vec!["pl-up".to_owned()]),
            ("pl-b".to_owned(), Vec::new()),
        ];
        assert_eq!(
            referencing_downstreams(&others, "pl-up"),
            vec!["pl-a".to_owned()],
            "only pl-a lists pl-up in its depends_on"
        );
    }

    /// Several pipelines may reference the same upstream (a "fan-in"
    /// pattern); the helper returns every downstream in input order,
    /// which is `ORDER BY created_at` from the SQL behind
    /// [`collect_authored_depends_on`]. Stable order keeps the 400
    /// message diff-friendly across runs.
    #[test]
    fn referencing_downstreams_returns_every_referencing_pipeline_in_input_order() {
        let others = vec![
            ("pl-down-1".to_owned(), vec!["pl-up".to_owned()]),
            ("pl-down-2".to_owned(), vec!["pl-up".to_owned()]),
            ("pl-other".to_owned(), vec!["pl-elsewhere".to_owned()]),
            (
                "pl-down-3".to_owned(),
                vec!["pl-up".to_owned(), "pl-other".to_owned()],
            ),
        ];
        assert_eq!(
            referencing_downstreams(&others, "pl-up"),
            vec![
                "pl-down-1".to_owned(),
                "pl-down-2".to_owned(),
                "pl-down-3".to_owned(),
            ],
            "three downstreams list pl-up; pl-other does not"
        );
    }

    /// A pipeline that lists the target alongside other upstreams
    /// (its own fan-in graph) still counts as a downstream. Without
    /// this case, a helper that bailed out on first-found-match or
    /// only checked singleton `depends_on` lists would pass the
    /// singleton test above and fail here.
    #[test]
    fn referencing_downstreams_includes_a_pipeline_with_a_mixed_depends_on() {
        let others = vec![
            (
                "pl-down-1".to_owned(),
                vec!["pl-up-a".to_owned(), "pl-up-b".to_owned()],
            ),
            ("pl-down-2".to_owned(), vec!["pl-up-b".to_owned()]),
        ];
        assert_eq!(
            referencing_downstreams(&others, "pl-up-b"),
            vec!["pl-down-1".to_owned(), "pl-down-2".to_owned()],
            "both pipelines list pl-up-b among their upstreams"
        );
    }

    /// A person holding `pipeline:read` must not read every tenant's
    /// definitions; the refusal comes before the store is touched.
    #[tokio::test]
    async fn runnable_refuses_a_person_even_with_pipeline_read() {
        let err = runnable(
            State(state_without_pool()),
            Extension(principal(PrincipalId::User(Uuid::from_u128(1)))),
        )
        .await
        .unwrap_err();
        assert_eq!(err.into_response().status(), StatusCode::FORBIDDEN);
    }

    /// A service identity passes the check and reaches the store (here
    /// absent, so 503), proving the gate is on the principal kind.
    #[tokio::test]
    async fn runnable_lets_a_service_identity_through_to_the_store() {
        let err = runnable(
            State(state_without_pool()),
            Extension(principal(PrincipalId::Service(Uuid::from_u128(2)))),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.into_response().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    /// A Dagster job is defined in code: editing or deleting it here is a
    /// 404, not a silent no-op.
    #[tokio::test]
    async fn a_dagster_job_cannot_be_edited_or_deleted_here() {
        let body = Bytes::from_static(br#"{"kind":"batch","sourceZone":"a","sourceTable":"b","targetZone":"c","targetTable":"d","schedule":"manual"}"#);
        let err = update(
            State(state_without_pool()),
            Extension(unrestricted_principal()),
            HeaderMap::new(),
            Path("gold_export_job".to_owned()),
            body,
        )
        .await
        .unwrap_err();
        assert_eq!(err.into_response().status(), StatusCode::NOT_FOUND);

        let response = delete(
            State(state_without_pool()),
            Extension(unrestricted_principal()),
            HeaderMap::new(),
            Path("gold_export_job".to_owned()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// F2.1 (PR #59 review): `in_scope` runs BEFORE the transform
    /// validator, so an edit against a pipeline id whose scope cannot
    /// be resolved (pool-less state => `in_scope` 404s for a `pl-`
    /// id) never reaches the grammar. Renamed from
    /// `an_edit_with_a_transform_outside_the_grammar_is_refused` —
    /// that name claimed the grammar refusal, but since F2.1 the
    /// response here is produced by the scope gate, not the grammar,
    /// and this test pins exactly that ordering. The grammar half of
    /// `update` itself is pinned against a real pool by
    /// `update_transform_grammar_on_a_real_pool::
    /// an_in_scope_edit_with_a_transform_outside_the_grammar_is_400`
    /// in this file (and by `routes::pipelines::tests::
    /// create_route::create_pipeline_rejects_an_unparseable_transform_with_400`).
    #[tokio::test]
    async fn update_checks_scope_before_the_transform_validator() {
        let body = Bytes::from_static(br#"{"kind":"batch","sourceZone":"a","sourceTable":"b","targetZone":"c","targetTable":"d","schedule":"manual","transforms":["filter(1=1; DROP TABLE x)"]}"#);
        let err = update(
            State(state_without_pool()),
            Extension(unrestricted_principal()),
            HeaderMap::new(),
            Path("pl-x-1".to_owned()),
            body,
        )
        .await
        .unwrap_err();
        // Pool-less state => `in_scope` short-circuits with 404; the
        // body shape is the standard `Pipeline <id> not found`.
        assert_eq!(err.into_response().status(), StatusCode::NOT_FOUND);
    }

    /// Final-review should-fix (Part 2b): `restore_version` replays a
    /// stored snapshot through `restore_pipeline` without first
    /// validating the snapshot's `depends_on`. A snapshot outlives
    /// one of its declared upstreams — the snapshot was captured
    /// when `pl-b` existed, `pl-b` has since been removed from the
    /// authored graph — and the restore would persist a dangling
    /// reference, the same failure class the delete guard
    /// (`referencing_downstreams`, same file) already refuses to
    /// create on the live graph. The fix wires the same
    /// `validate_depends_on` call `update` runs BEFORE the write,
    /// so the failure case here matches the failure case `update`
    /// returns: a 400 whose message names the dangling id verbatim.
    ///
    /// The route is exercised against a real Postgres so the
    /// "stored snapshot outlives its upstream" precondition can be
    /// built (a stored version row whose `depends_on` references an
    /// id that has been removed from `pipeline_definition`); the
    /// existing `state_without_pool()` fixture returns 503 from
    /// `pool()` before any guard runs, so the validator cannot be
    /// observed at that seam.
    mod restore_version_validates_a_stored_snapshot {
        // Force-link the Postgres testcontainer bootstrap (every
        // other `#[sqlx::test]` in this crate carries the same line).
        use lakehouse_store::pipelines::{self, CreatePipelineInput};
        use lakehouse_test_support as _;

        use super::*;

        /// `DATABASE_URL` dialing the SAME per-test Postgres
        /// `#[sqlx::test]` already handed us via `pool` — extracting
        /// host/port/user/database from the pool's own connect
        /// options, the same shape every other route-level
        /// `sqlx::test` in this crate uses.
        pub(super) fn database_url_for(pool: &sqlx::PgPool) -> String {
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

        /// `AppState` pointed at the test pool. `DAGSTER_URL` is set to
        /// a per-test `wiremock` (see [`state_with_dagster`]) so
        /// `state.dagster.list_jobs()` returns an EMPTY list, NOT a
        /// dial of the production `DAGSTER_URL` — the prior
        /// implementation relied on `Config`'s default
        /// (`http://localhost:13030/graphql`, nothing listening) and
        /// got "unreachable" for free, but that is a network call
        /// against a service that may not even exist in CI
        /// (`restore_rejects_a_snapshot_referencing_a_now_deleted_upstream`
        /// would silently 400 with `Database("connection refused")` on
        /// a host where someone happens to listen on 13030). The empty
        /// list still degrades to the same "no Dagster upstreams
        /// accepted" fallback `update` already exercises; `pl-b` is
        /// an authored id and was never in the Dagster list, so the
        /// rejection still fires on rule 2 ("unknown pipeline").
        ///
        /// F2.10 (PR #59 review): wiremock replaces the production
        /// `DAGSTER_URL`. The wiremock handles every
        /// `listJobsForRepository` GraphQL probe with a 200 carrying an
        /// empty job list, so the route's `list_jobs()` returns `Ok([])`
        /// without ever dialing a real host. Tests in this module that
        /// need this fixture MUST call `state_for_with_dagster` (which
        /// takes the wiremock `uri`) — the bare `state_for` here only
        /// stands for callers that explicitly opt out of Dagster-side
        /// state. New tests should prefer the wiremock variant.
        pub(super) fn state_for(pool: &sqlx::PgPool) -> AppState {
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            // BLD-1 part 1 / D4: a bronze input is compiled through the catalog
            // database, so a state that builds bronze pipelines names it the way
            // compose does (`ICEBERG_QUERY_DB`).
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            AppState::new(Config::from_map(&env).expect("a valid test Config"))
        }

        /// `state_for` with a per-test wiremock for Dagster's GraphQL
        /// probe. The wiremock is set up to return an empty job list
        /// for `listJobsForRepository` so `state.dagster.list_jobs()`
        /// returns `Ok(Vec::new())` — the exact same fallback the
        /// production `DAGSTER_URL` reachability check used to give
        /// the route "for free", minus the network dial. F2.10 NIT 6
        /// is the reason this helper exists: tests in this module
        /// share state across the `DAGSTER_URL` boundary, and a sync
        /// helper cannot start a wiremock without blocking the
        /// runtime.
        ///
        /// The mock server is returned with the state: wiremock hands a
        /// dropped server back to a shared pool and resets it, so a server
        /// dropped here could be taken by another test while this state
        /// still dials its `DAGSTER_URL`. Bind it to a named variable for the
        /// whole test.
        async fn state_with_dagster(pool: &sqlx::PgPool) -> (AppState, wiremock::MockServer) {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::body_string_contains(
                    "listJobsForRepository",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": []
                })))
                .mount(&server)
                .await;
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            // BLD-1 part 1 / D4: a bronze input is compiled through the catalog
            // database, so a state that builds bronze pipelines names it the way
            // compose does (`ICEBERG_QUERY_DB`).
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            // Build the AppState against the wiremock, not the
            // production DAGSTER_URL.
            let mut env_with_dagster = env.clone();
            env_with_dagster.insert(
                "DAGSTER_URL".to_owned(),
                format!("{}/graphql", server.uri()),
            );
            let state =
                AppState::new(Config::from_map(&env_with_dagster).expect("a valid test Config"));
            (state, server)
        }

        fn create_input(name: &str, depends_on: Vec<String>) -> CreatePipelineInput {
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
                // BLD-20: derive the output table from the pipeline name so
                // fixtures that author several pipelines in one test do not
                // trip the store's one-writer-per-output-table guard.
                // BLD-21: the helper folds name hyphens etc. so the derived
                // table is a valid engine identifier, never a 400.
                target_table: safe_test_target_table(name),
                schedule: "manual".to_owned(),
                owner: None,
                description: None,
                max_retries: None,
                tenant_id: None,
                depends_on,
                connector_id: None,
                // The route mints an id before the validator runs (PR
                // #57 review F1.7). The store fixtures here want the
                // slug-derived default; that is exactly what `id: None`
                // triggers in `create_pipeline`.
                id: None,
                // BLD-2: this fixture is not about a target lag.
                target_lag: None,
                // BLD-1 / D1: no author — these fixtures never reach the orchestrator.
                run_as: None,
            }
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn restore_rejects_a_snapshot_referencing_a_now_deleted_upstream(pool: sqlx::PgPool) {
            // 1. `pl-b` exists — it has to, when its stored snapshot
            //    in `pl-a`'s v=1 row was captured (the store accepts
            //    any `depends_on` value without validating it; the
            //    validator lives at the route layer). The store
            //    slugifies the name with a timestamp suffix, so we
            //    read the id back from the create result rather than
            //    hand-rolling the slug.
            let pl_b = pipelines::create_pipeline(&pool, &create_input("pl-b", Vec::new()), None)
                .await
                .expect("create pl-b");

            // 2. `pl-a` is created with `depends_on = ["pl-b"]`. The
            //    store records this verbatim in v=1's snapshot,
            //    which is exactly the payload `restore_version`
            //    later replays.
            let pl_a = pipelines::create_pipeline(
                &pool,
                &create_input("pl-a", vec![pl_b.id.clone()]),
                None,
            )
            .await
            .expect("create pl-a");

            // 3. `pl-b` is removed from the live graph through the
            //    store directly — the route's `delete` guard would
            //    refuse here because `pl-a` still references it,
            //    which is the same case we are testing against the
            //    restore path. Going through the store models the
            //    "upstream vanished out from under a stored snapshot"
            //    precondition this fix targets.
            let deleted = pipelines::delete_pipeline(&pool, &pl_b.id, None)
                .await
                .expect("delete pl-b");
            assert!(deleted, "pl-b should have been deleted");

            // 4. Restore `pl-a`'s v=1 — its stored snapshot still
            //    lists `pl-b`, which no longer exists. Without the
            //    validator the route happily writes a dangling
            //    reference; with the validator it returns the same
            //    400 `update` returns for a fresh edit against the
            //    same graph, naming `pl-b` verbatim.
            let (state, _dagster) = state_with_dagster(&pool).await;
            let err = restore_version(
                State(state),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path((pl_a.id.clone(), 1)),
            )
            .await
            .expect_err("a snapshot whose upstream has been deleted must be refused");
            let response = err.into_response();
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "the restore of a stale snapshot must be a 400, not a successful write"
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let message = String::from_utf8_lossy(&body);
            assert!(
                message.contains(&pl_b.id),
                "the 400 must name the dangling id verbatim: {message:?}"
            );
        }

        /// F2.8 (PR #59 review, `plans/pipelines/day-1-fixes/
        /// f2-tenant-scope-and-run-config.md` Part D): `restore_version`
        /// used to validate ONLY `depends_on` and skip the transform
        /// grammar + `max_retries` checks `update` runs. A snapshot
        /// whose `transform` the current grammar would refuse slipped
        /// through, and the replay persisted state that no console
        /// edit could reach (and that the validator would 400 on if a
        /// later edit tried to save it). After F2.8,
        /// `validate_pipeline_input` is the shared gate — restoring a
        /// bad transform is a 400 with the same `invalid transform at
        /// transforms[N]: {err}` body shape `update` produces.
        ///
        /// The store's `insert_definition_version` does NOT validate
        /// `transforms` (the grammar lives at the route layer), so the
        /// snapshot-replay precondition is built by writing the bad
        /// transform directly into a version row via SQL — the same
        /// raw-SQL shape every other F2.3 deleted-pipeline fixture
        /// uses, kept here so the test pins the exact payload shape
        /// `restore_version` reads through `get_definition_version`.
        /// The wiremock-backed [`state_with_dagster`] gives the route
        /// its Dagster probe without dialing a real host (F2.10
        /// NIT 6).
        ///
        /// The belt-and-braces persisted-state check reads back
        /// through `pipelines::get_definition` — the live row's
        /// `transforms` column (`Pipeline` carries no `transforms`
        /// field).
        #[sqlx::test(migrations = "../../migrations")]
        async fn restore_rejects_a_snapshot_whose_transform_the_grammar_fails(pool: sqlx::PgPool) {
            // 1. Create a pipeline the store will accept (any
            //    grammar-valid transforms). The version-1 row will
            //    hold a grammar-valid transform; v=2 is where the
            //    bad transform lands so the restore path has
            //    something to reject.
            let pl = pipelines::create_pipeline(&pool, &create_input("pl-a", Vec::new()), None)
                .await
                .expect("create pl-a");
            assert!(
                pipelines::list_definition_versions(&pool, &pl.id)
                    .await
                    .expect("list_definition_versions")
                    .iter()
                    .any(|v| v.version == 1),
                "create_pipeline must produce a version-1 row"
            );

            // 2. Write a v=2 version row whose `transforms` array
            //    contains a string the grammar refuses — a SQL
            //    statement the filter rule would reject at parse
            //    time, the same shape `update`'s real-pool test
            //    (`update_transform_grammar_on_a_real_pool::
            //    an_in_scope_edit_with_a_transform_outside_the_grammar_is_400`)
            //    uses against the live row.
            sqlx::query(
                "INSERT INTO pipeline_definition_version \
                    (pipeline_id, version, snapshot, event, changed_by, tenant_id) \
                 VALUES ($1, 2, $2::jsonb, 'updated', NULL, NULL)",
            )
            .bind(&pl.id)
            .bind(serde_json::json!({
                "kind": "incremental",
                "sourceZone": "bronze",
                "sourceTable": "src",
                "incrementalColumn": null,
                "transforms": ["filter(1=1; DROP TABLE x)"],
                "fbicEnabled": false,
                "targetZone": "silver",
                "targetTable": "tgt",
                "schedule": "manual",
                "owner": "ops",
                "description": null,
                "maxRetries": 2,
                "dependsOn": [],
                "name": "pl-a",
                "status": "draft",
            }))
            .execute(&pool)
            .await
            .expect("insert v=2 with a bad transform");

            // 3. Restore the v=2 snapshot. Pre-F2.8 the route wrote
            //    it through with a 200; after F2.8 the shared
            //    `validate_pipeline_input` call fires on the bad
            //    transform and returns the same 400 body `update`
            //    produces — the canonical
            //    `"invalid transform at transforms[0]: ..."` shape.
            let (state, _dagster) = state_with_dagster(&pool).await;
            let err = restore_version(
                State(state),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path((pl.id.clone(), 2)),
            )
            .await
            .expect_err(
                "a snapshot whose transform the grammar refuses must be refused at restore",
            );
            let response = err.into_response();
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "the restore of a snapshot whose transform is unparseable must be a 400, not a successful write",
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let message = String::from_utf8_lossy(&body);
            assert!(
                message.contains("invalid transform at transforms[0]"),
                "the 400 must carry the same `invalid transform at transforms[N]` shape update does: {message:?}",
            );
            // Belt-and-braces: the live row's transform is the
            // good one (the original empty list), NOT the bad one
            // from the v=2 snapshot — the validator refused before
            // any write happened, just like `update`'s case. Read
            // back through `pipelines::get_definition`, the
            // live-row `transforms` column read `authored_detail`
            // builds the `definition` payload from (`Pipeline`
            // itself carries no `transforms` field).
            let def_after = pipelines::get_definition(&pool, &pl.id)
                .await
                .expect("get_definition")
                .expect("pl-a still exists");
            assert!(
                def_after.transforms.is_empty(),
                "the refused restore must not have written the v=2 transforms: got {:?}",
                def_after.transforms,
            );
        }

        /// F2.10 (PR #59 review, `plans/pipelines/day-1-fixes/
        /// f2-tenant-scope-and-run-config.md` Part D NIT 8): restoring
        /// a NON-EXISTENT version on an existing pipeline returns 404
        /// with the `Pipeline <id> version <N> not found` body. The
        /// `get_definition_version` row-level lookup in [`restore_version`]
        /// is the source of the body — a missing version row is NOT
        /// the same case as a missing live row, and the two 404
        /// responses are deliberately distinct so the audit log can tell
        /// apart "stale version" from "deleted pipeline" without parsing
        /// numbers out of the message.
        ///
        /// **Planned**: removing the `.ok_or_else(|| ApiError::NotFound(...))`
        /// from [`restore_version`] makes the test fail — the call
        /// would return `Ok(None)` (the store's "no live row"
        /// sentinel) and the route would map that to a different
        /// 500-level failure, NOT a clean 404.
        ///
        /// The belt-and-braces persisted-state check reads back
        /// through `pipelines::get_definition` — the live row's
        /// `transforms` column (`Pipeline` carries no `transforms`
        /// field).
        #[sqlx::test(migrations = "../../migrations")]
        async fn restore_404s_a_missing_version_on_a_live_pipeline(pool: sqlx::PgPool) {
            let pl = pipelines::create_pipeline(&pool, &create_input("pl-a", Vec::new()), None)
                .await
                .expect("create pl-a");
            // The store inserts a v=1 baseline row via the migration's
            // backfill (Part A's coverage in
            // `restore_rejects_a_snapshot_referencing_a_now_deleted_upstream`
            // confirms a v=1 row exists). Ask for v=99 — no such row.
            let err = restore_version(
                State(state_for(&pool)),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path((pl.id.clone(), 99)),
            )
            .await
            .expect_err("a missing version must be 404, not a successful 200");
            let response = err.into_response();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let message = String::from_utf8_lossy(&body);
            assert!(
                message.contains(&format!("Pipeline {} version 99 not found", pl.id)),
                "the missing-version 404 must name the version: {message:?}"
            );
            // Belt-and-braces: the live row still exists and is
            // unchanged — a 404 must not have touched it. Read
            // back through `pipelines::get_definition`, the
            // live-row `transforms` column read (`Pipeline` itself
            // carries no `transforms` field).
            let def_after = pipelines::get_definition(&pool, &pl.id)
                .await
                .expect("get_definition")
                .expect("pl-a still exists");
            assert!(
                def_after.transforms.is_empty(),
                "a 404 must not have written anything: got transforms {:?}",
                def_after.transforms,
            );
        }

        /// F2.10 (PR #59 review, `plans/pipelines/day-1-fixes/
        /// f2-tenant-scope-and-run-config.md` Part D NIT 8): restoring
        /// a version on a DELETED pipeline returns 404 with the standard
        /// `Pipeline <id> not found` body. The route's live-row check
        /// fires on `pipelines::restore_pipeline(...)` returning `Ok(None)`
        /// (the `RETURNING` from `UPDATE pipeline_definition` returns no
        /// row because the live row is gone). A deleted pipeline is a
        /// separate 404 case from "missing version": the audit log reads
        /// "stale restore of a gone pipeline" without parsing the
        /// message for the literal `version`.
        ///
        /// **Planned**: dropping the
        /// `.ok_or_else(|| ApiError::NotFound("Pipeline {id} not found"))?`
        /// guard from [`restore_version`] makes the test fail with a
        /// 500 — the `restore_pipeline` store call would surface as
        /// an internal error instead of a clean 404.
        #[sqlx::test(migrations = "../../migrations")]
        async fn restore_404s_a_version_on_a_deleted_pipeline(pool: sqlx::PgPool) {
            // 1. Create the pipeline + drive the same `delete_pipeline`
            //    the production path does. The live row goes away;
            //    the `deleted` version row stays (the migration backfills
            //    a baseline `v=1` row at create time, and `delete_pipeline`
            //    stamps a `v=2 deleted` row — both are queryable).
            let pl = pipelines::create_pipeline(&pool, &create_input("pl-a", Vec::new()), None)
                .await
                .expect("create pl-a");
            let deleted = pipelines::delete_pipeline(&pool, &pl.id, None)
                .await
                .expect("delete pl-a");
            assert!(deleted, "pl-a should have been deleted");
            assert!(
                pipelines::get_pipeline(&pool, &pl.id)
                    .await
                    .expect("get_pipeline")
                    .is_none(),
                "the live row must be gone"
            );

            // 2. Restore `v=1`. The version row exists in the database
            //    (the migration's baseline backfill), but the live row
            //    is gone. The route's `restore_pipeline` returns
            //    `Ok(None)`, mapped to the standard "Pipeline not found"
            //    404 body — distinct from the "version not found" body
            //    the previous test pins.
            let err = restore_version(
                State(state_for(&pool)),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path((pl.id.clone(), 1)),
            )
            .await
            .expect_err("a restore against a deleted pipeline must be 404, not a successful 200");
            let response = err.into_response();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let message = String::from_utf8_lossy(&body);
            assert!(
                message.contains(&format!("Pipeline {} not found", pl.id)),
                "the deleted-pipeline 404 must use the standard body: {message:?}"
            );
            // The audit log distinguishes "deleted pipeline" from
            // "missing version" by the literal body text — assert
            // the version-specific tail is absent so a future
            // refactor cannot silently collapse the two cases.
            assert!(
                !message.contains("version 1"),
                "the deleted-pipeline 404 must NOT carry the version-specific tail: {message:?}"
            );
        }
    }

    /// PR #57 review (BLOCKER) F1.7: `A → B; PUT B with dependsOn:[A]`
    /// returned 200 — pre-fix the cycle walk's "not an authored
    /// pipeline" skip treated the edited row (excluded from `others` by
    /// `collect_authored_depends_on(..., Some(&id))`) as unknown and
    /// never closed the cycle. The route-level test exercises the real
    /// `update` handler against a real `sqlx::test` Postgres so the
    /// "excluded from others" precondition is the one production
    /// actually constructs.
    mod update_put_refuses_a_two_cycle {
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

        pub(super) fn state_for(pool: &sqlx::PgPool) -> AppState {
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            // BLD-1 part 1 / D4: a bronze input is compiled through the catalog
            // database, so a state that builds bronze pipelines names it the way
            // compose does (`ICEBERG_QUERY_DB`).
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            AppState::new(Config::from_map(&env).expect("a valid test Config"))
        }

        fn create_input(name: &str, depends_on: Vec<String>) -> CreatePipelineInput {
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
                // BLD-20: derive the output table from the pipeline name so
                // fixtures that author several pipelines in one test do not
                // trip the store's one-writer-per-output-table guard.
                // BLD-21: the helper folds name hyphens etc. so the derived
                // table is a valid engine identifier, never a 400.
                target_table: safe_test_target_table(name),
                schedule: "manual".to_owned(),
                owner: None,
                description: None,
                max_retries: None,
                tenant_id: None,
                depends_on,
                connector_id: None,
                // The route mints an id before the validator runs (PR
                // #57 review F1.7). The store fixtures here want the
                // slug-derived default; that is exactly what `id: None`
                // triggers in `create_pipeline`.
                id: None,
                // BLD-2: this fixture is not about a target lag.
                target_lag: None,
                // BLD-1 / D1: no author — these fixtures never reach the orchestrator.
                run_as: None,
            }
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn update_put_on_b_with_dependson_a_returns_400(pool: sqlx::PgPool) {
            // 1. `pl-a` exists with `depends_on = ["pl-b"]` — the
            //    pre-edit chain that A depends on B.
            let pl_b = pipelines::create_pipeline(&pool, &create_input("pl-b", Vec::new()), None)
                .await
                .expect("create pl-b");
            let pl_a = pipelines::create_pipeline(
                &pool,
                &create_input("pl-a", vec![pl_b.id.clone()]),
                None,
            )
            .await
            .expect("create pl-a");

            // 2. PUT B with `dependsOn: [<A's real id>]` — the closing
            //    edge of an A↔B cycle. The store slugifies names with
            //    a timestamp suffix, so the JSON carries the id read
            //    back from the create result, not a hand-rolled "pl-a".
            //    The body carries the editable fields the route
            //    requires (kind/zone/table/schedule) but omits any
            //    `dependsOn`-related fields the validator does not
            //    depend on.
            let body = Bytes::from(
                serde_json::to_vec(&json!({
                    "kind": "batch",
                    "sourceZone": "bronze",
                    "sourceTable": "src",
                    "targetZone": "silver",
                    "targetTable": "tgt",
                    "schedule": "manual",
                    "dependsOn": [pl_a.id],
                }))
                .expect("a fixed-shape JSON body serializes"),
            );
            let err = update(
                State(state_for(&pool)),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path(pl_b.id.clone()),
                body,
            )
            .await
            .expect_err("a 2-cycle through the edited pipeline must be refused at the validator");
            let response = err.into_response();
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "PUT that closes a cycle through the edited row must be a 400, not a successful write"
            );
            let response_body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let message = String::from_utf8_lossy(&response_body);
            assert!(
                message.contains("cycle"),
                "the 400 must name the rule that fired: {message:?}"
            );
            assert!(
                message.contains(&pl_b.id),
                "the 400 must name the edited pipeline the cycle closes into: {message:?}"
            );

            // 3. Belt-and-braces: A's stored chain is unchanged
            //    (the validator refused before any write happened).
            let pl_a_after = pipelines::get_pipeline(&pool, &pl_a.id)
                .await
                .expect("get_pipeline")
                .expect("pl-a still exists");
            assert_eq!(
                pl_a_after.depends_on,
                vec![pl_b.id.clone()],
                "A's stored chain must not have changed"
            );
        }
    }

    /// BLD-3 / D4 + BLD-33: the pure rule, and the messages every refusal
    /// carries (the orchestrator's op fails a stored pre-refusal pipeline
    /// with this same Bronze wording). Only `silver` and `serving` are
    /// accepted; `bronze` keeps its fixed refusal, and every other value
    /// (including an unnormalised `gold`) gets the one fixed sentence that
    /// names the allowed choices and never echoes the caller's value.
    #[test]
    fn validate_target_zone_accepts_only_silver_and_serving() {
        assert_eq!(
            validate_target_zone("bronze").unwrap_err().0.to_string(),
            BRONZE_TARGET_REFUSED
        );
        assert_eq!(
            BRONZE_TARGET_REFUSED,
            "a pipeline cannot write to bronze; bronze is written by ingestion"
        );
        for zone in ["silver", "serving"] {
            validate_target_zone(zone).expect("silver and serving are the writable zones");
        }
        for zone in ["gold", "lake", "Bronze", "", "silver; DROP TABLE x"] {
            let refusal = validate_target_zone(zone)
                .expect_err("an unknown target zone must be refused")
                .0
                .to_string();
            assert_eq!(refusal, TARGET_ZONE_REFUSED, "zone {zone:?}");
            assert!(
                !refusal.contains(zone) || zone.is_empty(),
                "the fixed sentence never echoes the caller's value: {refusal:?}"
            );
        }
        assert_eq!(
            TARGET_ZONE_REFUSED,
            "a pipeline target zone must be silver or serving (Gold)"
        );
    }

    /// BLD-33: input zones use the same closed set (`bronze`, `silver`,
    /// `serving`), with legacy `gold` already normalised to `serving` before
    /// the check. An unknown zone is refused at its `inputs[i]` path with a
    /// fixed sentence that never echoes the caller's value.
    #[test]
    fn validate_input_zones_accepts_only_bronze_silver_and_serving() {
        use lakehouse_store::pipelines::PipelineInput;

        let input = |zone: &str| PipelineInput {
            name: "orders".to_owned(),
            zone: zone.to_owned(),
            table: "orders".to_owned(),
        };
        for zone in ["bronze", "silver", "serving", "gold"] {
            let inputs = vec![input(zone)];
            super::validate_input_zones(&inputs)
                .unwrap_or_else(|_| panic!("zone {zone:?} must be accepted"));
        }
        for zone in ["lake", "Bronze", "warehouse", ""] {
            let mut inputs = vec![input(zone)];
            super::canonicalize_input_zones(&mut inputs);
            let refusal = super::validate_input_zones(&inputs)
                .expect_err("an unknown input zone must be refused")
                .0
                .to_string();
            assert_eq!(
                refusal,
                format!("inputs[0]: {INPUT_ZONE_REFUSED}"),
                "zone {zone:?}"
            );
            if !zone.is_empty() {
                assert!(
                    !refusal.contains(zone),
                    "the fixed sentence never echoes the caller's value: {refusal:?}"
                );
            }
        }
        assert_eq!(
            INPUT_ZONE_REFUSED,
            "an input zone must be bronze, silver or serving (Gold)"
        );
    }

    /// BLD-21: the output table is held to the same name rule the compiler
    /// applies to inputs and steps. The four valid cases include the exact
    /// 48-character boundary; every refusal carries the one shared message,
    /// whatever made the name invalid.
    #[test]
    fn validate_target_table_applies_the_compilers_name_rule_at_save_time() {
        let at_limit = "a".repeat(crate::pipeline_compile::MAX_NAME_CHARS);
        let over_limit = "a".repeat(crate::pipeline_compile::MAX_NAME_CHARS + 1);
        for name in ["orders_clean", "sales_2026", "t", at_limit.as_str()] {
            validate_target_table(name).unwrap_or_else(|_| panic!("{name} must be accepted"));
        }
        for name in [
            "",
            "has space",
            "a; DROP TABLE b",
            "db.tbl",
            "__reserved",
            "123abc",
            "has-hyphen",
            over_limit.as_str(),
        ] {
            assert_eq!(
                validate_target_table(name)
                    .expect_err("{name} must be refused")
                    .0
                    .to_string(),
                TARGET_TABLE_REFUSED,
                "name {name:?} must carry the shared refusal"
            );
        }
        assert_eq!(
            TARGET_TABLE_REFUSED,
            "a target table must be letters, digits and underscores (not starting with a digit or __), at most 48 characters"
        );
    }

    /// BLD-19: Gold is `serving` in the catalog and in lineage; a legacy
    /// `gold` spelling is the same zone, never a database of its own.
    /// `bronze` is NOT normalised — it is the one target the refusal above
    /// owns, and folding it into another zone would hide the refusal.
    #[test]
    fn canonical_clickhouse_zone_maps_only_gold_to_serving() {
        assert_eq!(super::canonical_clickhouse_zone("gold"), "serving");
        assert_eq!(super::canonical_clickhouse_zone("serving"), "serving");
        assert_eq!(super::canonical_clickhouse_zone("silver"), "silver");
        assert_eq!(super::canonical_clickhouse_zone("bronze"), "bronze");
        assert_eq!(super::canonical_clickhouse_zone("lake"), "lake");
    }

    /// BLD-19: both body forms normalise their input zones, so the
    /// definition the store saves (and the compiler reads) never carries
    /// an orphan `gold.foo` reference.
    #[test]
    fn definition_form_normalizes_legacy_gold_input_zones() {
        let inputs = vec![lakehouse_store::pipelines::PipelineInput {
            name: "orders".to_owned(),
            zone: "gold".to_owned(),
            table: "orders".to_owned(),
        }];
        let form = definition_form(Some(inputs), None, None, None, None)
            .expect("the new body form with an input");
        assert_eq!(form.inputs[0].zone, "serving");

        let legacy = definition_form(
            None,
            None,
            Some("gold"),
            Some("orders"),
            Some(&["dedupe(id)".to_owned()]),
        )
        .expect("the legacy body form with a source zone");
        assert_eq!(legacy.inputs[0].zone, "serving");
    }

    /// BLD-33: both body forms refuse an input zone outside the closed set,
    /// keeping the `inputs[0]` path the console maps to the item at fault.
    #[test]
    fn definition_form_refuses_an_unknown_input_zone() {
        let inputs = vec![lakehouse_store::pipelines::PipelineInput {
            name: "orders".to_owned(),
            zone: "lake".to_owned(),
            table: "orders".to_owned(),
        }];
        let err = definition_form(Some(inputs), None, None, None, None)
            .expect_err("lake is not an input zone");
        assert_eq!(
            err.0.to_string(),
            format!("inputs[0]: {INPUT_ZONE_REFUSED}")
        );

        let legacy = definition_form(None, None, Some("lake"), Some("orders"), None)
            .expect_err("the legacy form refuses an unknown source zone too");
        assert_eq!(
            legacy.0.to_string(),
            format!("inputs[0]: {INPUT_ZONE_REFUSED}")
        );
    }

    /// BLD-12: the materialization gate refuses every incomplete or
    /// unsupported shape with a FIXED message that never echoes the caller's
    /// value, and resets all four fields on a batch save.
    #[test]
    fn materialization_validation_fails_closed_with_fixed_messages() {
        use super::{
            INCREMENTAL_COLUMN_REFUSED, INCREMENTAL_COLUMN_REQUIRED, INCREMENTAL_STRATEGY_REFUSED,
            KIND_REFUSED, LOOKBACK_HOURS_REFUSED, PARTITION_GRANULARITY_REFUSED,
        };

        for (kind, column, strategy, granularity, lookback, expected) in [
            ("document", None, None, None, None, KIND_REFUSED),
            ("vector", None, None, None, None, KIND_REFUSED),
            (
                "incremental",
                None,
                None,
                None,
                None,
                INCREMENTAL_COLUMN_REQUIRED,
            ),
            (
                "incremental",
                Some("  ".to_owned()),
                None,
                None,
                None,
                INCREMENTAL_COLUMN_REQUIRED,
            ),
            (
                "incremental",
                Some("bad; DROP TABLE x --".to_owned()),
                None,
                None,
                None,
                INCREMENTAL_COLUMN_REFUSED,
            ),
            (
                "incremental",
                Some("1bad".to_owned()),
                None,
                None,
                None,
                INCREMENTAL_COLUMN_REFUSED,
            ),
            (
                "incremental",
                Some("a".repeat(129)),
                None,
                None,
                None,
                INCREMENTAL_COLUMN_REFUSED,
            ),
            (
                "incremental",
                Some("event_time".to_owned()),
                Some("merge".to_owned()),
                None,
                None,
                INCREMENTAL_STRATEGY_REFUSED,
            ),
            (
                "incremental",
                Some("event_time".to_owned()),
                None,
                Some("week".to_owned()),
                None,
                PARTITION_GRANULARITY_REFUSED,
            ),
            (
                "incremental",
                Some("event_time".to_owned()),
                None,
                None,
                Some(721),
                LOOKBACK_HOURS_REFUSED,
            ),
            (
                "incremental",
                Some("event_time".to_owned()),
                None,
                None,
                Some(-1),
                LOOKBACK_HOURS_REFUSED,
            ),
        ] {
            let err =
                super::validate_materialization(kind, column, strategy, granularity, lookback)
                    .expect_err("this shape must be refused");
            assert_eq!(err.to_string(), expected);
        }
    }

    /// BLD-12: a valid incremental config round-trips through the gate, and
    /// a batch save clears the cursor and resets every other field even when
    /// the caller sends stale incremental values.
    #[test]
    fn materialization_validation_accepts_incremental_and_resets_batch() {
        let incremental = super::validate_materialization(
            "incremental",
            Some(" event_time ".to_owned()),
            Some("partition_replace".to_owned()),
            Some("month".to_owned()),
            Some(24),
        )
        .expect("a valid incremental config");
        assert_eq!(
            incremental.incremental_column.as_deref(),
            Some("event_time")
        );
        assert_eq!(incremental.incremental_strategy, "partition_replace");
        assert_eq!(incremental.partition_granularity, "month");
        assert_eq!(incremental.lookback_hours, 24);

        let defaulted = super::validate_materialization(
            "incremental",
            Some("event_time".to_owned()),
            None,
            None,
            None,
        )
        .expect("defaults are valid");
        assert_eq!(defaulted.incremental_strategy, "append");
        assert_eq!(defaulted.partition_granularity, "day");
        assert_eq!(defaulted.lookback_hours, 0);

        let batch = super::validate_materialization(
            "batch",
            Some("event_time".to_owned()),
            Some("partition_replace".to_owned()),
            Some("month".to_owned()),
            Some(24),
        )
        .expect("a batch save is valid");
        assert_eq!(batch.incremental_column, None);
        assert_eq!(batch.incremental_strategy, "append");
        assert_eq!(batch.partition_granularity, "day");
        assert_eq!(batch.lookback_hours, 0);
    }

    /// BLD-19: the legacy-form-over-stored path rebuilds the input from the
    /// raw body source zone, so it needs its own normalisation — otherwise an
    /// edit that spells Gold `gold` would store an orphan `gold` input even
    /// though `definition_form` rejected that spelling.
    #[test]
    fn legacy_form_over_stored_normalizes_a_legacy_gold_source_zone() {
        use lakehouse_store::pipelines::PipelineStep;

        let stored = lakehouse_store::pipelines::AuthoredDefinition {
            published: Vec::new(),
            on_column_change: "replace".to_owned(),
            inputs: vec![lakehouse_store::pipelines::PipelineInput {
                name: "orders".to_owned(),
                zone: "silver".to_owned(),
                table: "orders".to_owned(),
            }],
            steps: Vec::<PipelineStep>::new(),
            source_zone: "silver".to_owned(),
            source_table: "orders".to_owned(),
            incremental_column: None,
            incremental_strategy: "append".to_owned(),
            partition_granularity: "day".to_owned(),
            lookback_hours: 0,
            transforms: Vec::new(),
            fbic_enabled: false,
            target_zone: "serving".to_owned(),
            target_table: "out".to_owned(),
            connector_id: None,
            max_retries: 2,
        };
        let form = definition_form(None, None, Some("gold"), Some("orders"), None)
            .expect("a legacy body form");
        let over = legacy_form_over_stored(&form, &stored, Some("gold"), Some("orders"))
            .expect("the legacy form can edit a legacy stored definition");
        assert_eq!(over.inputs[0].zone, "serving");
    }

    /// DATA-19 / D2: the pure rule behind the `file_ingest_job` refusal,
    /// and the wording every refusal carries. Three facts, all of them
    /// load-bearing:
    ///
    /// 1. a non-`bronze` source that lists `file_ingest_job` is refused,
    ///    with the message the plan fixed;
    /// 2. a `bronze` source that lists it is accepted — the whole feature
    ///    (a re-upload re-running the pipeline) depends on that being so;
    /// 3. `None` (a `PUT` that submitted no `dependsOn`) skips, and every
    ///    other upstream is left alone.
    #[test]
    fn validate_per_table_upstream_refuses_a_non_bronze_source_and_accepts_bronze() {
        let file_ingest = vec![crate::routes::uploads::FILE_INGEST_JOB.to_owned()];
        for zone in ["silver", "gold", "serving", "lake", "Bronze"] {
            assert_eq!(
                validate_per_table_upstream(zone, Some(&file_ingest))
                    .expect_err("file_ingest_job needs a bronze source")
                    .0
                    .to_string(),
                FILE_INGEST_UPSTREAM_REFUSED,
                "zone {zone} must be refused"
            );
            validate_per_table_upstream(zone, None)
                .expect("a PUT without dependsOn keeps the stored chain, unchecked");
            validate_per_table_upstream(zone, Some(&["pl-other".to_owned()]))
                .expect("another upstream is not this rule's business");
            validate_per_table_upstream(zone, Some(&[]))
                .expect("an explicitly empty chain has nothing to refuse");
        }
        validate_per_table_upstream("bronze", Some(&file_ingest))
            .expect("a bronze source is the one source an upload can feed");
        assert_eq!(
            FILE_INGEST_UPSTREAM_REFUSED,
            "file_ingest_job can only be an upstream of a pipeline whose source is a bronze table"
        );
        assert!(
            FILE_INGEST_UPSTREAM_REFUSED.starts_with(crate::routes::uploads::FILE_INGEST_JOB),
            "the message must name the job it refuses, or the console shows a rule it cannot match"
        );
    }

    /// BLD-4 / D2: the same rule for `ingest_job` — the OTHER per-table
    /// upstream the sensor filters by table (`ingest_job` is one static job
    /// for every connector, so its newest run says nothing about which table
    /// loaded). Both jobs walk the SAME guard, so the walk has to answer
    /// both names: each refusal names its own job, and neither job's
    /// presence is hidden behind the other's message.
    #[test]
    fn validate_per_table_upstream_refuses_each_job_with_its_own_text() {
        let ingest = vec![crate::routes::connectors::INGEST_JOB.to_owned()];
        let both = vec![
            crate::routes::uploads::FILE_INGEST_JOB.to_owned(),
            crate::routes::connectors::INGEST_JOB.to_owned(),
        ];
        for zone in ["silver", "gold", "serving", "lake", "Bronze"] {
            assert_eq!(
                validate_per_table_upstream(zone, Some(&ingest))
                    .expect_err("ingest_job needs a bronze source")
                    .0
                    .to_string(),
                INGEST_UPSTREAM_REFUSED,
                "zone {zone} must be refused for ingest_job"
            );
            // A chain naming both is refused too, and by whichever job the
            // walk reaches FIRST -- either text is a true statement about
            // that chain, and both are pinned below.
            assert!(
                [FILE_INGEST_UPSTREAM_REFUSED, INGEST_UPSTREAM_REFUSED].contains(
                    &validate_per_table_upstream(zone, Some(&both))
                        .expect_err("either per-table job on a non-bronze source is refused")
                        .0
                        .to_string()
                        .as_str()
                ),
                "a chain naming both jobs must be refused on zone {zone}"
            );
        }
        // The accepted half, unchanged for the new job: a Bronze source is
        // the one source either job's load can feed.
        validate_per_table_upstream("bronze", Some(&ingest))
            .expect("a bronze source is the one source a connector load can feed");
        validate_per_table_upstream("bronze", Some(&both))
            .expect("a bronze source may chain both per-table jobs");
        assert_eq!(
            INGEST_UPSTREAM_REFUSED,
            "ingest_job can only be an upstream of a pipeline whose source is a bronze table"
        );
        assert!(
            INGEST_UPSTREAM_REFUSED.starts_with(crate::routes::connectors::INGEST_JOB),
            "the message must name the job it refuses, or the console shows a rule it cannot match"
        );
    }

    /// DATA-19 / D2 on `POST /api/pipelines`: a non-Bronze source that
    /// lists `file_ingest_job` is refused with the message above. Checked
    /// against `state_without_pool()` on purpose, like the Bronze-target
    /// refusal beside it: the guard is on the parsed body, so it must
    /// refuse before any store, orchestrator or tenant lookup decides
    /// anything.
    #[tokio::test]
    async fn create_with_a_file_ingest_upstream_on_a_silver_source_is_refused() {
        let body = Bytes::from_static(
            br#"{"name":"pl-file-ingest","kind":"batch","sourceZone":"silver","sourceTable":"s","targetZone":"gold","targetTable":"t","schedule":"manual","transforms":[],"dependsOn":["file_ingest_job"]}"#,
        );
        let err = crate::routes::pipelines::create(
            State(state_without_pool()),
            Extension(fixture_user_principal()),
            HeaderMap::new(),
            body,
        )
        .await
        .expect_err("file_ingest_job on a silver source must be refused");
        assert_eq!(err.0.status(), 400);
        assert_eq!(err.0.to_string(), FILE_INGEST_UPSTREAM_REFUSED);
    }

    /// The accepted half, on the same route and the same state: a
    /// `bronze` source that lists `file_ingest_job` passes the guard, so
    /// the create reaches the store and answers 503 for the missing pool
    /// instead of 400. The refusal above and this one differ in exactly
    /// one field of the body.
    #[tokio::test]
    async fn create_with_a_file_ingest_upstream_on_a_bronze_source_passes_the_guard() {
        let body = Bytes::from_static(
            br#"{"name":"pl-file-ingest-ok","kind":"batch","sourceZone":"bronze","sourceTable":"t","targetZone":"silver","targetTable":"t","schedule":"manual","transforms":[],"dependsOn":["file_ingest_job"]}"#,
        );
        let err = crate::routes::pipelines::create(
            State(state_without_pool()),
            Extension(fixture_user_principal()),
            HeaderMap::new(),
            body,
        )
        .await
        .expect_err("the store is not configured in this state");
        assert_eq!(
            err.0.status(),
            503,
            "the guard must pass and the request must reach the store, got: {}",
            err.0
        );
    }

    /// BLD-4 / D2 on `POST /api/pipelines`, the refusal half for the other
    /// per-table upstream: a non-Bronze source that lists `ingest_job` is
    /// refused with [`INGEST_UPSTREAM_REFUSED`]. Same route, same
    /// `state_without_pool()` and same reason for it as the `file_ingest_job`
    /// pair above -- the guard reads the parsed body, so it must answer
    /// before any store, orchestrator or tenant lookup decides anything.
    /// BLD-4 review R1 SHOULD-FIX 6: create was the one call site of the
    /// three (update, restore) with no `ingest_job` test.
    #[tokio::test]
    async fn create_with_an_ingest_upstream_on_a_silver_source_is_refused() {
        let body = Bytes::from_static(
            br#"{"name":"pl-connector-ingest","kind":"batch","sourceZone":"silver","sourceTable":"s","targetZone":"gold","targetTable":"t","schedule":"manual","transforms":[],"dependsOn":["ingest_job"]}"#,
        );
        let err = crate::routes::pipelines::create(
            State(state_without_pool()),
            Extension(fixture_user_principal()),
            HeaderMap::new(),
            body,
        )
        .await
        .expect_err("ingest_job on a silver source must be refused");
        assert_eq!(err.0.status(), 400);
        assert_eq!(err.0.to_string(), INGEST_UPSTREAM_REFUSED);
    }

    /// The accepted half, in this job's words: the same body with a `bronze`
    /// source passes the guard, so the create reaches the store and answers
    /// 503 for the missing pool instead of 400. The refusal above and this
    /// one differ in exactly one field of the body, so a guard that
    /// refused every `ingest_job` chain on create would fail here.
    #[tokio::test]
    async fn create_with_an_ingest_upstream_on_a_bronze_source_passes_the_guard() {
        let body = Bytes::from_static(
            br#"{"name":"pl-connector-ingest-ok","kind":"batch","sourceZone":"bronze","sourceTable":"t","targetZone":"silver","targetTable":"t","schedule":"manual","transforms":[],"dependsOn":["ingest_job"]}"#,
        );
        let err = crate::routes::pipelines::create(
            State(state_without_pool()),
            Extension(fixture_user_principal()),
            HeaderMap::new(),
            body,
        )
        .await
        .expect_err("the store is not configured in this state");
        assert_eq!(
            err.0.status(),
            503,
            "the guard must pass and the request must reach the store, got: {}",
            err.0
        );
    }

    /// BLD-3 / D4: the same refusal on `PUT /api/pipelines/{id}` and on
    /// `POST /api/pipelines/{id}/versions/{version}/restore`.
    ///
    /// Both routes run the F2.1 tenant scope check (PR #80) FIRST, so
    /// both tests seed a real row and call as a `*:*` principal that
    /// passes it. What is pinned here is the ORDER that keeps the
    /// existence answer independent of the payload: an out-of-scope id
    /// still answers 404 whatever the body says (see
    /// `update_checks_scope_before_the_transform_validator`, which is
    /// the 404 half), and the Bronze refusal is the next answer for an
    /// in-scope id. Each test also reads the stored row back, which is
    /// D4's "refused before any write".
    mod bronze_target_is_refused {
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

        pub(super) fn state_for(pool: &sqlx::PgPool) -> AppState {
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            // BLD-1 part 1 / D4: a bronze input is compiled through the catalog
            // database, so a state that builds bronze pipelines names it the way
            // compose does (`ICEBERG_QUERY_DB`).
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            AppState::new(Config::from_map(&env).expect("a valid test Config"))
        }

        /// A row seeded THROUGH THE STORE, because the create route now
        /// refuses a `bronze` target -- a stored pre-refusal row is the
        /// case D4 exists for, and `tenant_id` is left at the column
        /// default (`NULL`) so the `*:*` principal passes `in_scope`.
        fn pipeline_input(name: &str, target_zone: &str) -> CreatePipelineInput {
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
                source_zone: "silver".to_owned(),
                source_table: "s".to_owned(),
                incremental_column: None,
                transforms: Vec::new(),
                fbic_enabled: false,
                target_zone: target_zone.to_owned(),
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

        #[sqlx::test(migrations = "../../migrations")]
        async fn update_refuses_a_bronze_target_before_writing(pool: sqlx::PgPool) {
            let created =
                pipelines::create_pipeline(&pool, &pipeline_input("pl-update", "silver"), None)
                    .await
                    .expect("seed the row the refused update would rewrite");
            let body = Bytes::from_static(
                br#"{"kind":"batch","sourceZone":"silver","sourceTable":"s","targetZone":"bronze","targetTable":"t","schedule":"manual","transforms":[]}"#,
            );
            let err = update(
                State(state_for(&pool)),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path(created.id.clone()),
                body,
            )
            .await
            .expect_err("a bronze target must be refused");
            assert_eq!(err.0.status(), 400);
            assert_eq!(err.0.to_string(), BRONZE_TARGET_REFUSED);

            let after = pipelines::get_pipeline(&pool, &created.id)
                .await
                .expect("get_pipeline")
                .expect("the row still exists");
            assert_eq!(
                after.target, "silver.t",
                "the refused update must not have written the bronze target"
            );
        }

        /// A stored version can predate the refusal (the rule is new;
        /// rows are not migrated), so restoring one must be refused on
        /// the snapshot's own `target_zone` rather than replaying the
        /// Bronze target straight back into the live row. Asserted
        /// through the version table: a refused restore writes no
        /// `restored` row.
        #[sqlx::test(migrations = "../../migrations")]
        async fn restore_of_a_bronze_target_version_returns_400(pool: sqlx::PgPool) {
            let created =
                pipelines::create_pipeline(&pool, &pipeline_input("pl-restore", "bronze"), None)
                    .await
                    .expect("seed the pre-refusal row the create route would now refuse");

            let err = restore_version(
                State(state_for(&pool)),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path((created.id.clone(), 1)),
            )
            .await
            .expect_err("restoring a stored bronze target must be refused");
            assert_eq!(err.0.status(), 400);
            assert_eq!(err.0.to_string(), BRONZE_TARGET_REFUSED);

            let versions: (i64,) = sqlx::query_as(
                "SELECT count(*) FROM pipeline_definition_version WHERE pipeline_id = $1",
            )
            .bind(&created.id)
            .fetch_one(&pool)
            .await
            .expect("count the version rows");
            assert_eq!(
                versions.0, 1,
                "the refused restore must not have written a `restored` version row"
            );
        }

        /// BLD-19: a legacy `gold` target is not a writable zone of its
        /// own — the API saves it as `serving`, so the orchestrator never
        /// creates an orphan `gold` `ClickHouse` database. Both the route's
        /// answer and the stored row (what Dagster reads) are checked.
        #[sqlx::test(migrations = "../../migrations")]
        async fn update_rewrites_a_legacy_gold_target_to_serving(pool: sqlx::PgPool) {
            let created = pipelines::create_pipeline(
                &pool,
                &pipeline_input("pl-gold-update", "silver"),
                None,
            )
            .await
            .expect("seed the row the update rewrites");
            let body = Bytes::from_static(
                br#"{"kind":"batch","sourceZone":"gold","sourceTable":"s","targetZone":"gold","targetTable":"t","schedule":"manual","transforms":[]}"#,
            );
            let ApiJson(updated) = update(
                State(state_for(&pool)),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path(created.id.clone()),
                body,
            )
            .await
            .expect("a legacy gold target must be accepted as serving");
            assert_eq!(updated["target"], "serving.t", "the route's answer");
            let stored = pipelines::get_pipeline(&pool, &created.id)
                .await
                .expect("get_pipeline")
                .expect("the row still exists");
            assert_eq!(stored.target, "serving.t", "the value Dagster will read");
            let definition = pipelines::get_definition(&pool, &created.id)
                .await
                .expect("get_definition")
                .expect("the row still exists");
            assert_eq!(
                definition.inputs[0].zone, "serving",
                "a legacy gold input zone is stored as serving too"
            );
        }

        /// BLD-19: a stored version predating the Gold-is-serving rule is
        /// replayed as `serving`, not as an orphan `gold.<table>`.
        #[sqlx::test(migrations = "../../migrations")]
        async fn restore_rewrites_a_legacy_gold_target_to_serving(pool: sqlx::PgPool) {
            let mut pre_rule = pipeline_input("pl-gold-restore", "gold");
            pre_rule.source_zone = "gold".to_owned();
            let created = pipelines::create_pipeline(&pool, &pre_rule, None)
                .await
                .expect("seed the pre-rule row the restore replays");
            let ApiJson(restored) = restore_version(
                State(state_for(&pool)),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path((created.id.clone(), 1)),
            )
            .await
            .expect("a stored gold target must restore as serving");
            assert_eq!(restored["target"], "serving.t");
            let stored = pipelines::get_pipeline(&pool, &created.id)
                .await
                .expect("get_pipeline")
                .expect("the row still exists");
            assert_eq!(stored.target, "serving.t");
            let definition = pipelines::get_definition(&pool, &created.id)
                .await
                .expect("get_definition")
                .expect("the row still exists");
            assert_eq!(
                definition.inputs[0].zone, "serving",
                "a stored gold input zone is restored as serving too"
            );
        }

        /// BLD-33: an update or restore carrying an input zone outside the
        /// closed set is refused naming `inputs[0]` and writes nothing.
        #[sqlx::test(migrations = "../../migrations")]
        async fn update_and_restore_refuse_an_unknown_input_zone(pool: sqlx::PgPool) {
            let created =
                pipelines::create_pipeline(&pool, &pipeline_input("pl-bad-zone", "silver"), None)
                    .await
                    .expect("seed the row");
            let body = Bytes::from_static(
                br#"{"kind":"batch","inputs":[{"name":"orders","zone":"lake","table":"orders"}],"steps":[],"targetZone":"silver","targetTable":"t","schedule":"manual"}"#,
            );
            let err = update(
                State(state_for(&pool)),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path(created.id.clone()),
                body,
            )
            .await
            .expect_err("an unknown input zone must be refused");
            assert_eq!(err.0.status(), 400);
            assert_eq!(
                err.0.to_string(),
                format!("inputs[0]: {INPUT_ZONE_REFUSED}")
            );
            let unchanged = pipelines::get_pipeline(&pool, &created.id)
                .await
                .expect("get_pipeline")
                .expect("the row still exists");
            assert_eq!(unchanged.target, "silver.t");

            sqlx::query(
                "UPDATE pipeline_definition_version \
                 SET snapshot = jsonb_set(jsonb_set(snapshot, '{sourceZone}', '\"lake\"'), \
                                          '{inputs}', '[]'::jsonb) \
                 WHERE pipeline_id = $1 AND version = 1",
            )
            .bind(&created.id)
            .execute(&pool)
            .await
            .expect("seed an unknown zone in the stored snapshot");
            let err = restore_version(
                State(state_for(&pool)),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path((created.id.clone(), 1)),
            )
            .await
            .expect_err("a snapshot with an unknown input zone must be refused");
            assert_eq!(err.0.status(), 400);
            assert_eq!(
                err.0.to_string(),
                format!("inputs[0]: {INPUT_ZONE_REFUSED}")
            );
        }
    }

    /// BLD-9 / decision 7: `PUT /api/pipelines/{id}` changes the connector.
    ///
    /// The three body shapes mean three different writes -- absent keeps
    /// the stored connector, `null`/`""` clears it, a value sets or
    /// replaces it -- and a value is held to decision 2 with the same
    /// sentence `POST` answers with. Same fixture shape as the modules
    /// above (a stored row, a `*:*` principal, the stored row read back),
    /// because "refused" has to mean "wrote nothing" too.
    mod connector_change_on_update {
        use lakehouse_store::pipelines::{self, CreatePipelineInput};
        use lakehouse_test_support as _;

        use super::*;
        use crate::routes::authored_pipelines::tests::bronze_target_is_refused as fixtures;

        /// The connector the seed's own ingest spec loads (`orders`,
        /// migration `0034`), and the one that starts with none.
        const SEED_CONNECTOR: &str = "conn-pg-lakehouse";
        const EMPTY_CONNECTOR: &str = "conn-s3-warehouse";

        /// A stored row in the seeded tenant, reading `bronze.orders` and
        /// optionally already carrying a connector -- seeded through the
        /// store so each test starts from a legal row.
        async fn stored_pipeline(
            pool: &sqlx::PgPool,
            name: &str,
            source_table: &str,
            connector_id: Option<&str>,
        ) -> pipelines::Pipeline {
            let input = CreatePipelineInput {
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
                source_table: source_table.to_owned(),
                incremental_column: None,
                transforms: Vec::new(),
                fbic_enabled: false,
                target_zone: "silver".to_owned(),
                target_table: "t".to_owned(),
                schedule: "manual".to_owned(),
                owner: None,
                description: None,
                max_retries: None,
                tenant_id: Some("11111111-1111-4111-8111-000000000001".parse().unwrap()),
                depends_on: Vec::new(),
                connector_id: connector_id.map(str::to_owned),
                id: None,
                target_lag: None,
                run_as: None,
            };
            pipelines::create_pipeline(pool, &input, None)
                .await
                .expect("seed the row the update rewrites")
        }

        /// The update body, with `connector` merged in as the caller
        /// shapes it (absent, `null`, `""` or an id).
        fn body(connector: &Value) -> Bytes {
            let mut body = json!({
                "kind": "batch",
                "sourceZone": "bronze",
                "sourceTable": "orders",
                "targetZone": "silver",
                "targetTable": "t",
                "schedule": "manual",
                "transforms": [],
            });
            if let (Some(fields), Some(extra)) = (body.as_object_mut(), connector.as_object()) {
                fields.extend(extra.clone());
            }
            Bytes::from(serde_json::to_vec(&body).expect("serialize"))
        }

        /// `update` answers `ApiResult<ApiJson<Value>>` -- the 200 is the
        /// `Ok` itself (`ApiRejection` carries the error status).
        async fn call_update(
            pool: &sqlx::PgPool,
            id: &str,
            body: Bytes,
        ) -> Result<ApiJson<Value>, ApiRejection> {
            update(
                State(fixtures::state_for(pool)),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path(id.to_owned()),
                body,
            )
            .await
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn update_sets_a_connector_then_clears_it_with_null_or_an_empty_string(
            pool: sqlx::PgPool,
        ) {
            let created = stored_pipeline(&pool, "pl-set-connector", "orders", None).await;

            let ApiJson(stored) = call_update(
                &pool,
                &created.id,
                body(&json!({ "connectorId": SEED_CONNECTOR })),
            )
            .await
            .expect("a connector whose table the source names must be accepted");
            assert_eq!(stored["connectorId"], SEED_CONNECTOR);

            let ApiJson(cleared) =
                call_update(&pool, &created.id, body(&json!({ "connectorId": null })))
                    .await
                    .expect("null clears the connector");
            assert!(
                cleared.get("connectorId").is_none(),
                "a cleared connector is absent from the payload, got: {cleared}"
            );

            call_update(
                &pool,
                &created.id,
                body(&json!({ "connectorId": SEED_CONNECTOR })),
            )
            .await
            .expect("setting it again");

            let ApiJson(cleared) =
                call_update(&pool, &created.id, body(&json!({ "connectorId": "" })))
                    .await
                    .expect("an empty string means No connector, the same as null");
            assert!(cleared.get("connectorId").is_none());

            let stored = pipelines::get_pipeline(&pool, &created.id)
                .await
                .expect("get_pipeline")
                .expect("the row still exists");
            assert_eq!(stored.connector_id, None);
            assert_eq!(
                stored.source, "bronze.orders",
                "clearing the connector leaves the source alone"
            );
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn update_changes_the_connector_and_its_table_together(pool: sqlx::PgPool) {
            let created =
                stored_pipeline(&pool, "pl-change-connector", "orders", Some(SEED_CONNECTOR)).await;

            // The seed's second connector starts with no ingest spec
            // (`0034`: `[]`). Give it one, so a successful CHANGE is
            // possible at all -- the only other seeded connector would
            // otherwise answer "has not loaded any table yet".
            sqlx::query(
                "UPDATE connector SET source_objects = \
                 '[{\"name\":\"landing/orders.csv\",\"target\":\"files_orders\"}]'::jsonb \
                 WHERE id = $1",
            )
            .bind(EMPTY_CONNECTOR)
            .execute(&pool)
            .await
            .expect("seed an ingest target on the second connector");

            let ApiJson(stored) = call_update(
                &pool,
                &created.id,
                body(&json!({
                    "connectorId": EMPTY_CONNECTOR,
                    "sourceTable": "files_orders",
                })),
            )
            .await
            .expect("the new connector loads the table the body names");
            assert_eq!(stored["connectorId"], EMPTY_CONNECTOR);
            assert_eq!(stored["source"], "bronze.files_orders");

            let stored = pipelines::get_pipeline(&pool, &created.id)
                .await
                .expect("get_pipeline")
                .expect("the row still exists");
            assert_eq!(stored.connector_id.as_deref(), Some(EMPTY_CONNECTOR));
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn update_leaves_the_stored_connector_alone_when_the_body_omits_it(
            pool: sqlx::PgPool,
        ) {
            let created =
                stored_pipeline(&pool, "pl-keep-connector", "orders", Some(SEED_CONNECTOR)).await;

            call_update(&pool, &created.id, body(&json!({})))
                .await
                .expect("a body that does not mention the connector is accepted");

            let stored = pipelines::get_pipeline(&pool, &created.id)
                .await
                .expect("get_pipeline")
                .expect("the row still exists");
            assert_eq!(
                stored.connector_id.as_deref(),
                Some(SEED_CONNECTOR),
                "an absent connectorId means unchanged, not cleared"
            );
        }

        /// PR review (BLD-7, SHOULD-FIX 1): the body keeps the stored
        /// connector by leaving `connectorId` out, but moves the source to a
        /// table that connector never loads. The rule holds for the
        /// connector the row ends with, so this is refused and nothing is
        /// written.
        #[sqlx::test(migrations = "../../migrations")]
        async fn update_refuses_moving_a_kept_connectors_pipeline_to_a_table_it_does_not_load(
            pool: sqlx::PgPool,
        ) {
            let created =
                stored_pipeline(&pool, "pl-keep-move", "orders", Some(SEED_CONNECTOR)).await;

            let err = call_update(
                &pool,
                &created.id,
                body(&json!({ "sourceTable": "not_one_of_its_tables" })),
            )
            .await
            .expect_err("the kept connector does not load that table");

            assert_eq!(err.0.status(), 400);
            assert!(
                err.0
                    .to_string()
                    .contains("reads one of that connector's Bronze tables"),
                "the refusal is the same fixed sentence"
            );
            let stored = pipelines::get_pipeline(&pool, &created.id)
                .await
                .expect("get_pipeline")
                .expect("the row still exists");
            assert_eq!(
                stored.source, "bronze.orders",
                "a refused update writes nothing"
            );
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn update_refuses_a_non_bronze_source_for_a_connector_before_writing(
            pool: sqlx::PgPool,
        ) {
            let created = stored_pipeline(&pool, "pl-refuse-zone", "orders", None).await;

            let err = call_update(
                &pool,
                &created.id,
                // silver.orders: one of the connector's tables by name,
                // but not where that connector's data lives.
                Bytes::from(
                    serde_json::to_vec(&json!({
                        "kind": "batch",
                        "sourceZone": "silver",
                        "sourceTable": "orders",
                        "targetZone": "silver",
                        "targetTable": "t",
                        "schedule": "manual",
                        "transforms": [],
                        "connectorId": SEED_CONNECTOR,
                    }))
                    .expect("serialize"),
                ),
            )
            .await
            .expect_err("a connector on a silver source must be refused");

            assert_eq!(err.0.status(), 400);
            let message = err.0.to_string();
            assert!(
                message.contains("reads one of that connector's Bronze tables"),
                "the refusal is the decision-2 sentence, got: {message}"
            );

            let stored = pipelines::get_pipeline(&pool, &created.id)
                .await
                .expect("get_pipeline")
                .expect("the row still exists");
            assert_eq!(
                stored.connector_id, None,
                "a refused update must not store the connector"
            );
            assert_eq!(stored.source, "bronze.orders");
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn update_refuses_a_bronze_table_the_connector_does_not_load(pool: sqlx::PgPool) {
            let created = stored_pipeline(&pool, "pl-refuse-table", "orders", None).await;

            let err = call_update(
                &pool,
                &created.id,
                body(&json!({
                    "connectorId": SEED_CONNECTOR,
                    "sourceTable": "not_one_of_its_tables",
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

        #[sqlx::test(migrations = "../../migrations")]
        async fn update_refuses_a_connector_that_is_not_in_the_pipelines_tenant(
            pool: sqlx::PgPool,
        ) {
            let created = stored_pipeline(&pool, "pl-refuse-unknown", "orders", None).await;

            let err = call_update(
                &pool,
                &created.id,
                body(&json!({ "connectorId": "no-such-connector" })),
            )
            .await
            .expect_err("an unknown connector must be refused");

            assert_eq!(err.0.status(), 400);
            assert!(
                err.0
                    .to_string()
                    .contains("is not a connector in your tenant"),
                "the tenant check answers first and says so"
            );
        }
    }

    /// DATA-19 / D2: the same refusal on `PUT /api/pipelines/{id}` and on
    /// `POST /api/pipelines/{id}/versions/{version}/restore`, the two
    /// routes that can write a `file_ingest_job` upstream into a row.
    ///
    /// Same shape as `bronze_target_is_refused` above, for the same
    /// reason: both routes run the F2.1 tenant scope check first, so a
    /// real seeded row and a `*:*` principal are what let the test reach
    /// the guard at all. Each test reads the stored row back afterwards,
    /// because "refused" has to mean "wrote nothing" as well as "answered
    /// 400".
    /// DATA-19 / D2 + BLD-4 / D2, on the two write routes a chain can
    /// arrive through: `update` (a submitted body) and `restore_version`
    /// (a stored snapshot, which can predate the rule because rows and
    /// versions are not migrated). Each per-table job gets the same two
    /// proofs — the refusal, and nothing written — and they are in ONE
    /// module because they walk ONE guard: the job name is the only
    /// difference.
    mod per_table_upstream_is_refused {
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

        /// A `silver` -> `gold` row seeded through the store: the source
        /// zone is the only field D2 reads, and `silver` is the refusal.
        fn pipeline_input(name: &str) -> CreatePipelineInput {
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
                source_zone: "silver".to_owned(),
                source_table: "s".to_owned(),
                incremental_column: None,
                transforms: Vec::new(),
                fbic_enabled: false,
                target_zone: "gold".to_owned(),
                target_table: "t".to_owned(),
                schedule: "manual".to_owned(),
                owner: None,
                description: None,
                max_retries: None,
                tenant_id: None,
                depends_on: Vec::new(),
                connector_id: None,
                id: None,
                // BLD-2: this helper seeds a plain pipeline with no target
                // lag; the lag tests name the field they need.
                target_lag: None,
                // BLD-1 / D1: no author — this fixture seeds a row that
                // the update and restore routes then refuse, so it never
                // reaches the orchestrator.
                run_as: None,
            }
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn update_put_refuses_a_file_ingest_upstream_on_a_silver_source(pool: sqlx::PgPool) {
            let created =
                pipelines::create_pipeline(&pool, &pipeline_input("pl-update-ingest"), None)
                    .await
                    .expect("seed the row the refused update would rewrite");
            let body = Bytes::from_static(
                br#"{"kind":"batch","sourceZone":"silver","sourceTable":"s","targetZone":"gold","targetTable":"t","schedule":"manual","transforms":[],"dependsOn":["file_ingest_job"]}"#,
            );
            let err = update(
                State(state_for(&pool)),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path(created.id.clone()),
                body,
            )
            .await
            .expect_err("file_ingest_job on a silver source must be refused");
            assert_eq!(err.0.status(), 400);
            assert_eq!(err.0.to_string(), FILE_INGEST_UPSTREAM_REFUSED);

            let after = pipelines::get_pipeline(&pool, &created.id)
                .await
                .expect("get_pipeline")
                .expect("the row still exists");
            assert!(
                after.depends_on.is_empty(),
                "the refused update must not have written the upstream, found {:?}",
                after.depends_on
            );
        }

        /// BLD-4 / D2, the other per-table job through the same route and
        /// the same body with one field changed: `ingest_job` is refused
        /// with ITS text (`INGEST_UPSTREAM_REFUSED`), so a silver pipeline
        /// cannot be chained to a connector load it could never follow.
        #[sqlx::test(migrations = "../../migrations")]
        async fn update_put_refuses_an_ingest_upstream_on_a_silver_source(pool: sqlx::PgPool) {
            let created = pipelines::create_pipeline(
                &pool,
                &pipeline_input("pl-update-connector-ingest"),
                None,
            )
            .await
            .expect("seed the row the refused update would rewrite");
            let body = Bytes::from_static(
                br#"{"kind":"batch","sourceZone":"silver","sourceTable":"s","targetZone":"gold","targetTable":"t","schedule":"manual","transforms":[],"dependsOn":["ingest_job"]}"#,
            );
            let err = update(
                State(state_for(&pool)),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path(created.id.clone()),
                body,
            )
            .await
            .expect_err("ingest_job on a silver source must be refused");
            assert_eq!(err.0.status(), 400);
            assert_eq!(err.0.to_string(), INGEST_UPSTREAM_REFUSED);

            let after = pipelines::get_pipeline(&pool, &created.id)
                .await
                .expect("get_pipeline")
                .expect("the row still exists");
            assert!(
                after.depends_on.is_empty(),
                "the refused update must not have written the upstream, found {:?}",
                after.depends_on
            );
        }

        /// A stored version can predate the rule (rows are not migrated),
        /// so restoring one is refused on the snapshot's own
        /// `source_zone`, not replayed straight back into the live row.
        /// The version carrying the chain is written through the store,
        /// because the create route now refuses that body itself.
        #[sqlx::test(migrations = "../../migrations")]
        async fn restore_of_a_file_ingest_upstream_version_returns_400(pool: sqlx::PgPool) {
            let created =
                pipelines::create_pipeline(&pool, &pipeline_input("pl-restore-ingest"), None)
                    .await
                    .expect("seed the row the refused restore would rewrite");
            // The `created` version (1) plus one that already lists the
            // upstream, so the restore has something to replay. Written
            // through the store because the create and update ROUTES now
            // refuse that body itself.
            let pre_refusal = UpdatePipelineInput {
                published: None,
                on_column_change: None,
                incremental_strategy: "append".to_owned(),
                partition_granularity: "day".to_owned(),
                lookback_hours: 0,
                inputs: Vec::new(),
                steps: Vec::new(),
                run_as: pipelines::RunAsChange::Keep,
                kind: "batch".to_owned(),
                source_zone: "silver".to_owned(),
                source_table: "s".to_owned(),
                incremental_column: None,
                transforms: Vec::new(),
                fbic_enabled: false,
                target_zone: "gold".to_owned(),
                target_table: "t".to_owned(),
                schedule: "manual".to_owned(),
                owner: None,
                description: None,
                max_retries: None,
                depends_on: Some(vec![crate::routes::uploads::FILE_INGEST_JOB.to_owned()]),
                connector_id: ConnectorChange::Keep,
            };
            pipelines::update_pipeline(&pool, &created.id, &pre_refusal, None)
                .await
                .expect("store a pre-refusal version that lists the upstream")
                .expect("the row still exists");
            let version: (i32,) = sqlx::query_as(
                "SELECT max(version) FROM pipeline_definition_version WHERE pipeline_id = $1",
            )
            .bind(&created.id)
            .fetch_one(&pool)
            .await
            .expect("count the version rows");

            let err = restore_version(
                State(state_for(&pool)),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path((created.id.clone(), version.0)),
            )
            .await
            .expect_err("replaying a stored file_ingest_job chain must be refused");
            assert_eq!(err.0.status(), 400);
            assert_eq!(err.0.to_string(), FILE_INGEST_UPSTREAM_REFUSED);
        }

        /// BLD-4 / D2, the other per-table job on the replay route: a
        /// stored version that chains `ingest_job` is refused on the
        /// snapshot's own `silver` source, with `ingest_job`'s own text.
        /// The version is written through the store for the same reason
        /// as the one above — the create and update ROUTES refuse that
        /// body themselves, so only the store can hold a row that predates
        /// the rule.
        #[sqlx::test(migrations = "../../migrations")]
        async fn restore_of_an_ingest_upstream_version_returns_400(pool: sqlx::PgPool) {
            let created = pipelines::create_pipeline(
                &pool,
                &pipeline_input("pl-restore-connector-ingest"),
                None,
            )
            .await
            .expect("seed the row the refused restore would rewrite");
            let pre_refusal = UpdatePipelineInput {
                published: None,
                on_column_change: None,
                incremental_strategy: "append".to_owned(),
                partition_granularity: "day".to_owned(),
                lookback_hours: 0,
                inputs: Vec::new(),
                steps: Vec::new(),
                run_as: pipelines::RunAsChange::Keep,
                kind: "batch".to_owned(),
                source_zone: "silver".to_owned(),
                source_table: "s".to_owned(),
                incremental_column: None,
                transforms: Vec::new(),
                fbic_enabled: false,
                target_zone: "gold".to_owned(),
                target_table: "t".to_owned(),
                schedule: "manual".to_owned(),
                owner: None,
                description: None,
                max_retries: None,
                depends_on: Some(vec![crate::routes::connectors::INGEST_JOB.to_owned()]),
                connector_id: ConnectorChange::Keep,
            };
            pipelines::update_pipeline(&pool, &created.id, &pre_refusal, None)
                .await
                .expect("store a pre-refusal version that lists the upstream")
                .expect("the row still exists");
            let version: (i32,) = sqlx::query_as(
                "SELECT max(version) FROM pipeline_definition_version WHERE pipeline_id = $1",
            )
            .bind(&created.id)
            .fetch_one(&pool)
            .await
            .expect("count the version rows");

            let err = restore_version(
                State(state_for(&pool)),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path((created.id.clone(), version.0)),
            )
            .await
            .expect_err("replaying a stored ingest_job chain must be refused");
            assert_eq!(err.0.status(), 400);
            assert_eq!(err.0.to_string(), INGEST_UPSTREAM_REFUSED);
        }
    }

    /// F2.8 (PR #59 review, `plans/pipelines/day-1-fixes/
    /// f2-tenant-scope-and-run-config.md` Part D): pin the transform
    /// grammar INSIDE `update`, against a real pool, with the scope
    /// check PASSED. The pre-existing test
    /// (`update_checks_scope_before_the_transform_validator` above)
    /// 404s at `in_scope` before the validator ever runs (pool-less
    /// state), so it cannot pin `validate_pipeline_input(...)`: for a
    /// while after F2.1/F2.8, commenting that call out of `update`
    /// left every test green. Here the principal and the seeded row
    /// share one tenant, the body's only defect is a transform the
    /// grammar refuses, and the response must be the SAME 400
    /// `create` produces for that shape
    /// (`routes::pipelines::tests::create_route::
    /// create_pipeline_rejects_an_unparseable_transform_with_400`):
    /// status 400, `invalid transform at transforms[0]` named, the
    /// untrusted payload text NOT echoed, and nothing written.
    mod update_transform_grammar_on_a_real_pool {
        use lakehouse_store::pipelines::{self, CreatePipelineInput};
        use lakehouse_test_support as _;

        use super::*;

        /// `DATABASE_URL` dialing the SAME per-test Postgres
        /// `#[sqlx::test]` already handed us via `pool` — the
        /// extraction every route-level `sqlx::test` in this file
        /// uses.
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

        /// `AppState` on the test pool with `DAGSTER_URL` pointed at
        /// a per-test wiremock. `update` calls
        /// `state.dagster.list_jobs()` BEFORE the validator, and the
        /// wiremock server is returned alongside the state (kept alive
        /// by the binding in the test) so the probe is answered in
        /// process — F2.10's "no real network in unit tests" rule.
        /// The exact `list_jobs` reply shape does not matter here:
        /// any outcome degrades to the "no Dagster upstreams
        /// accepted" fallback, and this body sends no `dependsOn`.
        async fn state_with_dagster(pool: &sqlx::PgPool) -> (AppState, wiremock::MockServer) {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": []
                })))
                .mount(&server)
                .await;
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            // BLD-1 part 1 / D4: a bronze input is compiled through the catalog
            // database, so a state that builds bronze pipelines names it the way
            // compose does (`ICEBERG_QUERY_DB`).
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            env.insert(
                "DAGSTER_URL".to_owned(),
                format!("{}/graphql", server.uri()),
            );
            (
                AppState::new(Config::from_map(&env).expect("a valid test Config")),
                server,
            )
        }

        fn create_input(name: &str, tenant_id: uuid::Uuid) -> CreatePipelineInput {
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
                // BLD-20: derive the output table from the pipeline name so
                // fixtures that author several pipelines in one test do not
                // trip the store's one-writer-per-output-table guard.
                // BLD-21: the helper folds name hyphens etc. so the derived
                // table is a valid engine identifier, never a 400.
                target_table: safe_test_target_table(name),
                schedule: "manual".to_owned(),
                owner: None,
                description: None,
                max_retries: None,
                tenant_id: Some(tenant_id),
                depends_on: Vec::new(),
                connector_id: None,
                id: None,
                // BLD-2: this fixture is not about a target lag.
                target_lag: None,
                // BLD-1 / D1: no author — these fixtures never reach the orchestrator.
                run_as: None,
            }
        }

        /// Create a tenant via the store and return its uuid — the
        /// `route_walk::provision_tenant_for` shape duplicated here so
        /// this module stays self-contained (same as the `f2_2_*`
        /// module above).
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

        /// A member of `tenant_id` holding `pipeline:write` — the
        /// permission the `PUT /api/pipelines/{id}` policy names, so
        /// the scope gate is passed by membership and not by the
        /// `*:*` shortcut.
        fn tenant_principal(tenant_id: uuid::Uuid) -> Principal {
            Principal {
                tenant_ids: vec![tenant_id],
                ..principal(PrincipalId::User(uuid::Uuid::from_u128(3)))
            }
        }

        /// An IN-SCOPE edit whose only defect is a transform outside
        /// the grammar: 400 with `create`'s body shape, and the live
        /// row untouched. Mutation: commenting out the
        /// `validate_pipeline_input(...)` call in `update` makes this
        /// test fail — the store does not validate transforms, so the
        /// route would answer 200 (or a non-400 store error), never
        /// the asserted 400.
        #[sqlx::test(migrations = "../../migrations")]
        async fn an_in_scope_edit_with_a_transform_outside_the_grammar_is_400(pool: sqlx::PgPool) {
            // 1. Scope precondition: the row belongs to a real tenant
            //    and the principal is a member of THAT tenant — so
            //    `in_scope` passes and the handler reaches the
            //    validator (the 404 path is the other test's job).
            let tenant = provision_tenant(&pool, "f2-8-grammar").await;
            let pl = pipelines::create_pipeline(&pool, &create_input("pl-a", tenant), None)
                .await
                .expect("create pl-a in the tenant");
            let (state, _server) = state_with_dagster(&pool).await;

            // 2. The same body `create`'s grammar test sends — the
            //    filter statement the grammar rejects at parse time.
            let body = Bytes::from(
                serde_json::to_vec(&json!({
                    "kind": "batch",
                    "sourceZone": "bronze",
                    "sourceTable": "src",
                    "targetZone": "silver",
                    "targetTable": "tgt",
                    "schedule": "manual",
                    "transforms": ["filter(1=1; DROP TABLE x)"],
                }))
                .expect("a fixed-shape JSON body serializes"),
            );
            let err = update(
                State(state),
                Extension(tenant_principal(tenant)),
                HeaderMap::new(),
                Path(pl.id.clone()),
                body,
            )
            .await
            .expect_err("an unparseable transform must be refused at update");

            // 3. `create`'s body shape: 400, the failing index named,
            //    the untrusted payload text never echoed.
            let response = err.into_response();
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "an in-scope edit with a grammar-violating transform must be a 400"
            );
            let response_body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let message = String::from_utf8_lossy(&response_body);
            assert!(
                message.contains("invalid transform at transforms[0]"),
                "the 400 must carry `create`'s per-index message shape: {message:?}",
            );
            assert!(
                !message.contains("DROP TABLE"),
                "the 400 must not echo the untrusted payload text: {message:?}",
            );

            // 4. Belt-and-braces: the validator refused before any
            //    write — the live row still carries its original
            //    (empty) transforms, read back through
            //    `pipelines::get_definition` the same way the
            //    restore-side test does.
            let def_after = pipelines::get_definition(&pool, &pl.id)
                .await
                .expect("get_definition")
                .expect("pl-a still exists");
            assert!(
                def_after.transforms.is_empty(),
                "the refused edit must not have written the bad transforms: got {:?}",
                def_after.transforms,
            );
        }
    }

    /// PR #57 review (BLOCKER) F1.7: the create route mints the id
    /// via [`pipelines::slug_id`] BEFORE running `validate_depends_on`,
    /// so the validator's self-reference rule and any cycle rule see
    /// the real id (not `body.name`, which only equals the slug when
    /// the name happens to be lowercase alnum — every other user-typed
    /// name produces a slug the validator would otherwise miss). This
    /// unit test pins that the validator catches a self-reference
    /// when `this_id` is a slug-shaped id (the shape the route hands
    /// over); the create route is the seam that builds this id, and a
    /// matching route-level test would need to mock the time-dependent
    /// `slug_id` to land on the same id the route mints internally.
    #[test]
    fn validate_depends_on_refuses_self_reference_for_a_slug_shaped_id() {
        let slug = pipelines::slug_id("compliance-rpt");
        let others: Vec<(String, Vec<String>)> = Vec::new();
        let dagster: Vec<String> = Vec::new();
        let err =
            validate_depends_on(&slug, std::slice::from_ref(&slug), &others, &dagster).unwrap_err();
        let message = err.0.to_string();
        assert!(
            message.contains("own id") && message.contains(&slug),
            "self-reference must name the slug-shaped id verbatim: {message:?}"
        );
    }

    /// PR #57 review (SHOULD-FIX) F1.8: every save that did not carry
    /// `dependsOn` wrote `[]`, because the field was unconditional
    /// `Vec<String>` with `#[serde(default)]` and the COALESCE write
    /// was not there. The route-level pair proves the new shape
    /// (`Option<Vec<String>>` joined by `COALESCE` in the SQL):
    ///   - a save without `dependsOn` keeps the stored chain,
    ///   - an explicit `[]` clears the chain.
    mod update_preserves_depends_on_when_omitted {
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

        fn create_input(name: &str, depends_on: Vec<String>) -> CreatePipelineInput {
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
                // BLD-20: derive the output table from the pipeline name so
                // fixtures that author several pipelines in one test do not
                // trip the store's one-writer-per-output-table guard.
                // BLD-21: the helper folds name hyphens etc. so the derived
                // table is a valid engine identifier, never a 400.
                target_table: safe_test_target_table(name),
                schedule: "manual".to_owned(),
                owner: None,
                description: None,
                max_retries: None,
                tenant_id: None,
                depends_on,
                connector_id: None,
                id: None,
                // BLD-2: this fixture is not about a target lag.
                target_lag: None,
                // BLD-1 / D1: no author — these fixtures never reach the orchestrator.
                run_as: None,
            }
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn update_without_dependson_keeps_the_stored_chain(pool: sqlx::PgPool) {
            // 1. Build a graph A→B and persist both rows through the
            //    store. The route-level handler is the seam that runs the
            //    validator and the COALESCE write; the store fixtures
            //    here just give it a known starting chain.
            let pl_b = pipelines::create_pipeline(&pool, &create_input("pl-b", Vec::new()), None)
                .await
                .expect("create pl-b");
            let pl_a = pipelines::create_pipeline(
                &pool,
                &create_input("pl-a", vec![pl_b.id.clone()]),
                None,
            )
            .await
            .expect("create pl-a");
            assert_eq!(pl_a.depends_on, vec![pl_b.id.clone()]);

            // 2. PUT A's other editable fields and omit `dependsOn`.
            //    The console sends `{"dependsOn": null}` on a save that
            //    did not touch the chain — this body models that and
            //    the result must be 200 with the stored chain intact.
            let body = Bytes::from_static(
                br#"{"kind":"batch","sourceZone":"bronze","sourceTable":"src","targetZone":"silver","targetTable":"tgt","schedule":"manual","dependsOn":null}"#,
            );
            let _response = update(
                State(state_for(&pool)),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path(pl_a.id.clone()),
                body,
            )
            .await
            .expect("an update that omits dependsOn must keep the stored chain");

            // 3. Read A: the chain is the one we stored, untouched.
            let pl_a_after = pipelines::get_pipeline(&pool, &pl_a.id)
                .await
                .expect("get_pipeline")
                .expect("pl-a still exists");
            assert_eq!(
                pl_a_after.depends_on,
                vec![pl_b.id.clone()],
                "an update body without dependsOn must not erase the stored chain"
            );

            // 4. PUT A with an explicit empty `dependsOn`: the chain
            //    is cleared. This is the contract `Some(vec![])`
            //    documents for the writer — it carries the "clear it"
            //    intent that `None` (and the pre-fix `Vec::new()`
            //    default) cannot.
            let body = Bytes::from_static(
                br#"{"kind":"batch","sourceZone":"bronze","sourceTable":"src","targetZone":"silver","targetTable":"tgt","schedule":"manual","dependsOn":[]}"#,
            );
            let _ = update(
                State(state_for(&pool)),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path(pl_a.id.clone()),
                body,
            )
            .await
            .expect("an update that explicitly clears dependsOn must succeed");
            let pl_a_after = pipelines::get_pipeline(&pool, &pl_a.id)
                .await
                .expect("get_pipeline")
                .expect("pl-a still exists");
            assert!(
                pl_a_after.depends_on.is_empty(),
                "an explicit empty dependsOn must clear the chain: {}",
                pl_a_after.depends_on.len()
            );
        }
    }

    /// F2.2 (PR #59 review): `update`, `restore_version`, `delete`,
    /// and the `authored_detail` upstream/downstream arrays all carry
    /// tenant scope. The tests in this block pin each surface — every
    /// assertion is something an unwary contributor could regress by
    /// reverting one of the helpers added in this fix.
    mod f2_2_cross_tenant_depends_on {
        use lakehouse_store::pipelines::{self, CreatePipelineInput};
        use lakehouse_test_support as _;

        use super::*;
        use crate::routes::pipelines::detail;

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
                // BLD-20: derive the output table from the pipeline name so
                // fixtures that author several pipelines in one test do not
                // trip the store's one-writer-per-output-table guard.
                // BLD-21: the helper folds name hyphens etc. so the derived
                // table is a valid engine identifier, never a 400.
                target_table: safe_test_target_table(name),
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

        /// Create a tenant via the store and return its uuid. Matches
        /// `route_walk::provision_tenant_for` in
        /// `routes/pipelines.rs::tests` — duplicated here so the
        /// `f2_2_*` tests stay inside this file.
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
                ..principal(PrincipalId::User(uuid::Uuid::from_u128(2)))
            }
        }

        /// `PUT`ting `dependsOn: [<pl-b from tenant B>]` on a tenant-A
        /// pipeline must 400 with the standard "`depends_on` references
        /// unknown pipeline" body — not 200, not 400 with `B`'s id
        /// named (which would leak existence). The validator's
        /// "unknown id" rule must fire on the scoped-out id, not on a
        /// real one in `B`.
        #[sqlx::test(migrations = "../../migrations")]
        async fn update_400s_a_cross_tenant_dependson_with_the_unknown_id_body(pool: sqlx::PgPool) {
            let tenant_a = provision_tenant(&pool, "f2-2-a").await;
            let tenant_b = provision_tenant(&pool, "f2-2-b").await;
            // `pl-b` belongs to tenant B; `pl-a` belongs to tenant A.
            let pl_b = pipelines::create_pipeline(
                &pool,
                &create_input("pl-b", Vec::new(), Some(tenant_b)),
                None,
            )
            .await
            .expect("create pl-b in tenant B");
            let pl_a = pipelines::create_pipeline(
                &pool,
                &create_input("pl-a", Vec::new(), Some(tenant_a)),
                None,
            )
            .await
            .expect("create pl-a in tenant A");

            let body = Bytes::from(
                serde_json::to_vec(&json!({
                    "kind": "batch",
                    "sourceZone": "bronze",
                    "sourceTable": "src",
                    "targetZone": "silver",
                    "targetTable": "tgt",
                    "schedule": "manual",
                    "dependsOn": [pl_b.id],
                }))
                .expect("a fixed-shape JSON body serializes"),
            );
            let err = update(
                State(state_for(&pool)),
                Extension(tenant_principal(tenant_a)),
                HeaderMap::new(),
                Path(pl_a.id.clone()),
                body,
            )
            .await
            .expect_err("cross-tenant dependsOn must be refused at the validator");
            let response = err.into_response();
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "cross-tenant dependsOn must 400"
            );
            let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let message = String::from_utf8_lossy(&body_bytes);
            // Byte-equal shape: the validator's "unknown pipeline"
            // message must fire, NOT a different rule. This is the
            // no-existence-oracle contract: a 400 from a genuinely
            // unknown id and a 400 from a cross-tenant id are
            // indistinguishable to the caller.
            assert!(
                message.contains("depends_on references unknown pipeline"),
                "cross-tenant dependsOn must fire the unknown-pipeline 400: {message:?}"
            );
            assert!(
                message.contains(&pl_b.id),
                "the 400 body must name the offending id verbatim so the UI can highlight it: {message:?}"
            );
            // Belt-and-braces: A's stored chain is unchanged.
            let pl_a_after = pipelines::get_pipeline(&pool, &pl_a.id)
                .await
                .expect("get_pipeline")
                .expect("pl-a still exists");
            assert!(
                pl_a_after.depends_on.is_empty(),
                "a refused update must not write the cross-tenant chain"
            );
        }

        /// `delete`'s 400 message must list in-scope dependents by id
        /// and fold cross-tenant ones into a count, never naming
        /// them. An unrestricted caller sees every id named.
        #[sqlx::test(migrations = "../../migrations")]
        async fn delete_400_lists_in_scope_dependents_and_counts_the_rest(pool: sqlx::PgPool) {
            let tenant_a = provision_tenant(&pool, "f2-2-del-a").await;
            let tenant_b = provision_tenant(&pool, "f2-2-del-b").await;
            // Target pipeline `pl-x` belongs to A; `pl-y` (in A)
            // lists `pl-x` as an upstream; `pl-z` (in B) also lists
            // `pl-x`. Deleting `pl-x` must refuse, with the 400
            // naming `pl-y` and counting `pl-z` (not naming it).
            let pl_x = pipelines::create_pipeline(
                &pool,
                &create_input("pl-x", Vec::new(), Some(tenant_a)),
                None,
            )
            .await
            .expect("create pl-x in tenant A");
            let pl_y = pipelines::create_pipeline(
                &pool,
                &create_input("pl-y", vec![pl_x.id.clone()], Some(tenant_a)),
                None,
            )
            .await
            .expect("create pl-y in tenant A");
            let pl_z = pipelines::create_pipeline(
                &pool,
                &create_input("pl-z", vec![pl_x.id.clone()], Some(tenant_b)),
                None,
            )
            .await
            .expect("create pl-z in tenant B");

            // 1. Restricted caller (tenant A): the 400 names pl-y
            //    and folds pl-z into a count.
            let response = delete(
                State(state_for(&pool)),
                Extension(tenant_principal(tenant_a)),
                HeaderMap::new(),
                Path(pl_x.id.clone()),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "delete with dependents must be refused"
            );
            let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let message = String::from_utf8_lossy(&body_bytes);
            // The count is total (in-scope + out-of-scope) — 2
            // pipelines depend on pl-x, but only pl-y (in scope)
            // is named.
            assert!(
                message.contains("2 other pipeline"),
                "the 400 must count both in- and out-of-scope dependents: {message:?}"
            );
            assert!(
                message.contains(&pl_y.id),
                "the 400 must name pl-y (in scope) verbatim: {message:?}"
            );
            assert!(
                !message.contains(&pl_z.id),
                "the 400 must not leak the out-of-scope pl-z id: {message:?}"
            );

            // 2. Unrestricted caller: every dependent is in scope
            //    (Unrestricted matches everything), so the count
            //    still says 2 and the message names BOTH pl-y and
            //    pl-z verbatim.
            let response = delete(
                State(state_for(&pool)),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path(pl_x.id.clone()),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "delete with dependents must be refused for an unrestricted caller too"
            );
            let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let message = String::from_utf8_lossy(&body_bytes);
            assert!(
                message.contains("2 other pipeline"),
                "the unrestricted 400 must also say 2: {message:?}"
            );
            assert!(
                message.contains(&pl_y.id),
                "the unrestricted 400 must name pl-y: {message:?}"
            );
            assert!(
                message.contains(&pl_z.id),
                "the unrestricted 400 must name pl-z (the unrestricted caller sees it): {message:?}"
            );
        }

        /// `authored_detail` upstream must not name a cross-tenant
        /// `pl-` id (the existence leak F2.2 closes). Dagster-native
        /// ids are un-tenanted and stay; a `pl-` id whose row is in
        /// another tenant must be filtered out.
        #[sqlx::test(migrations = "../../migrations")]
        async fn detail_hides_other_tenants_pipelines_in_upstream_and_downstream(
            pool: sqlx::PgPool,
        ) {
            let tenant_a = provision_tenant(&pool, "f2-2-detail-a").await;
            let tenant_b = provision_tenant(&pool, "f2-2-detail-b").await;
            // `pl-a` belongs to A and depends on `pl-b` (in B).
            let pl_b = pipelines::create_pipeline(
                &pool,
                &create_input("pl-b", Vec::new(), Some(tenant_b)),
                None,
            )
            .await
            .expect("create pl-b in tenant B");
            let pl_a = pipelines::create_pipeline(
                &pool,
                &create_input("pl-a", vec![pl_b.id.clone()], Some(tenant_a)),
                None,
            )
            .await
            .expect("create pl-a in tenant A");

            let response = detail(
                State(state_for(&pool)),
                Some(Extension(tenant_principal(tenant_a))),
                HeaderMap::new(),
                Path(pl_a.id.clone()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("collect body");
            let value: serde_json::Value =
                serde_json::from_slice(&body_bytes).expect("detail body is JSON");
            let upstream = value
                .get("upstream")
                .and_then(|v| v.as_array())
                .expect("detail has an upstream array");
            assert!(
                upstream.is_empty(),
                "upstream must not name cross-tenant pl-b; got {upstream:?}"
            );
            // Downstream is also empty: nobody depends on pl-a in
            // tenant A's view.
            let downstream = value
                .get("downstream")
                .and_then(|v| v.as_array())
                .expect("detail has a downstream array");
            assert!(downstream.is_empty(), "downstream must be empty");
        }

        // PR #106 review R1 SHOULD-FIX DATA-13 4
        #[sqlx::test(migrations = "../../migrations")]
        async fn delete_pipeline_removes_column_lineage_mappings(pool: sqlx::PgPool) {
            let pl =
                pipelines::create_pipeline(&pool, &create_input("pl-col", Vec::new(), None), None)
                    .await
                    .expect("create pl-col");

            lakehouse_store::column_lineage::replace_producer(
                &pool,
                "pipeline",
                &pl.id,
                None,
                &[lakehouse_store::column_lineage::NewMapping {
                    from_table: Some("bronze.raw".to_owned()),
                    from_column: Some("x".to_owned()),
                    to_table: "silver.out".to_owned(),
                    to_column: "x".to_owned(),
                    transform: "copy".to_owned(),
                    partial: false,
                    reason: None,
                }],
            )
            .await
            .expect("write mappings");

            let response = delete(
                State(state_for(&pool)),
                Extension(unrestricted_principal()),
                HeaderMap::new(),
                Path(pl.id.clone()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);

            let remaining: (i64,) = sqlx::query_as(
                "SELECT count(*) FROM column_lineage WHERE producer_kind = 'pipeline' AND producer_ref = $1",
            )
            .bind(&pl.id)
            .fetch_one(&pool)
            .await
            .expect("query count");
            assert_eq!(
                remaining.0, 0,
                "column lineage rows must be deleted when pipeline is deleted"
            );
        }
    }

    mod target_lag_route_tests {
        use lakehouse_store::pipelines::{self, CreatePipelineInput, TargetLag};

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
                ..principal(PrincipalId::User(uuid::Uuid::from_u128(3)))
            }
        }
        use lakehouse_test_support as _;
        use wiremock::matchers::{body_string_contains, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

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

        async fn test_state(pool: &sqlx::PgPool) -> (AppState, MockServer) {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("listJobsForRepository"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [] })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains("reloadWorkspace"))
                .respond_with(ResponseTemplate::new(200).set_body_json(
                    json!({ "data": { "reloadWorkspace": { "__typename": "Workspace" } } }),
                ))
                .mount(&server)
                .await;
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            // BLD-1 part 1 / D4: a bronze input is compiled through the catalog
            // database, so a state that builds bronze pipelines names it the way
            // compose does (`ICEBERG_QUERY_DB`).
            env.insert("ICEBERG_QUERY_DB".to_owned(), "icecat_api".to_owned());
            env.insert(
                "DAGSTER_URL".to_owned(),
                format!("{}/graphql", server.uri()),
            );
            (
                AppState::new(Config::from_map(&env).expect("valid Config")),
                server,
            )
        }

        #[test]
        fn validate_target_lag_enforces_the_measured_floor_and_10080_minute_ceiling() {
            // BLD-2 review round 2 / R8: the floor is 1 minute, confirmed by gate run.
            assert!(validate_target_lag(Some(TargetLag::Lag { minutes: 1 })).is_ok());
            assert!(validate_target_lag(Some(TargetLag::Lag { minutes: 2 })).is_ok());
            assert!(validate_target_lag(Some(TargetLag::Lag { minutes: 10080 })).is_ok());
            assert!(validate_target_lag(Some(TargetLag::Lag { minutes: 60 })).is_ok());
            assert!(validate_target_lag(Some(TargetLag::Downstream)).is_ok());
            assert!(validate_target_lag(None).is_ok());

            let zero_err = validate_target_lag(Some(TargetLag::Lag { minutes: 0 })).unwrap_err();
            assert!(matches!(zero_err, ApiError::BadRequest(_)));
            assert!(
                zero_err.to_string().contains("between 1 and 10080"),
                "the message names the measured floor: {zero_err}"
            );

            let over_err =
                validate_target_lag(Some(TargetLag::Lag { minutes: 10081 })).unwrap_err();
            assert!(matches!(over_err, ApiError::BadRequest(_)));
            assert!(over_err.to_string().contains("between 1 and 10080"));
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn put_target_lag_sets_lag_and_records_audit(pool: sqlx::PgPool) {
            let (state, _server) = test_state(&pool).await;
            let pl = pipelines::create_pipeline(
                &pool,
                &CreatePipelineInput {
                    published: Vec::new(),
                    on_column_change: "replace".to_owned(),
                    incremental_strategy: "append".to_owned(),
                    partition_granularity: "day".to_owned(),
                    lookback_hours: 0,
                    inputs: Vec::new(),
                    steps: Vec::new(),
                    name: "pl-lag-test".to_owned(),
                    kind: "batch".to_owned(),
                    source_zone: "bronze".to_owned(),
                    source_table: "orders".to_owned(),
                    incremental_column: None,
                    transforms: Vec::new(),
                    fbic_enabled: false,
                    target_zone: "silver".to_owned(),
                    target_table: "orders_clean".to_owned(),
                    schedule: "manual".to_owned(),
                    owner: None,
                    description: None,
                    max_retries: None,
                    tenant_id: None,
                    depends_on: Vec::new(),
                    connector_id: None,
                    id: Some("pl-lag-test".to_owned()),
                    target_lag: None,
                    // BLD-1 / D1: the fixture is about the target-lag route,
                    // not about a pipeline author.
                    run_as: None,
                },
                None,
            )
            .await
            .expect("create pipeline");

            let principal = unrestricted_principal();
            let body = serde_json::to_vec(&json!({
                "targetLag": { "kind": "lag", "minutes": 15 }
            }))
            .expect("body");

            let res = set_target_lag(
                State(state.clone()),
                Extension(principal.clone()),
                HeaderMap::new(),
                Path(pl.id.clone()),
                Bytes::from(body),
            )
            .await
            .expect("set_target_lag succeeds");

            let res_json = res.0;
            assert_eq!(
                res_json["targetLag"],
                json!({ "kind": "lag", "minutes": 15 })
            );

            let stored = pipelines::get_pipeline(&pool, &pl.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored.target_lag, Some(TargetLag::Lag { minutes: 15 }));

            // BLD-2 review R1 SHOULD-FIX 12: assert the audit row the PUT
            // wrote — `audit_event`'s timestamp column is `at`, not
            // `created_at`.
            let audit_rows: Vec<(String, Value)> = sqlx::query_as(
                "SELECT action, args FROM audit_event WHERE resource_id = $1 ORDER BY at ASC",
            )
            .bind(&pl.id)
            .fetch_all(&pool)
            .await
            .expect("fetch audit");
            assert!(!audit_rows.is_empty(), "audit event must be recorded");
            assert_eq!(audit_rows[0].0, "pipeline.target_lag.set");
            assert_eq!(audit_rows[0].1["kind"], "lag");
            assert_eq!(audit_rows[0].1["minutes"], 15);

            // Clearing target lag with null
            let clear_body = serde_json::to_vec(&json!({ "targetLag": null })).expect("body");
            let clear_res = set_target_lag(
                State(state),
                Extension(principal),
                HeaderMap::new(),
                Path(pl.id.clone()),
                Bytes::from(clear_body),
            )
            .await
            .expect("clear succeeds");
            assert_eq!(clear_res.0["targetLag"], Value::Null);

            let stored_after_clear = pipelines::get_pipeline(&pool, &pl.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored_after_clear.target_lag, None);
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn put_target_lag_rejects_out_of_bounds_minutes(pool: sqlx::PgPool) {
            let (state, _server) = test_state(&pool).await;
            let pl = pipelines::create_pipeline(
                &pool,
                &CreatePipelineInput {
                    published: Vec::new(),
                    on_column_change: "replace".to_owned(),
                    incremental_strategy: "append".to_owned(),
                    partition_granularity: "day".to_owned(),
                    lookback_hours: 0,
                    inputs: Vec::new(),
                    steps: Vec::new(),
                    name: "pl-bounds".to_owned(),
                    kind: "batch".to_owned(),
                    source_zone: "bronze".to_owned(),
                    source_table: "orders".to_owned(),
                    incremental_column: None,
                    transforms: Vec::new(),
                    fbic_enabled: false,
                    target_zone: "silver".to_owned(),
                    target_table: "orders_clean".to_owned(),
                    schedule: "manual".to_owned(),
                    owner: None,
                    description: None,
                    max_retries: None,
                    tenant_id: None,
                    depends_on: Vec::new(),
                    connector_id: None,
                    id: Some("pl-bounds".to_owned()),
                    target_lag: None,
                    // BLD-1 / D1: the fixture is about the target-lag route,
                    // not about a pipeline author.
                    run_as: None,
                },
                None,
            )
            .await
            .expect("create pipeline");

            let principal = unrestricted_principal();
            let body = serde_json::to_vec(&json!({
                "targetLag": { "kind": "lag", "minutes": 0 }
            }))
            .expect("body");

            let err = set_target_lag(
                State(state),
                Extension(principal),
                HeaderMap::new(),
                Path(pl.id),
                Bytes::from(body),
            )
            .await
            .unwrap_err();

            assert_eq!(err.into_response().status(), StatusCode::BAD_REQUEST);
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn put_target_lag_refuses_a_cross_tenant_pipeline(pool: sqlx::PgPool) {
            let (state, _server) = test_state(&pool).await;
            let tenant_a = provision_tenant(&pool, "lag-tenant-a").await;
            let tenant_b = provision_tenant(&pool, "lag-tenant-b").await;

            let pl = pipelines::create_pipeline(
                &pool,
                &CreatePipelineInput {
                    published: Vec::new(),
                    on_column_change: "replace".to_owned(),
                    incremental_strategy: "append".to_owned(),
                    partition_granularity: "day".to_owned(),
                    lookback_hours: 0,
                    inputs: Vec::new(),
                    steps: Vec::new(),
                    name: "pl-tenant-b".to_owned(),
                    kind: "batch".to_owned(),
                    source_zone: "bronze".to_owned(),
                    source_table: "orders".to_owned(),
                    incremental_column: None,
                    transforms: Vec::new(),
                    fbic_enabled: false,
                    target_zone: "silver".to_owned(),
                    target_table: "orders_clean".to_owned(),
                    schedule: "manual".to_owned(),
                    owner: None,
                    description: None,
                    max_retries: None,
                    tenant_id: Some(tenant_b),
                    depends_on: Vec::new(),
                    connector_id: None,
                    id: Some("pl-tenant-b".to_owned()),
                    target_lag: None,
                    // BLD-1 / D1: the fixture is about tenant scoping, not
                    // about a pipeline author.
                    run_as: None,
                },
                None,
            )
            .await
            .expect("create pipeline");

            let caller_a = tenant_principal(tenant_a);
            let body = serde_json::to_vec(&json!({
                "targetLag": { "kind": "lag", "minutes": 10 }
            }))
            .expect("body");

            let err = set_target_lag(
                State(state),
                Extension(caller_a),
                HeaderMap::new(),
                Path(pl.id),
                Bytes::from(body),
            )
            .await
            .unwrap_err();

            assert_eq!(err.into_response().status(), StatusCode::NOT_FOUND);
        }

        /// BLD-2 review R2 BLOCKER 1: a user in tenants [A, B] acting through
        /// X-Tenant: B can set target lag on a tenant-B pipeline (200).
        #[sqlx::test(migrations = "../../migrations")]
        async fn put_target_lag_allows_user_in_multiple_tenants_acting_as_second_tenant(
            pool: sqlx::PgPool,
        ) {
            let (state, _server) = test_state(&pool).await;
            let tenant_a = provision_tenant(&pool, "multi-tenant-a").await;
            let tenant_b = provision_tenant(&pool, "multi-tenant-b").await;

            let pl = pipelines::create_pipeline(
                &pool,
                &CreatePipelineInput {
                    published: Vec::new(),
                    on_column_change: "replace".to_owned(),
                    incremental_strategy: "append".to_owned(),
                    partition_granularity: "day".to_owned(),
                    lookback_hours: 0,
                    inputs: Vec::new(),
                    steps: Vec::new(),
                    name: "pl-b-multi".to_owned(),
                    kind: "batch".to_owned(),
                    source_zone: "bronze".to_owned(),
                    source_table: "orders".to_owned(),
                    incremental_column: None,
                    transforms: Vec::new(),
                    fbic_enabled: false,
                    target_zone: "silver".to_owned(),
                    target_table: "orders_clean".to_owned(),
                    schedule: "manual".to_owned(),
                    owner: None,
                    description: None,
                    max_retries: None,
                    tenant_id: Some(tenant_b),
                    depends_on: Vec::new(),
                    connector_id: None,
                    id: Some("pl-b-multi".to_owned()),
                    target_lag: None,
                    run_as: None,
                },
                None,
            )
            .await
            .expect("create pipeline");

            let caller_ab = Principal {
                tenant_ids: vec![tenant_a, tenant_b],
                ..principal(PrincipalId::User(uuid::Uuid::from_u128(99)))
            };
            let mut headers = HeaderMap::new();
            headers.insert("x-tenant", tenant_b.to_string().parse().unwrap());
            let body = serde_json::to_vec(&json!({
                "targetLag": { "kind": "lag", "minutes": 10 }
            }))
            .expect("body");

            let res = set_target_lag(
                State(state),
                Extension(caller_ab),
                headers,
                Path(pl.id.clone()),
                Bytes::from(body),
            )
            .await
            .expect("set_target_lag succeeds when acting as tenant B");

            assert_eq!(res.0["targetLag"], json!({ "kind": "lag", "minutes": 10 }));
        }

        /// BLD-2 review R2 BLOCKER 1: a Platform Admin acting through X-Tenant: B
        /// can save lag on a B pipeline (200), and gets 404 when acting as X-Tenant: A.
        #[sqlx::test(migrations = "../../migrations")]
        async fn put_target_lag_allows_platform_admin_acting_through_x_tenant(pool: sqlx::PgPool) {
            let (state, _server) = test_state(&pool).await;
            let tenant_a = provision_tenant(&pool, "admin-tenant-a").await;
            let tenant_b = provision_tenant(&pool, "admin-tenant-b").await;

            let pl = pipelines::create_pipeline(
                &pool,
                &CreatePipelineInput {
                    published: Vec::new(),
                    on_column_change: "replace".to_owned(),
                    incremental_strategy: "append".to_owned(),
                    partition_granularity: "day".to_owned(),
                    lookback_hours: 0,
                    inputs: Vec::new(),
                    steps: Vec::new(),
                    name: "pl-b-admin".to_owned(),
                    kind: "batch".to_owned(),
                    source_zone: "bronze".to_owned(),
                    source_table: "orders".to_owned(),
                    incremental_column: None,
                    transforms: Vec::new(),
                    fbic_enabled: false,
                    target_zone: "silver".to_owned(),
                    target_table: "orders_clean".to_owned(),
                    schedule: "manual".to_owned(),
                    owner: None,
                    description: None,
                    max_retries: None,
                    tenant_id: Some(tenant_b),
                    depends_on: Vec::new(),
                    connector_id: None,
                    id: Some("pl-b-admin".to_owned()),
                    target_lag: None,
                    run_as: None,
                },
                None,
            )
            .await
            .expect("create pipeline");

            let admin = Principal {
                tenant_ids: vec![tenant_a, tenant_b],
                ..unrestricted_principal()
            };
            let mut headers_b = HeaderMap::new();
            headers_b.insert("x-tenant", tenant_b.to_string().parse().unwrap());
            let body = serde_json::to_vec(&json!({
                "targetLag": { "kind": "lag", "minutes": 10 }
            }))
            .expect("body");

            let res = set_target_lag(
                State(state.clone()),
                Extension(admin.clone()),
                headers_b,
                Path(pl.id.clone()),
                Bytes::from(body.clone()),
            )
            .await
            .expect("admin acting as tenant B succeeds");
            assert_eq!(res.0["targetLag"], json!({ "kind": "lag", "minutes": 10 }));

            // Acting as tenant A against tenant B's pipeline must 404
            let mut headers_a = HeaderMap::new();
            headers_a.insert("x-tenant", tenant_a.to_string().parse().unwrap());
            let err = set_target_lag(
                State(state),
                Extension(admin),
                headers_a,
                Path(pl.id),
                Bytes::from(body),
            )
            .await
            .unwrap_err();
            assert_eq!(err.into_response().status(), StatusCode::NOT_FOUND);
        }

        /// `BLD-25` (QA `LH-BLD-1-12`): misspelled keys like
        /// `{"lagSeconds": 60}`, extra keys, and `{}` are rejected with `400`
        /// instead of silently clearing the stored target lag.
        #[sqlx::test(migrations = "../../migrations")]
        async fn put_target_lag_rejects_unknown_and_missing_fields(pool: sqlx::PgPool) {
            let (state, _server) = test_state(&pool).await;
            let pl = pipelines::create_pipeline(
                &pool,
                &CreatePipelineInput {
                    published: Vec::new(),
                    on_column_change: "replace".to_owned(),
                    incremental_strategy: "append".to_owned(),
                    partition_granularity: "day".to_owned(),
                    lookback_hours: 0,
                    inputs: Vec::new(),
                    steps: Vec::new(),
                    name: "pl-strict-lag".to_owned(),
                    kind: "batch".to_owned(),
                    source_zone: "bronze".to_owned(),
                    source_table: "orders".to_owned(),
                    incremental_column: None,
                    transforms: Vec::new(),
                    fbic_enabled: false,
                    target_zone: "silver".to_owned(),
                    target_table: "orders_clean".to_owned(),
                    schedule: "manual".to_owned(),
                    owner: None,
                    description: None,
                    max_retries: None,
                    tenant_id: None,
                    depends_on: Vec::new(),
                    connector_id: None,
                    id: Some("pl-strict-lag".to_owned()),
                    target_lag: Some(TargetLag::Lag { minutes: 15 }),
                    run_as: None,
                },
                None,
            )
            .await
            .expect("create pipeline");

            let principal = unrestricted_principal();
            for bad_payload in [
                json!({ "lagSeconds": 60 }),
                json!({}),
                json!({ "targetLag": { "kind": "lag", "minutes": 10 }, "extra": true }),
                json!({ "targetLag": { "kind": "lag", "minutes": 10, "lagSeconds": 60 } }),
                json!({ "targetLag": { "kind": "downstream", "minutes": 10 } }),
            ] {
                let body = serde_json::to_vec(&bad_payload).expect("serialize");
                let err = set_target_lag(
                    State(state.clone()),
                    Extension(principal.clone()),
                    HeaderMap::new(),
                    Path(pl.id.clone()),
                    Bytes::from(body),
                )
                .await
                .unwrap_err();
                assert_eq!(
                    err.into_response().status(),
                    StatusCode::BAD_REQUEST,
                    "bad payload must be rejected with 400: {bad_payload}"
                );
            }

            let stored = pipelines::get_pipeline(&pool, &pl.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                stored.target_lag,
                Some(TargetLag::Lag { minutes: 15 }),
                "rejected payloads must leave the stored target lag untouched"
            );
        }
    }
}
